//! Copies of file systems in other pools
//!
//! A stream has a snapshot, or only what changed since an older one. It compares the two trees, and passes over nodes that
//! both have, so its time depends on how much changed. The receiver collects it in a file system that nothing shows, and
//! puts that in place with one commit: a stream that is cut off changes nothing.

use crate::bytes::{Reader, Writer};
use crate::files::{contents, is_contents, Contents, RECORD};
use crate::pool::{FileSystem, Info, Pool, FILES};
use crate::store::Ptr;
use crate::sum::sum;
use crate::tree::{after_own, find, Key, VALUE};
use crate::{Error, Result};
use alloc::string::String;
use alloc::vec::Vec;

const MAGIC: &[u8; 8] = b"MURUCOPY";
const VERSION: u16 = 1;
const PUT: u8 = 1;
const DATA: u8 = 2;
const DELETE: u8 = 3;
const END: u8 = 4;

/// A part of the stream has at least this much before it is sent.
const PART: usize = 64 * 1024;
const HEAD: usize = 16;

type Item = (Key, Vec<u8>);

/// Makes the stream, a part at a time.
pub struct Sender {
    /// Snapshots that have to stay until the end
    needs: Vec<u64>,
    old: Option<Ptr>,
    new: Option<Ptr>,
    /// Where to go on, and the next item in each tree
    key: Option<Key>,
    next: [Option<Item>; 2],
    head: Vec<u8>,
    count: u64,
    last: u64,
    done: bool,
}

struct Head {
    /// The snapshot that the receiver has to have already, or 0
    from: u64,
    global: u64,
    time: u64,
    next_node: u64,
    name: String,
}

/// Takes a stream in pieces of any size.
pub struct Receiver {
    name: String,
    /// The file system that collects it
    place: u64,
    head: Option<Head>,
    buffer: Vec<u8>,
    count: u64,
    last: u64,
    done: bool,
}

fn place_for(name: &str) -> String {
    alloc::format!("\0{name}")
}

impl Pool {
    /// Sends a snapshot. With `from`, only what is different from that snapshot, which the receiver must have.
    pub fn send(&mut self, from: Option<u64>, to: u64) -> Result<Sender> {
        let new = self.snapshot_info(to)?;
        let old = from.map(|id| self.snapshot_info(id)).transpose()?;
        let mut head = MAGIC.to_vec();
        head.u16(VERSION);
        for n in [old.as_ref().map_or(0, |s| s.global), new.global, new.time, new.next_node] {
            head.u64(n);
        }
        head.text(&new.name);
        Ok(Sender {
            needs: from.into_iter().chain([to]).collect(),
            old: old.and_then(|s| s.root),
            new: new.root,
            key: Some(Key::new(0, 0, 0)),
            next: [None, None],
            head,
            count: 0,
            last: 0,
            done: false,
        })
    }

    /// Prepares for a stream. The file system `name` changes in `finish`, and has to be new if the stream has everything.
    pub fn receive(&mut self, name: &str) -> Result<Receiver> {
        crate::pool::check_name(name)?;
        let (name, buffer) = (name.into(), Vec::new());
        Ok(Receiver { name, place: 0, head: None, buffer, count: 0, last: 0, done: false })
    }

    /// Lets a copy change, which ends its connection with the one it is from. Or stops changes to a file system.
    pub fn set_copy(&mut self, id: u64, copy: bool) -> Result<()> {
        self.commit()?;
        let (mut info, _) = self.info(id)?;
        info.copy = copy;
        self.put_info(id, &info)?;
        if let Some(fs) = self.in_use.get_mut(&id) {
            (fs.info, fs.read_only) = (info, copy);
        }
        self.commit()?;
        self.remove_orphans(id)
    }
}

impl Sender {
    /// The next part of the stream, or nothing after the last one
    pub fn next(&mut self, pool: &mut Pool) -> Result<Option<Vec<u8>>> {
        if self.done {
            return Ok(None);
        }
        for &id in &self.needs {
            pool.snapshot_info(id)?;
        }
        let mut out = core::mem::take(&mut self.head);
        while out.len() < PART {
            let Some((key, value)) = self.next_change(pool)? else {
                out.u8(END);
                out.u64(self.count);
                self.done = true;
                break;
            };
            self.count += 1;
            let Some(value) = value else {
                out.u8(DELETE);
                key.write(&mut out);
                continue;
            };
            let blocks = if is_contents(&key) { contents(&value)? } else { Contents::Here(&value) };
            if let Contents::At(blocks) = blocks {
                out.u8(DATA);
                key.write(&mut out);
                out.u32(blocks.iter().map(|b| b.len).sum());
                for block in blocks {
                    out.extend_from_slice(&pool.store.read(&block)?);
                }
            } else {
                out.u8(PUT);
                key.write(&mut out);
                out.u16(value.len() as u16);
                out.extend_from_slice(&value);
            }
        }
        let packed = lz4_flex::block::compress(&out);
        let data = if packed.len() < out.len() { &packed } else { &out };
        let mut part = Vec::with_capacity(HEAD + data.len());
        part.u32(data.len() as u32);
        part.u32(out.len() as u32);
        self.last = chained(self.last, &part, data);
        part.u64(self.last);
        part.extend_from_slice(data);
        Ok(Some(part))
    }

    /// The next key with another value in the new tree, or without one
    fn next_change(&mut self, pool: &mut Pool) -> Result<Option<(Key, Option<Vec<u8>>)>> {
        while let Some(key) = self.key {
            let store = &mut pool.store;
            for (i, (own, other)) in [(self.old, self.new), (self.new, self.old)].into_iter().enumerate() {
                if self.next[i].as_ref().is_none_or(|(k, _)| *k < key) {
                    self.next[i] = own.map_or(Ok(None), |own| after_own(store, &own, other.as_ref(), &key))?;
                }
            }
            let Some(key) = self.next.iter().flatten().map(|i| i.0).min() else {
                self.key = None;
                break;
            };
            self.key = key.next();
            let mut value = |root: Option<Ptr>| root.map_or(Ok(None), |root| find(store, &root, &key));
            let (old, new) = (value(self.old)?, value(self.new)?);
            if old != new {
                return Ok(Some((key, new)));
            }
        }
        Ok(None)
    }
}

fn chained(last: u64, sizes: &[u8], data: &[u8]) -> u64 {
    let mut all = last.to_le_bytes().to_vec();
    all.extend_from_slice(sizes);
    all.u64(sum(data));
    sum(&all)
}

impl Receiver {
    /// Takes the next bytes of the stream. After an error, the rest of it is of no use.
    pub fn push(&mut self, pool: &mut Pool, data: &[u8]) -> Result<()> {
        self.buffer.extend_from_slice(data);
        let buffer = core::mem::take(&mut self.buffer);
        let mut r = Reader(&buffer);
        while let Some((head, rest)) = r.0.split_at_checked(HEAD) {
            let mut head = Reader(head);
            let (packed, len, sum) = (head.u32()? as usize, head.u32()? as usize, head.u64()?);
            if self.done || packed > len || len > 4 * PART {
                return Err(Error::Damaged);
            }
            let Some(data) = rest.get(..packed) else { break };
            if chained(self.last, &r.0[..8], data) != sum {
                return Err(Error::Damaged);
            }
            self.last = sum;
            if packed < len {
                let mut out = alloc::vec![0; len];
                if lz4_flex::block::decompress_into(data, &mut out).ok() != Some(len) {
                    return Err(Error::Damaged);
                }
                self.part(pool, &out)?;
            } else {
                self.part(pool, data)?;
            }
            r.0 = &rest[packed..];
        }
        self.buffer = r.0.to_vec();
        Ok(())
    }

    fn part(&mut self, pool: &mut Pool, data: &[u8]) -> Result<()> {
        let mut r = Reader(data);
        if self.head.is_none() {
            if r.take(8)? != MAGIC || r.u16()? != VERSION {
                return Err(Error::Invalid);
            }
            let (from, global, time, next_node) = (r.u64()?, r.u64()?, r.u64()?, r.u64()?);
            let head = Head { from, global, time, next_node, name: r.text()? };
            self.place = pool.start_copy(&self.name, &head)?;
            self.head = Some(head);
        }
        while !r.0.is_empty() {
            let what = r.u8()?;
            if self.done {
                return Err(Error::Damaged);
            }
            if what == END {
                if r.u64()? != self.count {
                    return Err(Error::Damaged);
                }
                self.done = true;
                continue;
            }
            self.count += 1;
            let key = Key::read(&mut r)?;
            match what {
                PUT => {
                    let len = r.u16()? as usize;
                    let value = r.take(len)?;
                    // Where blocks are isn't the same here.
                    if len > VALUE || is_contents(&key) && value.first() != Some(&0) {
                        return Err(Error::Damaged);
                    }
                    pool.change_copy(self.place, key, Some(Contents::Here(value)), &[])?;
                }
                DATA => {
                    let len = r.u32()? as usize;
                    if len > RECORD || !is_contents(&key) {
                        return Err(Error::Damaged);
                    }
                    pool.change_copy(self.place, key, Some(Contents::At(Vec::new())), r.take(len)?)?;
                }
                DELETE => pool.change_copy(self.place, key, None, &[])?,
                _ => return Err(Error::Damaged),
            }
        }
        Ok(())
    }

    /// Puts what was received in place, and gives the number of its snapshot.
    pub fn finish(self, pool: &mut Pool) -> Result<u64> {
        let head = self.head.filter(|_| self.done && self.buffer.is_empty()).ok_or(Error::Damaged)?;
        pool.finish_copy(&self.name, self.place, &head)
    }
}

impl Pool {
    fn start_copy(&mut self, name: &str, head: &Head) -> Result<u64> {
        self.commit()?;
        let all = self.list()?;
        let id_of = |name: &str| all.iter().find(|(_, info)| info.name == name).map(|(id, _)| *id);
        let place = place_for(name);
        if let Some(old) = id_of(&place) {
            // From a stream that was cut off
            self.remove_file_system(old)?;
        }
        let target = id_of(name);
        if head.from == 0 {
            if target.is_some() {
                return Err(Error::Exists);
            }
            let (id, dead) = (self.id(), self.id());
            let info = Info { name: place, next_node: head.next_node, dead, copy: true, ..Info::default() };
            self.put_info(id, &info)?;
            self.in_use.insert(id, FileSystem::new(info, true));
            self.commit()?;
            return Ok(id);
        }
        let base = self.base(target.ok_or(Error::NotFound)?, head)?;
        let id = self.clone_to(base, place, true)?;
        self.in_use.get_mut(&id).ok_or(Error::NotFound)?.info.next_node = head.next_node;
        Ok(id)
    }

    /// The snapshot that a stream goes on from. Nothing can have changed since.
    fn base(&mut self, target: u64, head: &Head) -> Result<u64> {
        let (info, _) = self.info(target)?;
        let latest = self.snapshots(target)?.pop().ok_or(Error::Different)?;
        if latest.global == head.global {
            return Err(Error::Exists);
        }
        if latest.global != head.from || latest.root != info.root {
            return Err(Error::Different);
        }
        Ok(latest.id)
    }

    fn change_copy(&mut self, id: u64, key: Key, value: Option<Contents>, data: &[u8]) -> Result<()> {
        self.reserve(id, 17, false)?;
        let fs = self.in_use.get_mut(&id).ok_or(Error::NotFound)?;
        fs.changed = true;
        let store = &mut self.store;
        fs.forget(store, &key)?;
        match value {
            None => fs.tree.remove(store, &key).map(|_| ()),
            Some(Contents::Here(value)) => fs.tree.put(store, key, value.to_vec()),
            Some(Contents::At(_)) => {
                let before = store.written;
                fs.put_contents(store, key, data)?;
                fs.info.units += store.written - before;
                Ok(())
            }
        }
    }

    fn finish_copy(&mut self, name: &str, place: u64, head: &Head) -> Result<u64> {
        let all = self.list()?;
        let target = all.iter().find(|(_, info)| info.name == name).map(|(id, _)| *id);
        if head.from == 0 {
            if target.is_some() {
                return Err(Error::Exists);
            }
            let id = self.take_snapshot(place, &head.name, head.global, head.time)?;
            let (mut info, _) = self.info(place)?;
            info.name = name.into();
            self.put_info(place, &info)?;
            self.in_use.remove(&place);
            self.commit()?;
            return Ok(id);
        }
        let target = target.ok_or(Error::NotFound)?;
        self.commit()?;
        let base = self.base(target, head)?;
        let id = self.take_snapshot(place, &head.name, head.global, head.time)?;
        // The snapshot and the files go from one file system to the other, all in the next commit.
        let (new, _) = self.info(place)?;
        let (mut info, _) = self.info(target)?;
        let mut s = self.snapshot_info(id)?;
        (s.of, s.before) = (target, base);
        self.put_snapshot(&s)?;
        let mut base = self.snapshot_info(base)?;
        base.clones -= 1;
        self.put_snapshot(&base)?;
        (info.root, info.units, info.next_node) = (new.root, new.units, new.next_node);
        (info.latest, info.since, info.dead) = (new.latest, new.since, new.dead);
        self.put_info(target, &info)?;
        self.in_use.remove(&place);
        self.table.remove(&mut self.store, &Key::new(place, FILES, 0))?;
        if let Some(fs) = self.in_use.get_mut(&target) {
            let open = core::mem::take(&mut fs.open);
            *fs = FileSystem::new(info, fs.read_only);
            fs.open = open;
        }
        self.commit()?;
        Ok(id)
    }
}
