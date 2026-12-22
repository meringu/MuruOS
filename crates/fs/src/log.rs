//! The log: what was done since the last commit
//!
//! `sync` makes changes safe by writing what was done to a fixed place, which takes one write and one flush. After a power
//! failure it is done again. A commit writes the changes themselves, and starts the log from the beginning.
//!
//! The checksum of each entry covers the one before it, and the first covers the start of the commit. So nothing that is
//! left from an earlier log can be taken for a part of this one.

use crate::bytes::{Reader, Writer};
use crate::files::{Attributes, Kind, Node};
use crate::pool::{FileSystem, Pool};
use crate::store::{SECTOR, UNIT};
use crate::sum::sum;
use crate::{Error, Result};
use alloc::vec::Vec;

/// With more than this, a commit is less to write.
const MOST: usize = 256 * 1024;
const HEAD: usize = 16;

const MAKE: u8 = 1;
const WRITE: u8 = 2;
const SET_SIZE: u8 = 3;
const SET_ATTRIBUTES: u8 = 4;
const ADD_NAME: u8 = 5;
const REMOVE: u8 = 6;
const RENAME: u8 = 7;
/// Several of these for one file system, encrypted
pub(crate) const SEALED: u8 = 8;

pub(crate) struct Log {
    /// The checksum of the last entry
    last: u64,
    /// How many sectors of the log have entries
    used: u64,
    /// What isn't in the log yet: file systems, and what was done to them
    waiting: Vec<(u64, Vec<u8>)>,
    size: usize,
    /// Too much was done for the log.
    full: bool,
    /// While it is read, nothing is added to it.
    pub replaying: bool,
}

impl Log {
    /// An empty one, after a commit whose start has this checksum
    pub fn new(start: u64) -> Log {
        Log { last: start, used: 0, waiting: Vec::new(), size: 0, full: false, replaying: false }
    }

    fn add(&mut self, fs: u64, what: u8, now: u64, f: impl FnOnce(&mut Vec<u8>)) {
        if self.full || self.replaying {
            return;
        }
        if self.waiting.last().is_none_or(|(last, _)| *last != fs) {
            self.waiting.push((fs, Vec::new()));
        }
        let (_, out) = self.waiting.last_mut().expect("it has one now");
        let before = out.len();
        out.u8(what);
        out.u64(now);
        f(out);
        self.size += out.len() - before;
        if self.size > MOST {
            self.waiting = Vec::new();
            self.full = true;
        }
    }

    pub fn make(&mut self, now: u64, folder: Node, name: &str, kind: Kind, mode: u16) {
        self.add(folder.fs, MAKE, now, |out| {
            node(out, folder);
            out.text(name);
            out.u8(kind as u8);
            out.u16(mode);
        });
    }
    pub fn write(&mut self, now: u64, file: Node, at: u64, data: &[u8]) {
        self.add(file.fs, WRITE, now, |out| {
            node(out, file);
            out.u64(at);
            out.u32(data.len() as u32);
            out.extend_from_slice(data);
        });
    }
    pub fn set_size(&mut self, now: u64, file: Node, size: u64) {
        self.add(file.fs, SET_SIZE, now, |out| {
            node(out, file);
            out.u64(size);
        });
    }
    pub fn set_attributes(&mut self, now: u64, file: Node, a: &Attributes) {
        self.add(file.fs, SET_ATTRIBUTES, now, |out| {
            node(out, file);
            out.u16(a.mode);
            out.u32(a.user);
            out.u32(a.group);
            out.u64(a.modified);
        });
    }
    pub fn add_name(&mut self, now: u64, file: Node, folder: Node, name: &str) {
        self.add(file.fs, ADD_NAME, now, |out| {
            node(out, file);
            node(out, folder);
            out.text(name);
        });
    }
    pub fn remove(&mut self, now: u64, folder: Node, name: &str, is_folder: bool) {
        self.add(folder.fs, REMOVE, now, |out| {
            node(out, folder);
            out.text(name);
            out.u8(is_folder as u8);
        });
    }
    pub fn rename(&mut self, now: u64, from: Node, name: &str, to: Node, new: &str) {
        self.add(from.fs, RENAME, now, |out| {
            node(out, from);
            out.text(name);
            node(out, to);
            out.text(new);
        });
    }
}

fn node(out: &mut Vec<u8>, node: Node) {
    out.u64(node.fs);
    out.u64(node.id);
}

fn read_node(r: &mut Reader) -> Result<Node> {
    Ok(Node { fs: r.u64()?, id: r.u64()? })
}

fn chained(last: u64, data: &[u8]) -> u64 {
    sum(&[last.to_le_bytes(), sum(data).to_le_bytes()].concat())
}

impl Pool {
    /// Makes sure that everything done so far survives a power failure.
    pub fn sync(&mut self) -> Result<()> {
        if self.log.full {
            return self.commit();
        }
        if self.log.waiting.is_empty() {
            return Ok(());
        }
        let mut data = Vec::new();
        for (fs, part) in core::mem::take(&mut self.log.waiting) {
            self.seal_log(fs, part, &mut data)?;
        }
        self.log.size = 0;
        let place = self.store.space.log();
        let sectors = (HEAD + data.len()).div_ceil(SECTOR) as u64;
        if (self.log.used + sectors) * SECTOR as u64 > (place.end - place.start) * UNIT as u64 {
            return self.commit();
        }
        let sum = chained(self.log.last, &data);
        let mut entry = Vec::with_capacity(sectors as usize * SECTOR);
        entry.u64(sum);
        entry.u64(data.len() as u64);
        entry.extend_from_slice(&data);
        entry.resize(sectors as usize * SECTOR, 0);
        self.store.raw.write_sectors(place.start * (UNIT / SECTOR) as u64 + self.log.used, &entry)?;
        self.store.raw.flush()?;
        self.log.last = sum;
        self.log.used += sectors;
        Ok(())
    }

    /// Does what is in the log again, after the pool was opened.
    pub(crate) fn replay(&mut self) -> Result<()> {
        let place = self.store.space.log();
        let mut best = Vec::new();
        // A disk that failed since the last commit has only the first part.
        for disk in 0..self.store.raw.disks.len() {
            let mut all = alloc::vec![0; ((place.end - place.start) as usize) * UNIT];
            if self.store.raw.read_from(disk, place.start, &mut all).is_err() {
                continue;
            }
            let (mut entries, mut last, mut rest) = (Vec::new(), self.log.last, &all[..]);
            while let Some((head, data)) = rest.split_at_checked(HEAD) {
                let word = |i: usize| u64::from_le_bytes(head[i..i + 8].try_into().unwrap());
                let Some(data) = usize::try_from(word(8)).ok().and_then(|len| data.get(..len)) else { break };
                if data.is_empty() || word(0) != chained(last, data) {
                    break;
                }
                last = word(0);
                entries.extend_from_slice(data);
                rest = rest.get((HEAD + data.len()).next_multiple_of(SECTOR)..).unwrap_or_default();
            }
            if entries.len() > best.len() {
                best = entries;
            }
        }
        if best.is_empty() {
            return Ok(());
        }
        self.do_all_again(&best)?;
        self.commit_always()?;
        // Files without a name go when their file system is used next.
        self.in_use.clear();
        Ok(())
    }

    pub(crate) fn do_all_again(&mut self, data: &[u8]) -> Result<()> {
        let now = self.now;
        self.log.replaying = true;
        let mut r = Reader(data);
        let mut result = Ok(());
        while !r.0.is_empty() && result.is_ok() {
            result = self.do_again(&mut r);
        }
        self.log.replaying = false;
        self.now = now;
        result
    }

    fn do_again(&mut self, r: &mut Reader) -> Result<()> {
        let what = r.u8()?;
        if what == SEALED {
            return self.keep_log(r);
        }
        self.now = r.u64()?;
        let node = read_node(r)?;
        if let alloc::collections::btree_map::Entry::Vacant(place) = self.in_use.entry(node.fs) {
            let info = self.table.get(&mut self.store, &crate::tree::Key::new(node.fs, crate::pool::FILES, 0))?;
            let info = crate::pool::Info::read(&info.ok_or(Error::Damaged)?)?;
            place.insert(FileSystem::new(info, false)).keeps_all = true;
        }
        match what {
            MAKE => {
                let (name, kind, mode) = (r.text()?, Kind::read(r.u8()?)?, r.u16()?);
                self.make(node, &name, kind, mode).map(|_| ())
            }
            WRITE => {
                let (at, len) = (r.u64()?, r.u32()? as usize);
                self.write(node, at, r.take(len)?)
            }
            SET_SIZE => self.set_size(node, r.u64()?),
            SET_ATTRIBUTES => {
                let old = self.attributes(node)?;
                let (mode, user, group, modified) = (r.u16()?, r.u32()?, r.u32()?, r.u64()?);
                self.set_attributes(node, &Attributes { mode, user, group, modified, ..old })
            }
            ADD_NAME => {
                let folder = read_node(r)?;
                self.add_name(node, folder, &r.text()?)
            }
            REMOVE => {
                let name = r.text()?;
                self.remove(node, &name, r.u8()? != 0)
            }
            RENAME => {
                let (name, to) = (r.text()?, read_node(r)?);
                self.rename(node, &name, to, &r.text()?)
            }
            _ => Err(Error::Damaged),
        }
    }
}
