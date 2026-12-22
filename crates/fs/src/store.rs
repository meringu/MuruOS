//! Blocks on disks: checksums, compression, copies on several disks, and a cache

use crate::bytes::{Reader, Writer};
use crate::space::Space;
use crate::sum::sum;
use crate::{Error, Result};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::vec::Vec;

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
}

pub const PTR: usize = 31;

impl Ptr {
    pub fn write(&self, out: &mut Vec<u8>) {
        out.u64(self.at);
        out.u64(self.birth);
        out.u64(self.sum);
        out.u32(self.len);
        out.u16(self.units);
        out.u8(self.compressed as u8);
    }

    pub fn read(r: &mut Reader) -> Result<Ptr> {
        Ok(Ptr {
            at: r.u64()?,
            birth: r.u64()?,
            sum: r.u64()?,
            len: r.u32()?,
            units: r.u16()?,
            compressed: r.u8()? != 0,
        })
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
    /// The number of the commit that changes now go to
    pub commit: u64,
    /// How many units were written so far
    pub written: u64,
    /// How many bad copies were replaced by good ones
    pub repaired: u64,
}

impl Store {
    pub fn new(raw: Raw, space: Space, commit: u64, cache: usize) -> Store {
        let cache = Cache { blocks: BTreeMap::new(), uses: BTreeMap::new(), clock: 0, size: 0, room: cache };
        Store { raw, space, cache, commit, written: 0, repaired: 0 }
    }

    pub fn read(&mut self, ptr: &Ptr) -> Result<Rc<[u8]>> {
        if let Some(data) = self.cache.get(ptr.at) {
            return Ok(data);
        }
        let data = self.read_copies(ptr, false)?;
        self.cache.put(ptr.at, data.clone());
        Ok(data)
    }

    /// Reads a block from the first disk that has it right, or checks the copy on every disk. Bad copies are replaced.
    pub fn read_copies(&mut self, ptr: &Ptr, all: bool) -> Result<Rc<[u8]>> {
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
        let len = ptr.len as usize;
        if !ptr.compressed {
            return good.get(..len).map(Rc::from).ok_or(Error::Damaged);
        }
        let mut r = Reader(&good);
        let packed = r.u32()? as usize;
        let mut data = alloc::vec![0; len];
        match lz4_flex::block::decompress_into(r.take(packed)?, &mut data) {
            Ok(n) if n == len => Ok(data.into()),
            _ => Err(Error::Damaged),
        }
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

    /// Writes a block to a free place.
    pub fn write(&mut self, data: &[u8]) -> Result<Ptr> {
        let packed = lz4_flex::block::compress(data);
        let compressed = (packed.len() + 4).div_ceil(UNIT) < data.len().div_ceil(UNIT);
        let mut block = Vec::new();
        if compressed {
            block.u32(packed.len() as u32);
            block.extend_from_slice(&packed);
        } else {
            block.extend_from_slice(data);
        }
        block.resize(block.len().next_multiple_of(UNIT), 0);
        let units = block.len() / UNIT;
        let at = self.space.take(&mut self.raw, units as u64)?;
        self.raw.write(at, &block)?;
        self.written += units as u64;
        self.cache.put(at, data.into());
        let len = data.len() as u32;
        Ok(Ptr { at, birth: self.commit, sum: sum(&block), len, units: units as u16, compressed })
    }

    /// Gives back a block that nothing points to any more.
    pub fn free(&mut self, ptr: &Ptr) -> Result<()> {
        self.cache.remove(ptr.at);
        let new = ptr.birth == self.commit;
        self.space.give(&mut self.raw, ptr.at, ptr.units as u64, self.commit, new)
    }
}
