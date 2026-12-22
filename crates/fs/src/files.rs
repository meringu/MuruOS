//! Files and folders in a file system
//!
//! Each file has a number. Its attributes, the names in a folder and the pieces of the contents are items in the tree.

use crate::bytes::{Reader, Writer};
use crate::pool::{FileSystem, Pool};
use crate::store::{Ptr, Store, UNIT};
use crate::sum::sum;
use crate::tree::Key;
use crate::{Error, Result};
use alloc::string::{String, ToString};
use alloc::vec::Vec;

pub const ROOT_FOLDER: u64 = 2;

/// Kinds of items
const ATTRIBUTES: u8 = 1;
const NAME: u8 = 2;
pub(crate) const DATA: u8 = 3;
/// A file without a name that a program still had open
const ORPHAN: u8 = 4;

/// The contents are in pieces of this size.
pub(crate) const RECORD: usize = 16 * UNIT;
/// Up to so many bytes are in the tree itself.
const SMALL: usize = 1024;
/// How many names can have the same checksum
const SAME: u64 = 16;

/// A file in a file system
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Node {
    pub fs: u64,
    pub id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File = 0,
    Folder = 1,
    /// Another path, which is the contents
    Link = 2,
}

impl Kind {
    pub(crate) fn read(n: u8) -> Result<Kind> {
        [Kind::File, Kind::Folder, Kind::Link].get(n as usize).copied().ok_or(Error::Damaged)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attributes {
    pub kind: Kind,
    /// Who may do what, as in Unix
    pub mode: u16,
    pub user: u32,
    pub group: u32,
    /// How many names it has. For a folder, how many files are in it.
    pub links: u32,
    pub size: u64,
    /// When the contents changed, when anything changed, and when it was made
    pub modified: u64,
    pub changed: u64,
    pub made: u64,
    /// The folder that a folder is in
    pub parent: u64,
}

impl Attributes {
    fn write(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.u8(self.kind as u8);
        out.u16(self.mode);
        [self.user, self.group, self.links].into_iter().for_each(|n| out.u32(n));
        [self.size, self.modified, self.changed, self.made, self.parent].into_iter().for_each(|n| out.u64(n));
        out
    }

    fn read(data: &[u8]) -> Result<Attributes> {
        let mut r = Reader(data);
        Ok(Attributes {
            kind: Kind::read(r.u8()?)?,
            mode: r.u16()?,
            user: r.u32()?,
            group: r.u32()?,
            links: r.u32()?,
            size: r.u64()?,
            modified: r.u64()?,
            changed: r.u64()?,
            made: r.u64()?,
            parent: r.u64()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub id: u64,
    pub kind: Kind,
    /// Where to go on after this one, which stays right when other names come and go
    pub next: u64,
}

impl Entry {
    fn read(key: &Key, value: &[u8]) -> Result<Entry> {
        let mut r = Reader(value);
        Ok(Entry { id: r.u64()?, kind: Kind::read(r.u8()?)?, name: r.text()?, next: key.at + 1 })
    }
}

/// The first place for a name. 0 to 15 aren't used, so that they are free for `.` and `..`.
fn place(name: &str) -> u64 {
    (sum(name.as_bytes()) >> 1 & !(SAME - 1)).max(SAME)
}

impl FileSystem {
    fn attributes(&self, store: &mut Store, id: u64) -> Result<Attributes> {
        let value = self.tree.get(store, &Key::new(id, ATTRIBUTES, 0))?;
        Attributes::read(&value.ok_or(Error::NotFound)?)
    }

    fn set(&mut self, store: &mut Store, id: u64, a: &Attributes) -> Result<()> {
        self.tree.put(store, Key::new(id, ATTRIBUTES, 0), a.write())
    }

    fn entry(&self, store: &mut Store, folder: u64, name: &str) -> Result<Option<(Key, Entry)>> {
        let first = place(name);
        let mut at = first;
        while let Some((key, value)) = self.tree.after(store, &Key::new(folder, NAME, at))? {
            if (key.id, key.kind) != (folder, NAME) || key.at >= first + SAME {
                break;
            }
            let entry = Entry::read(&key, &value)?;
            if entry.name == name {
                return Ok(Some((key, entry)));
            }
            at = key.at + 1;
        }
        Ok(None)
    }

    fn add_name(&mut self, store: &mut Store, folder: u64, name: &str, id: u64, kind: Kind) -> Result<()> {
        for at in (0..SAME).map(|n| place(name) + n) {
            let key = Key::new(folder, NAME, at);
            if self.tree.get(store, &key)?.is_none() {
                let mut value = Vec::new();
                value.u64(id);
                value.u8(kind as u8);
                value.text(name);
                return self.tree.put(store, key, value);
            }
        }
        Err(Error::NoSpace)
    }

    /// Changes the number of files in a folder, and its times.
    fn count(&mut self, store: &mut Store, folder: u64, more: i32, now: u64) -> Result<()> {
        let mut a = self.attributes(store, folder)?;
        a.links = a.links.wrapping_add_signed(more);
        (a.modified, a.changed) = (now, now);
        self.set(store, folder, &a)
    }

    /// A piece of a file, without the zeros at its end
    fn record(&self, store: &mut Store, id: u64, n: u64) -> Result<Vec<u8>> {
        if let Some(data) = self.records.get(&(id, n)) {
            return Ok(data.clone());
        }
        let mut out = Vec::new();
        match self.tree.get(store, &Key::new(id, DATA, n * RECORD as u64))?.as_deref().map(contents).transpose()? {
            None => {}
            Some(Contents::Here(data)) => out.extend_from_slice(data),
            Some(Contents::At(all)) => {
                for ptr in all {
                    out.extend_from_slice(&store.read(&ptr)?);
                }
            }
        }
        Ok(out)
    }

    /// Copies what is there of a piece from a place on.
    fn read_record(&self, store: &mut Store, id: u64, n: u64, from: usize, out: &mut [u8]) -> Result<()> {
        /// `data` is at `at` in the piece.
        fn copy(data: &[u8], at: usize, from: usize, out: &mut [u8]) {
            let (start, end) = (at.max(from), (at + data.len()).min(from + out.len()));
            if start < end {
                out[start - from..end - from].copy_from_slice(&data[start - at..end - at]);
            }
        }
        if let Some(data) = self.records.get(&(id, n)) {
            copy(data, 0, from, out);
            return Ok(());
        }
        let Some(value) = self.tree.get(store, &Key::new(id, DATA, n * RECORD as u64))? else { return Ok(()) };
        match contents(&value)? {
            Contents::Here(data) => copy(data, 0, from, out),
            Contents::At(all) => {
                let mut at = 0;
                for ptr in all {
                    if at < from + out.len() && at + ptr.len as usize > from {
                        copy(&store.read(&ptr)?, at, from, out);
                    }
                    at += ptr.len as usize;
                }
            }
        }
        Ok(())
    }

    /// Forgets the pieces of a file from one on.
    fn drop_records(&mut self, store: &mut Store, id: u64, first: u64, end: u64) -> Result<()> {
        while let Some((key, value)) = self.tree.after(store, &Key::new(id, DATA, first * RECORD as u64))? {
            if (key.id, key.kind) != (id, DATA) || key.at / RECORD as u64 >= end {
                break;
            }
            self.tree.remove(store, &key)?;
            if let Contents::At(all) = contents(&value)? {
                self.tree.dead.extend(all);
            }
        }
        Ok(())
    }

    /// Lets go of the blocks of an item that is about to change.
    pub(crate) fn forget(&mut self, store: &mut Store, key: &Key) -> Result<()> {
        if is_contents(key) {
            if let Some(Contents::At(all)) = self.tree.get(store, key)?.as_deref().map(contents).transpose()? {
                self.tree.dead.extend(all);
            }
        }
        Ok(())
    }

    /// Writes a piece of a file.
    pub(crate) fn put_contents(&mut self, store: &mut Store, key: Key, data: &[u8]) -> Result<()> {
        let mut value = Vec::new();
        if data.len() <= SMALL {
            value.u8(0);
            value.extend_from_slice(data);
        } else {
            let mut all = Vec::new();
            if let Err(e) = write_blocks(store, data, self.info.key, &mut all) {
                all.iter().try_for_each(|ptr| store.free(ptr))?;
                return Err(e);
            }
            value.u8(1);
            all.iter().for_each(|ptr| ptr.write(&mut value));
        }
        self.tree.put(store, key, value)
    }

    /// Removes a file that has no names, once no program has it open.
    fn erase(&mut self, store: &mut Store, id: u64) -> Result<()> {
        self.records.retain(|&(file, _), _| file != id);
        self.drop_records(store, id, 0, u64::MAX)?;
        self.tree.remove(store, &Key::new(id, ATTRIBUTES, 0))?;
        self.tree.remove(store, &Key::new(0, ORPHAN, id)).map(|_| ())
    }

    /// After one of its names is gone
    fn unlinked(&mut self, store: &mut Store, id: u64, now: u64) -> Result<()> {
        let mut a = self.attributes(store, id)?;
        if a.kind != Kind::Folder && a.links > 1 {
            a.links -= 1;
            a.changed = now;
            self.set(store, id, &a)
        } else if self.keeps_all || self.open.contains_key(&id) {
            a.links = 0;
            self.set(store, id, &a)?;
            self.tree.put(store, Key::new(0, ORPHAN, id), Vec::new())
        } else {
            self.erase(store, id)
        }
    }
}

pub(crate) enum Contents<'a> {
    Here(&'a [u8]),
    /// In blocks, one after the other. There are several if the disk had no place that was large enough.
    At(Vec<Ptr>),
}

pub(crate) fn contents(value: &[u8]) -> Result<Contents<'_>> {
    match value {
        [0, data @ ..] => Ok(Contents::Here(data)),
        [1, all @ ..] => {
            let (mut r, mut out) = (Reader(all), Vec::new());
            while !r.0.is_empty() {
                out.push(Ptr::read(&mut r)?);
            }
            Ok(Contents::At(out))
        }
        _ => Err(Error::Damaged),
    }
}

pub(crate) fn is_contents(key: &Key) -> bool {
    key.kind == DATA
}

fn write_blocks(store: &mut Store, data: &[u8], key: u32, out: &mut Vec<Ptr>) -> Result<()> {
    match store.write(data, key) {
        Ok(ptr) => out.push(ptr),
        Err(Error::NoSpace) if data.len() > UNIT => {
            let half = (data.len() / 2).next_multiple_of(UNIT);
            write_blocks(store, &data[..half], key, out)?;
            write_blocks(store, &data[half..], key, out)?;
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

impl Pool {
    fn files(&mut self, id: u64) -> Result<(&mut FileSystem, &mut Store)> {
        Ok((self.in_use.get_mut(&id).ok_or(Error::NotFound)?, &mut self.store))
    }

    pub(crate) fn make_root_folder(&mut self, id: u64) -> Result<()> {
        let now = self.now;
        let (fs, store) = self.writable(id)?;
        fs.set(store, ROOT_FOLDER, &new_attributes(Kind::Folder, 0o755, ROOT_FOLDER, now))
    }

    /// Removes the files that programs had open when the power failed.
    pub(crate) fn remove_orphans(&mut self, id: u64) -> Result<()> {
        let key = self.info(id)?.0.key;
        if self.is_locked(key) {
            // `find` does it again once it is unlocked.
            return Ok(());
        }
        loop {
            let (fs, store) = self.files(id)?;
            let next = fs.tree.after(store, &Key::new(0, ORPHAN, 0))?.filter(|(k, _)| (k.id, k.kind) == (0, ORPHAN));
            let Some((key, _)) = next.filter(|_| !fs.read_only && fs.open.is_empty()) else { return Ok(()) };
            let (fs, store) = self.writable(id)?;
            fs.erase(store, key.at)?;
        }
    }

    pub(crate) fn save_records(&mut self, id: u64) -> Result<()> {
        let (fs, store) = self.files(id)?;
        while let Some((&(file, n), data)) = fs.records.first_key_value() {
            let end = data.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
            let data = data[..end].to_vec();
            fs.drop_records(store, file, n, n + 1)?;
            let before = store.written;
            if !data.is_empty() {
                fs.put_contents(store, Key::new(file, DATA, n * RECORD as u64), &data)?;
            }
            fs.info.units += store.written - before;
            fs.records.pop_first();
        }
        Ok(())
    }

    pub fn attributes(&mut self, node: Node) -> Result<Attributes> {
        let (fs, store) = self.files(node.fs)?;
        fs.attributes(store, node.id)
    }

    /// Changes who may use a file, or its times. The kind, size and links stay as they are.
    pub fn set_attributes(&mut self, node: Node, new: &Attributes) -> Result<()> {
        self.reserve(node.fs, 0, false)?;
        let now = self.now;
        let (fs, store) = self.writable(node.fs)?;
        let old = fs.attributes(store, node.id)?;
        let &Attributes { mode, user, group, modified, .. } = new;
        fs.set(store, node.id, &Attributes { mode, user, group, modified, changed: now, ..old })?;
        self.log.set_attributes(now, node, new);
        Ok(())
    }

    /// A name in a folder
    pub fn lookup(&mut self, folder: Node, name: &str) -> Result<(Node, Kind)> {
        let (fs, store) = self.files(folder.fs)?;
        let a = fs.attributes(store, folder.id)?;
        if a.kind != Kind::Folder {
            return Err(Error::NotFolder);
        }
        match name {
            "." => return Ok((folder, Kind::Folder)),
            ".." => return Ok((Node { id: a.parent, ..folder }, Kind::Folder)),
            _ => {}
        }
        let (_, entry) = fs.entry(store, folder.id, name)?.ok_or(Error::NotFound)?;
        Ok((Node { id: entry.id, ..folder }, entry.kind))
    }

    /// Up to `most` names in a folder, from a place on. They are in no useful order.
    pub fn list_folder(&mut self, folder: Node, from: u64, most: usize) -> Result<Vec<Entry>> {
        let (fs, store) = self.files(folder.fs)?;
        if fs.attributes(store, folder.id)?.kind != Kind::Folder {
            return Err(Error::NotFolder);
        }
        let mut out: Vec<Entry> = Vec::new();
        let mut at = from;
        while out.len() < most {
            let next = fs.tree.after(store, &Key::new(folder.id, NAME, at))?;
            let Some((key, value)) = next.filter(|(k, _)| (k.id, k.kind) == (folder.id, NAME)) else { break };
            out.push(Entry::read(&key, &value)?);
            at = key.at + 1;
        }
        Ok(out)
    }

    /// Makes an empty file or folder.
    pub fn make(&mut self, folder: Node, name: &str, kind: Kind, mode: u16) -> Result<Node> {
        check_name(name)?;
        self.reserve(folder.fs, 0, false)?;
        let now = self.now;
        let (fs, store) = self.writable(folder.fs)?;
        let a = fs.attributes(store, folder.id)?;
        if a.kind != Kind::Folder {
            return Err(Error::NotFolder);
        }
        // Its last name was removed while a program had it as its current folder.
        if folder.id != ROOT_FOLDER && fs.tree.get(store, &Key::new(0, ORPHAN, folder.id))?.is_some() {
            return Err(Error::NotFound);
        }
        if fs.entry(store, folder.id, name)?.is_some() {
            return Err(Error::Exists);
        }
        let id = fs.info.next_node;
        fs.info.next_node += 1;
        fs.set(store, id, &new_attributes(kind, mode, folder.id, now))?;
        fs.add_name(store, folder.id, name, id, kind)?;
        fs.count(store, folder.id, 1, now)?;
        self.log.make(now, folder, name, kind, mode);
        Ok(Node { id, ..folder })
    }

    pub fn make_link(&mut self, folder: Node, name: &str, to: &str) -> Result<Node> {
        if to.is_empty() || to.len() > UNIT {
            return Err(Error::Invalid);
        }
        let node = self.make(folder, name, Kind::Link, 0o777)?;
        self.write(node, 0, to.as_bytes())?;
        Ok(node)
    }

    pub fn read_link(&mut self, node: Node) -> Result<String> {
        let a = self.attributes(node)?;
        if a.kind != Kind::Link {
            return Err(Error::Invalid);
        }
        let mut data = alloc::vec![0; a.size as usize];
        self.read(node, 0, &mut data)?;
        String::from_utf8(data).map_err(|_| Error::Damaged)
    }

    /// Gives a file another name.
    pub fn add_name(&mut self, node: Node, folder: Node, name: &str) -> Result<()> {
        check_name(name)?;
        if node.fs != folder.fs {
            return Err(Error::Invalid);
        }
        self.reserve(node.fs, 0, false)?;
        let now = self.now;
        let (fs, store) = self.writable(node.fs)?;
        let mut a = fs.attributes(store, node.id)?;
        if a.kind == Kind::Folder {
            return Err(Error::IsFolder);
        }
        if fs.entry(store, folder.id, name)?.is_some() {
            return Err(Error::Exists);
        }
        if a.links == 0 {
            fs.tree.remove(store, &Key::new(0, ORPHAN, node.id))?;
        }
        a.links += 1;
        a.changed = now;
        fs.set(store, node.id, &a)?;
        fs.add_name(store, folder.id, name, node.id, a.kind)?;
        fs.count(store, folder.id, 1, now)?;
        self.log.add_name(now, node, folder, name);
        Ok(())
    }

    /// Removes a name. The file goes with its last one, or when the last program closes it.
    pub fn remove(&mut self, folder: Node, name: &str, is_folder: bool) -> Result<()> {
        self.reserve(folder.fs, 0, true)?;
        let now = self.now;
        let (fs, store) = self.writable(folder.fs)?;
        let (key, entry) = fs.entry(store, folder.id, name)?.ok_or(Error::NotFound)?;
        match (entry.kind == Kind::Folder, is_folder) {
            (true, false) => return Err(Error::IsFolder),
            (false, true) => return Err(Error::NotFolder),
            (true, true) if fs.attributes(store, entry.id)?.links != 0 => return Err(Error::NotEmpty),
            _ => {}
        }
        fs.tree.remove(store, &key)?;
        fs.count(store, folder.id, -1, now)?;
        fs.unlinked(store, entry.id, now)?;
        self.log.remove(now, folder, name, is_folder);
        Ok(())
    }

    /// Moves a name. A file or an empty folder that has the new name already is replaced.
    pub fn rename(&mut self, from: Node, name: &str, to: Node, new: &str) -> Result<()> {
        check_name(new)?;
        if from.fs != to.fs {
            return Err(Error::Invalid);
        }
        self.reserve(from.fs, 0, false)?;
        let now = self.now;
        let (fs, store) = self.writable(from.fs)?;
        let (key, entry) = fs.entry(store, from.id, name)?.ok_or(Error::NotFound)?;
        if fs.attributes(store, to.id)?.kind != Kind::Folder {
            return Err(Error::NotFolder);
        }
        if entry.kind == Kind::Folder {
            // Not into itself
            let mut at = to.id;
            while at != ROOT_FOLDER {
                if at == entry.id {
                    return Err(Error::Invalid);
                }
                at = fs.attributes(store, at)?.parent;
            }
        }
        if let Some((old_key, old)) = fs.entry(store, to.id, new)? {
            if old.id == entry.id {
                return Ok(());
            }
            match (entry.kind == Kind::Folder, old.kind == Kind::Folder) {
                (true, false) => return Err(Error::NotFolder),
                (false, true) => return Err(Error::IsFolder),
                (true, true) if fs.attributes(store, old.id)?.links != 0 => return Err(Error::NotEmpty),
                _ => {}
            }
            fs.tree.remove(store, &old_key)?;
            fs.count(store, to.id, -1, now)?;
            fs.unlinked(store, old.id, now)?;
        }
        fs.tree.remove(store, &key)?;
        fs.count(store, from.id, -1, now)?;
        fs.add_name(store, to.id, new, entry.id, entry.kind)?;
        fs.count(store, to.id, 1, now)?;
        let mut a = fs.attributes(store, entry.id)?;
        a.changed = now;
        if a.kind == Kind::Folder {
            a.parent = to.id;
        }
        fs.set(store, entry.id, &a)?;
        self.log.rename(now, from, name, to, new);
        Ok(())
    }

    /// Reads from a place in a file, and says how many bytes there were.
    pub fn read(&mut self, node: Node, at: u64, out: &mut [u8]) -> Result<usize> {
        let (fs, store) = self.files(node.fs)?;
        let a = fs.attributes(store, node.id)?;
        if a.kind == Kind::Folder {
            return Err(Error::IsFolder);
        }
        let n = (out.len() as u64).min(a.size.saturating_sub(at)) as usize;
        let mut done = 0;
        while done < n {
            let place = at + done as u64;
            let (number, from) = (place / RECORD as u64, (place % RECORD as u64) as usize);
            let part = &mut out[done..n];
            let len = part.len().min(RECORD - from);
            let part = &mut part[..len];
            part.fill(0);
            fs.read_record(store, node.id, number, from, part)?;
            done += len;
        }
        Ok(n)
    }

    pub fn write(&mut self, node: Node, at: u64, data: &[u8]) -> Result<()> {
        at.checked_add(data.len() as u64).filter(|&end| end < 1 << 62).ok_or(Error::Invalid)?;
        let mut done = 0;
        while done < data.len() {
            self.reserve(node.fs, 17, false)?;
            let (fs, store) = self.writable(node.fs)?;
            if fs.attributes(store, node.id)?.kind == Kind::Folder {
                return Err(Error::IsFolder);
            }
            let place = at + done as u64;
            let (number, from) = (place / RECORD as u64, (place % RECORD as u64) as usize);
            let len = (data.len() - done).min(RECORD - from);
            if !fs.records.contains_key(&(node.id, number)) {
                let old = if len == RECORD { Vec::new() } else { fs.record(store, node.id, number)? };
                fs.records.insert((node.id, number), old);
            }
            let record = fs.records.get_mut(&(node.id, number)).expect("it was just put there");
            if record.len() < from + len {
                record.resize(from + len, 0);
            }
            record[from..from + len].copy_from_slice(&data[done..done + len]);
            self.touch(node, |a| a.size.max(place + len as u64))?;
            self.log.write(self.now, node, place, &data[done..done + len]);
            done += len;
        }
        Ok(())
    }

    /// Makes a file shorter, or longer with zeros.
    pub fn set_size(&mut self, node: Node, size: u64) -> Result<()> {
        if size >= 1 << 62 {
            return Err(Error::Invalid);
        }
        self.reserve(node.fs, 17, true)?;
        let (fs, store) = self.writable(node.fs)?;
        let a = fs.attributes(store, node.id)?;
        if a.kind == Kind::Folder {
            return Err(Error::IsFolder);
        }
        if size < a.size {
            let (number, rest) = (size / RECORD as u64, (size % RECORD as u64) as usize);
            let mut last = if rest == 0 { Vec::new() } else { fs.record(store, node.id, number)? };
            let first = if last.len() > rest { number } else { number + (rest != 0) as u64 };
            fs.records.retain(|&(id, n), _| id != node.id || n < first);
            fs.drop_records(store, node.id, first, u64::MAX)?;
            if last.len() > rest {
                last.truncate(rest);
                fs.records.insert((node.id, number), last);
            }
        }
        self.touch(node, |_| size)?;
        self.log.set_size(self.now, node, size);
        Ok(())
    }

    fn touch(&mut self, node: Node, size: impl FnOnce(&Attributes) -> u64) -> Result<()> {
        let now = self.now;
        let (fs, store) = self.writable(node.fs)?;
        let mut a = fs.attributes(store, node.id)?;
        a.size = size(&a);
        (a.modified, a.changed) = (now, now);
        fs.set(store, node.id, &a)
    }

    /// A program has opened a file: it stays until `close`, even without a name.
    pub fn hold(&mut self, node: Node) -> Result<()> {
        *self.files(node.fs)?.0.open.entry(node.id).or_insert(0) += 1;
        Ok(())
    }

    pub fn close(&mut self, node: Node) -> Result<()> {
        let (fs, store) = self.files(node.fs)?;
        let count = fs.open.get_mut(&node.id).ok_or(Error::Invalid)?;
        *count -= 1;
        if *count > 0 {
            return Ok(());
        }
        fs.open.remove(&node.id);
        if fs.read_only || fs.tree.get(store, &Key::new(0, ORPHAN, node.id))?.is_none() {
            return Ok(());
        }
        let (fs, store) = self.writable(node.fs)?;
        fs.erase(store, node.id)
    }
}

fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.len() > 255 || name.contains(['/', '\0']) {
        return Err(Error::Invalid);
    }
    Ok(())
}

fn new_attributes(kind: Kind, mode: u16, parent: u64, now: u64) -> Attributes {
    let links = (kind != Kind::Folder) as u32;
    Attributes { kind, mode, user: 0, group: 0, links, size: 0, modified: now, changed: now, made: now, parent }
}

impl core::fmt::Display for Entry {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        f.write_str(&self.name.to_string())
    }
}
