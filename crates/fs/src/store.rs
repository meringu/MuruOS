//! Blocks on disks: checksums, compression, encryption, copies on several disks, and a cache
//!
//! An encrypted block says nothing about files, but the pointers in a node aren't encrypted. So blocks can be checked,
//! copied and freed by someone who doesn't have the key.

use crate::bytes::{Reader, Writer};
use crate::space::Space;
use crate::sum::sum;
use crate::{Error, Result};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::vec::Vec;
use muru_crypto::seal::{Key, Seal};

pub const SECTOR: usize = 512;
/// What the disk is divided into
pub const UNIT: usize = 4096;
const SECTORS: u64 = (UNIT / SECTOR) as u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskError;

pub trait Disk {
    fn sectors(&self) -> u64;
    /// `data` is a whole number of sectors.
    fn read(&mut self, sector: u64, data: &mut [u8]) -> core::result::Result<(), DiskError>;
    fn write(&mut self, sector: u64, data: &[u8]) -> core::result::Result<(), DiskError>;
    /// Waits until everything that was written would survive a power failure.
    fn flush(&mut self) -> core::result::Result<(), DiskError>;
    /// Nothing needs what is in these sectors any more.
    fn discard(&mut self, _sector: u64, _count: u64) {}
}

/// A disk in memory, for machines without one. It takes only as much memory as there is on it.
pub struct Memory {
    units: u64,
    used: BTreeMap<u64, Box<[u8; UNIT]>>,
}

impl Memory {
    pub fn new(bytes: usize) -> Memory {
        Memory { units: (bytes / UNIT) as u64, used: BTreeMap::new() }
    }
}

impl Disk for Memory {
    fn sectors(&self) -> u64 {
        self.units * SECTORS
    }
    fn read(&mut self, sector: u64, data: &mut [u8]) -> core::result::Result<(), DiskError> {
        for (n, part) in data.chunks_mut(SECTOR).enumerate() {
            let sector = sector + n as u64;
            let at = (sector % SECTORS) as usize * SECTOR;
            match self.used.get(&(sector / SECTORS)) {
                Some(unit) => part.copy_from_slice(&unit[at..at + part.len()]),
                None => part.fill(0),
            }
        }
        Ok(())
    }
    fn write(&mut self, sector: u64, data: &[u8]) -> core::result::Result<(), DiskError> {
        for (n, part) in data.chunks(SECTOR).enumerate() {
            let sector = sector + n as u64;
            let at = (sector % SECTORS) as usize * SECTOR;
            let unit = self.used.entry(sector / SECTORS).or_insert_with(|| Box::new([0; UNIT]));
            unit[at..at + part.len()].copy_from_slice(part);
        }
        Ok(())
    }
    fn flush(&mut self) -> core::result::Result<(), DiskError> {
        Ok(())
    }
    fn discard(&mut self, sector: u64, count: u64) {
        for unit in sector.div_ceil(SECTORS)..(sector + count) / SECTORS {
            self.used.remove(&unit);
        }
    }
}

/// The disks themselves, in units. All have the same contents.
pub struct Raw {
    pub disks: Vec<Box<dyn Disk>>,
    /// Disks that failed to write. They miss something, so nothing is read from them until they are brought up to date.
    pub behind: Vec<bool>,
}

impl Raw {
    pub fn read_from(&mut self, disk: usize, unit: u64, data: &mut [u8]) -> Result<()> {
        if self.behind[disk] {
            return Err(Error::Broken);
        }
        self.disks[disk].read(unit * SECTORS, data).map_err(|_| Error::Damaged)
    }

    pub fn write(&mut self, unit: u64, data: &[u8]) -> Result<()> {
        self.each(|disk| disk.write(unit * SECTORS, data))
    }

    pub fn write_sectors(&mut self, sector: u64, data: &[u8]) -> Result<()> {
        self.each(|disk| disk.write(sector, data))
    }

    pub fn discard(&mut self, unit: u64, units: u64) {
        self.disks.iter_mut().for_each(|disk| disk.discard(unit * SECTORS, units * SECTORS));
    }

    pub fn flush(&mut self) -> Result<()> {
        self.each(|disk| disk.flush())
    }

    /// Works as long as one disk does.
    fn each(&mut self, mut f: impl FnMut(&mut dyn Disk) -> core::result::Result<(), DiskError>) -> Result<()> {
        for (disk, behind) in self.disks.iter_mut().zip(&mut self.behind) {
            *behind = *behind || f(&mut **disk).is_err();
        }
        if self.behind.iter().all(|&b| b) {
            Err(Error::Broken)
        } else {
            Ok(())
        }
    }
}

/// Where a block is, and what has to be there
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Ptr {
    pub at: u64,
    /// The commit that wrote it. What it points to is never newer.
    pub birth: u64,
    sum: u64,
    /// How many bytes it has when it isn't compressed
    pub len: u32,
    pub units: u16,
    compressed: bool,
    /// Whether it is an encrypted node of a tree, which has its pointers at its end
    pub node: bool,
    /// The number of the key that it is encrypted with, or 0
    pub key: u32,
    pub seal: Seal,
}

/// How many bytes a pointer has at most, without and with encryption
pub const PTR: usize = 31;
pub const SEALED_PTR: usize = PTR + 4 + 24 + 16;

const COMPRESSED: u8 = 1;
const SEALED: u8 = 2;
const NODE: u8 = 4;

impl Ptr {
    pub fn write(&self, out: &mut Vec<u8>) {
        out.u64(self.at);
        out.u64(self.birth);
        out.u64(self.sum);
        out.u32(self.len);
        out.u16(self.units);
        out.u8(self.flags());
        if self.key != 0 {
            out.u32(self.key);
            out.extend_from_slice(&self.seal.nonce);
            out.extend_from_slice(&self.seal.tag);
        }
    }

    pub fn flags(&self) -> u8 {
        let flag = |on: bool, flag| if on { flag } else { 0 };
        flag(self.compressed, COMPRESSED) | flag(self.key != 0, SEALED) | flag(self.node, NODE)
    }

    pub fn is_compressed(&self) -> bool {
        self.compressed
    }

    /// Without its place, for a copy that gets one of its own
    pub fn for_copy(flags: u8, len: u32, units: u16, key: u32, seal: Seal) -> Ptr {
        let (compressed, node) = (flags & COMPRESSED != 0, flags & NODE != 0);
        Ptr { len, units, compressed, node, key, seal, ..Ptr::default() }
    }

    /// What can't be changed about a block without the key: it is part of what the block that points to it proves.
    fn proof(&self, out: &mut Vec<u8>) {
        out.u8(self.flags());
        out.u32(self.len);
        out.extend_from_slice(&self.seal.nonce);
        out.extend_from_slice(&self.seal.tag);
    }

    pub fn read(r: &mut Reader) -> Result<Ptr> {
        let (at, birth, sum) = (r.u64()?, r.u64()?, r.u64()?);
        let (len, units, flags) = (r.u32()?, r.u16()?, r.u8()?);
        let mut ptr = Ptr { at, birth, sum, ..Ptr::for_copy(flags, len, units, 0, Seal::default()) };
        if flags & SEALED != 0 {
            ptr.key = r.u32()?;
            ptr.seal.nonce.copy_from_slice(r.take(24)?);
            ptr.seal.tag.copy_from_slice(r.take(16)?);
        }
        Ok(ptr)
    }
}

/// Blocks that were read or written not long ago, without compression
struct Cache {
    blocks: BTreeMap<u64, (Rc<[u8]>, u64)>,
    /// The same by the time of their last use
    uses: BTreeMap<u64, u64>,
    clock: u64,
    size: usize,
    room: usize,
}

impl Cache {
    fn get(&mut self, at: u64) -> Option<Rc<[u8]>> {
        let (data, used) = self.blocks.get_mut(&at)?;
        self.clock += 1;
        self.uses.remove(used);
        self.uses.insert(self.clock, at);
        *used = self.clock;
        Some(data.clone())
    }

    fn put(&mut self, at: u64, data: Rc<[u8]>) {
        self.remove(at);
        self.clock += 1;
        self.size += data.len();
        self.uses.insert(self.clock, at);
        self.blocks.insert(at, (data, self.clock));
        while self.size > self.room {
            let Some((_, oldest)) = self.uses.pop_first() else { break };
            let (data, _) = self.blocks.remove(&oldest).expect("both have the same blocks");
            self.size -= data.len();
        }
    }

    fn remove(&mut self, at: u64) {
        if let Some((data, used)) = self.blocks.remove(&at) {
            self.uses.remove(&used);
            self.size -= data.len();
        }
    }
}

pub struct Store {
    pub raw: Raw,
    pub space: Space,
    cache: Cache,
    /// The keys that are known, by their numbers
    pub keys: BTreeMap<u32, Key>,
    /// The number of the commit that changes now go to
    pub commit: u64,
    /// How many units were written so far
    pub written: u64,
    /// How many bad copies were replaced by good ones
    pub repaired: u64,
    /// Whether to compress what is written
    pub compress: bool,
}

impl Store {
    pub fn new(raw: Raw, space: Space, commit: u64, cache: usize) -> Store {
        let cache = Cache { blocks: BTreeMap::new(), uses: BTreeMap::new(), clock: 0, size: 0, room: cache };
        Store { raw, space, cache, keys: BTreeMap::new(), commit, written: 0, repaired: 0, compress: true }
    }

    pub fn read(&mut self, ptr: &Ptr) -> Result<Rc<[u8]>> {
        if let Some(data) = self.cache.get(ptr.at) {
            return Ok(data);
        }
        let data = self.fetch(ptr, false)?;
        let data = self.open(ptr, data)?;
        self.cache.put(ptr.at, data.clone());
        Ok(data)
    }

    /// Reads a block as it is on the first disk that has it right, or checks the copy on every disk. Bad copies are
    /// replaced.
    pub fn fetch(&mut self, ptr: &Ptr, all: bool) -> Result<Vec<u8>> {
        let mut good: Option<Vec<u8>> = None;
        let mut bad = Vec::new();
        for disk in 0..self.raw.disks.len() {
            if self.raw.behind[disk] {
                continue;
            }
            let mut data = alloc::vec![0; ptr.units as usize * UNIT];
            if self.raw.read_from(disk, ptr.at, &mut data).is_ok() && sum(&data) == ptr.sum {
                good.get_or_insert(data);
                if !all {
                    break;
                }
            } else {
                bad.push(disk);
            }
        }
        let good = good.ok_or(Error::Damaged)?;
        for disk in bad {
            self.repaired += 1;
            self.raw.behind[disk] |= self.raw.disks[disk].write(ptr.at * SECTORS, &good).is_err();
        }
        Ok(good)
    }

    /// Decrypts and decompresses a block.
    fn open(&self, ptr: &Ptr, block: Vec<u8>) -> Result<Rc<[u8]>> {
        let len = ptr.len as usize;
        let mut r = Reader(&block);
        let size = if ptr.compressed || ptr.node { r.u32()? as usize } else { len };
        let text = r.take(size)?;
        let mut open = Vec::new();
        let mut inner = Vec::new();
        let text = if ptr.key == 0 {
            text
        } else {
            let key = self.keys.get(&ptr.key).ok_or(Error::Locked)?;
            if ptr.node {
                inner = pointers(&block)?;
            }
            open.extend_from_slice(text);
            if !key.open(&ptr.seal, &proof(ptr, &inner), &mut open) {
                return Err(Error::Damaged);
            }
            &open
        };
        if ptr.node {
            return crate::tree::with_pointers(text, &inner)
                .filter(|d| d.len() == len)
                .map(Rc::from)
                .ok_or(Error::Damaged);
        }
        if !ptr.compressed {
            return Ok(text.into());
        }
        let mut data = alloc::vec![0; len];
        match lz4_flex::block::decompress_into(text, &mut data) {
            Ok(n) if n == len => Ok(data.into()),
            _ => Err(Error::Damaged),
        }
    }

    /// The pointers in an encrypted node. This needs no key.
    pub fn pointers(&mut self, ptr: &Ptr) -> Result<Vec<Ptr>> {
        pointers(&self.fetch(ptr, false)?)
    }

    /// Forgets a key, and what it was used for.
    pub fn lock(&mut self, key: u32) {
        self.keys.remove(&key);
        (self.cache.blocks, self.cache.uses, self.cache.size) = (BTreeMap::new(), BTreeMap::new(), 0);
    }

    /// A block as it is on the disk
    pub fn good_copy(&mut self, ptr: &Ptr) -> Result<Vec<u8>> {
        for disk in 0..self.raw.disks.len() {
            let mut data = alloc::vec![0; ptr.units as usize * UNIT];
            if self.raw.read_from(disk, ptr.at, &mut data).is_ok() && sum(&data) == ptr.sum {
                return Ok(data);
            }
        }
        Err(Error::Damaged)
    }

    /// Writes a part of a file, or a node that isn't encrypted, to a free place.
    pub fn write(&mut self, data: &[u8], key: u32) -> Result<Ptr> {
        let packed = if data.len() > UNIT && self.compress { lz4_flex::block::compress(data) } else { Vec::new() };
        let compressed = !packed.is_empty() && (packed.len() + 4).div_ceil(UNIT) < data.len().div_ceil(UNIT);
        let mut block = Vec::new();
        if compressed {
            block.u32(packed.len() as u32);
        }
        let start = block.len();
        block.extend_from_slice(if compressed { &packed } else { data });
        let mut ptr = Ptr { len: data.len() as u32, compressed, key, ..Ptr::default() };
        if key != 0 {
            let known = self.keys.get(&key).ok_or(Error::Locked)?;
            ptr.seal = known.seal(&proof(&ptr, &[]), &mut block[start..]);
        }
        self.place(&mut ptr, block)?;
        self.cache.put(ptr.at, data.into());
        Ok(ptr)
    }

    /// Writes an encrypted node. `text` is the node without its pointers, `inner`.
    pub fn write_node(&mut self, data: &[u8], text: &[u8], inner: &[Ptr], key: u32) -> Result<Ptr> {
        let known = self.keys.get(&key).ok_or(Error::Locked)?;
        let mut ptr = Ptr { len: data.len() as u32, node: true, key, ..Ptr::default() };
        let mut text = text.to_vec();
        ptr.seal = known.seal(&proof(&ptr, inner), &mut text);
        self.write_copy(&mut ptr, &text, inner)?;
        self.cache.put(ptr.at, data.into());
        Ok(ptr)
    }

    /// Writes an encrypted block that may come from another pool.
    pub fn write_copy(&mut self, ptr: &mut Ptr, text: &[u8], inner: &[Ptr]) -> Result<()> {
        let mut block = Vec::new();
        if ptr.compressed || ptr.node {
            block.u32(text.len() as u32);
        }
        block.extend_from_slice(text);
        if ptr.node {
            block.u16(inner.len() as u16);
            inner.iter().for_each(|p| p.write(&mut block));
        }
        self.place(ptr, block)
    }

    /// Puts a block in a free place, and completes the pointer to it.
    fn place(&mut self, ptr: &mut Ptr, mut block: Vec<u8>) -> Result<()> {
        block.resize(block.len().next_multiple_of(UNIT), 0);
        let units = block.len() / UNIT;
        ptr.at = self.space.take(&mut self.raw, units as u64)?;
        self.raw.write(ptr.at, &block)?;
        self.written += units as u64;
        // What was there before
        self.cache.remove(ptr.at);
        (ptr.birth, ptr.sum, ptr.units) = (self.commit, sum(&block), units as u16);
        Ok(())
    }

    /// Gives back a block that nothing points to any more.
    pub fn free(&mut self, ptr: &Ptr) -> Result<()> {
        self.cache.remove(ptr.at);
        let new = ptr.birth == self.commit;
        self.space.give(&mut self.raw, ptr.at, ptr.units as u64, self.commit, new)
    }
}

/// What has to be the same when an encrypted block is decrypted. A node proves all that is below it.
fn proof(ptr: &Ptr, inner: &[Ptr]) -> Vec<u8> {
    let mut out = Vec::new();
    let own = Ptr { seal: Seal::default(), ..*ptr };
    own.proof(&mut out);
    inner.iter().for_each(|p| p.proof(&mut out));
    out
}

/// The parts of an encrypted block: what is encrypted, and the pointers
pub fn parts<'a>(ptr: &Ptr, block: &'a [u8]) -> Result<(&'a [u8], Vec<Ptr>)> {
    let mut r = Reader(block);
    let size = if ptr.compressed || ptr.node { r.u32()? } else { ptr.len };
    Ok((r.take(size as usize)?, if ptr.node { pointers(block)? } else { Vec::new() }))
}

fn pointers(block: &[u8]) -> Result<Vec<Ptr>> {
    let mut r = Reader(block);
    let size = r.u32()? as usize;
    r.take(size)?;
    (0..r.u16()?).map(|_| Ptr::read(&mut r)).collect()
}
