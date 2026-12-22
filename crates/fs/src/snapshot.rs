//! Snapshots, clones, going back, and checking everything
//!
//! A block that a file system stops using is freed if it is newer than the last snapshot. Otherwise it goes to the list of
//! dead blocks of the file system, which the next snapshot takes over: the list of a snapshot has what the one before it
//! still needs. So a snapshot can be removed without looking at the files.

use crate::bytes::{Reader, Writer};
use crate::files::{contents, is_contents, Contents};
use crate::pool::{check_name, FileSystem, Info, Pool, FILES, SNAPSHOT};
use crate::space::Space;
use crate::store::{Ptr, Store, SECTOR, UNIT};
use crate::tree::{walk, Key};
use crate::{Error, Result};
use alloc::collections::BTreeSet;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub id: u64,
    /// The file system it is from
    pub of: u64,
    pub name: String,
    /// The commit that wrote it
    pub commit: u64,
    /// When it was made
    pub time: u64,
    /// Tells it from all others, also in other pools
    pub global: u64,
    pub(crate) root: Option<Ptr>,
    /// The one before it, or 0, and the commit of that one or of the origin of a clone
    pub(crate) before: u64,
    since: u64,
    dead: u64,
    pub(crate) next_node: u64,
    units: u64,
    pub clones: u64,
}

impl Snapshot {
    /// How many bytes its files have on the disk. Others can have the same blocks.
    pub fn bytes(&self) -> u64 {
        self.units * UNIT as u64
    }

    fn write(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.text(&self.name);
        out.u8(self.root.is_some() as u8);
        self.root.unwrap_or_default().write(&mut out);
        for n in [
            self.of,
            self.commit,
            self.time,
            self.global,
            self.before,
            self.since,
            self.dead,
            self.next_node,
            self.units,
            self.clones,
        ] {
            out.u64(n);
        }
        out
    }

    fn read(id: u64, data: &[u8]) -> Result<Snapshot> {
        let mut r = Reader(data);
        let name = r.text()?;
        let has_root = r.u8()? != 0;
        let root = Ptr::read(&mut r)?;
        Ok(Snapshot {
            id,
            name,
            root: has_root.then_some(root),
            of: r.u64()?,
            commit: r.u64()?,
            time: r.u64()?,
            global: r.u64()?,
            before: r.u64()?,
            since: r.u64()?,
            dead: r.u64()?,
            next_node: r.u64()?,
            units: r.u64()?,
            clones: r.u64()?,
        })
    }
}

/// What `scrub` found
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Scrubbed {
    pub blocks: u64,
    /// Copies that were wrong, and were replaced
    pub repaired: u64,
    /// Blocks without a right copy
    pub damaged: u64,
    /// Whether the units in use are the ones that something points to
    pub space_is_right: bool,
}

impl Pool {
    /// The snapshots of a file system, the oldest first
    pub fn snapshots(&mut self, fs: u64) -> Result<Vec<Snapshot>> {
        let all = self.all_of(SNAPSHOT)?.into_iter().map(|(id, value)| Snapshot::read(id, &value));
        let mut all = all.filter(|s| s.as_ref().map_or(true, |s| s.of == fs)).collect::<Result<Vec<_>>>()?;
        all.sort_by_key(|s| s.commit);
        Ok(all)
    }

    pub(crate) fn snapshot_info(&mut self, id: u64) -> Result<Snapshot> {
        let value = self.table.get(&mut self.store, &Key::new(id, SNAPSHOT, 0))?;
        Snapshot::read(id, &value.ok_or(Error::NotFound)?)
    }

    pub(crate) fn put_snapshot(&mut self, s: &Snapshot) -> Result<()> {
        self.table.put(&mut self.store, Key::new(s.id, SNAPSHOT, 0), s.write())
    }

    /// Keeps a file system as it is now. This takes the same time for any size. `global` has to be random.
    pub fn snapshot(&mut self, fs: u64, name: &str, global: u64) -> Result<u64> {
        let key = self.info(fs)?.0.key;
        if self.is_locked(key) {
            return Err(Error::Locked);
        }
        self.take_snapshot(fs, name, global, self.now)
    }

    pub(crate) fn take_snapshot(&mut self, fs: u64, name: &str, global: u64, time: u64) -> Result<u64> {
        check_name(name)?;
        if self.snapshots(fs)?.iter().any(|s| s.name == name) {
            return Err(Error::Exists);
        }
        self.reserve(fs, 0, false)?;
        // Always, so that no two snapshots are from the same commit.
        self.commit_always()?;
        let commit = self.last_commit();
        let (id, dead) = (self.id(), self.id());
        let (mut info, open) = self.info(fs)?;
        let s = Snapshot {
            id,
            of: fs,
            name: name.to_string(),
            commit,
            time,
            global,
            root: info.root,
            before: info.latest,
            since: info.since,
            dead: info.dead,
            next_node: info.next_node,
            units: info.units,
            clones: 0,
        };
        (info.latest, info.since, info.dead) = (id, commit, dead);
        self.put_info(fs, &info)?;
        if open {
            self.in_use.get_mut(&fs).expect("it is open").info = info;
        }
        self.put_snapshot(&s)?;
        self.commit()?;
        Ok(id)
    }

    /// Makes the files of a snapshot readable, under its number.
    pub fn open_snapshot(&mut self, id: u64) -> Result<u64> {
        let s = self.snapshot_info(id)?;
        let info = Info {
            name: s.name,
            root: s.root,
            next_node: s.next_node,
            units: s.units,
            key: s.root.map_or(0, |root| root.key),
            ..Info::default()
        };
        self.in_use.entry(id).or_insert_with(|| FileSystem::new(info, true));
        Ok(id)
    }

    /// Stops using a snapshot or a file system.
    pub fn leave(&mut self, id: u64) -> Result<()> {
        if self.in_use.get(&id).is_some_and(|fs| !fs.open.is_empty()) {
            return Err(Error::Busy);
        }
        self.commit()?;
        self.in_use.remove(&id);
        Ok(())
    }

    pub fn remove_snapshot(&mut self, id: u64) -> Result<()> {
        let s = self.snapshot_info(id)?;
        if s.clones > 0 {
            return Err(Error::Busy);
        }
        self.leave(id)?;
        self.commit()?;
        // What only this snapshot had is in the list of the next one, or of the file system.
        let next = self.snapshots(s.of)?.into_iter().find(|n| n.before == id);
        let list = match next {
            Some(mut next) => {
                let list = next.dead;
                (next.before, next.since, next.dead) = (s.before, s.since, s.dead);
                self.put_snapshot(&next)?;
                list
            }
            None => {
                let (mut info, open) = self.info(s.of)?;
                let list = info.dead;
                (info.latest, info.since, info.dead) = (s.before, s.since, s.dead);
                self.put_info(s.of, &info)?;
                if open {
                    self.in_use.get_mut(&s.of).expect("it is open").info = info;
                }
                list
            }
        };
        let (kept, gone): (Vec<Ptr>, Vec<Ptr>) = self.take_dead(list)?.into_iter().partition(|p| p.birth <= s.since);
        for ptr in gone {
            self.store.free(&ptr)?;
        }
        self.add_dead(s.dead, &kept)?;
        self.table.remove(&mut self.store, &Key::new(id, SNAPSHOT, 0))?;
        self.commit()
    }

    /// What is known about a file system, and whether it is in use
    pub(crate) fn info(&mut self, id: u64) -> Result<(Info, bool)> {
        if let Some(fs) = self.in_use.get(&id) {
            return Ok((fs.info.clone(), true));
        }
        let value = self.table.get(&mut self.store, &Key::new(id, FILES, 0))?;
        Ok((Info::read(&value.ok_or(Error::NotFound)?)?, false))
    }

    /// Makes a file system that starts with the files of a snapshot. They share their blocks.
    pub fn clone_snapshot(&mut self, snapshot: u64, name: &str) -> Result<u64> {
        check_name(name)?;
        let id = self.clone_to(snapshot, name.to_string(), false)?;
        self.remove_orphans(id)?;
        Ok(id)
    }

    pub(crate) fn clone_to(&mut self, snapshot: u64, name: String, copy: bool) -> Result<u64> {
        let mut s = self.snapshot_info(snapshot)?;
        if self.list()?.iter().any(|(_, info)| info.name == name) {
            return Err(Error::Exists);
        }
        let (id, dead) = (self.id(), self.id());
        let info = Info {
            name,
            root: s.root,
            next_node: s.next_node,
            latest: 0,
            origin: snapshot,
            since: s.commit,
            dead,
            units: s.units,
            quota: 0,
            copy,
            key: s.root.map_or(0, |root| root.key),
        };
        self.put_info(id, &info)?;
        s.clones += 1;
        self.put_snapshot(&s)?;
        self.commit()?;
        self.in_use.insert(id, FileSystem::new(info, copy));
        Ok(id)
    }

    /// Frees what a file system has besides its snapshots.
    fn free_changes(&mut self, id: u64, info: &Info) -> Result<()> {
        let mut own = Vec::new();
        if let Some(root) = info.root {
            blocks(&mut self.store, &root, info.since, &mut |_, ptr| {
                own.push(*ptr);
                Ok(())
            })?;
        }
        for ptr in own {
            self.store.free(&ptr)?;
        }
        for ptr in self.loose(id)? {
            self.store.free(&ptr)?;
        }
        self.remove_loose(id)?;
        // The older ones still belong to the snapshot.
        self.take_dead(info.dead).map(|_| ())
    }

    /// Removes a file system without snapshots.
    pub fn destroy(&mut self, id: u64) -> Result<()> {
        if !self.snapshots(id)?.is_empty() {
            return Err(Error::Busy);
        }
        self.remove_file_system(id)
    }

    pub(crate) fn remove_file_system(&mut self, id: u64) -> Result<()> {
        self.leave(id)?;
        let (info, _) = self.info(id)?;
        self.free_changes(id, &info)?;
        if info.origin != 0 {
            let mut origin = self.snapshot_info(info.origin)?;
            origin.clones -= 1;
            self.put_snapshot(&origin)?;
        }
        self.remove_pending(id)?;
        self.table.remove(&mut self.store, &Key::new(id, FILES, 0))?;
        self.remove_unused_key(info.key)?;
        self.commit()
    }

    /// Makes a file system what it was at its last snapshot. For an older one, remove those after it first.
    pub fn go_back(&mut self, id: u64) -> Result<()> {
        if self.in_use.get(&id).is_some_and(|fs| !fs.open.is_empty()) {
            return Err(Error::Busy);
        }
        self.commit()?;
        let (mut info, open) = self.info(id)?;
        if info.latest == 0 {
            return Err(Error::NotFound);
        }
        let s = self.snapshot_info(info.latest)?;
        self.free_changes(id, &info)?;
        self.remove_pending(id)?;
        // Numbers of files aren't used again, in case something remembers one.
        (info.root, info.units) = (s.root, s.units);
        self.put_info(id, &info)?;
        if open {
            let copy = info.copy;
            self.in_use.insert(id, FileSystem::new(info, copy));
        }
        self.commit()?;
        if open {
            self.remove_orphans(id)
        } else {
            Ok(())
        }
    }

    /// Visits every block that is newer than a commit, once. Damaged ones are visited too, but not what is below them.
    /// Says whether everything could be read.
    fn every_block(&mut self, newer: u64, f: &mut dyn FnMut(&mut Store, &Ptr) -> Result<()>) -> Result<bool> {
        self.commit()?;
        let table = self.table.save(&mut self.store)?;
        let mut roots: Vec<(Option<Ptr>, u64)> = alloc::vec![(table, 0)];
        roots.extend(self.list()?.into_iter().map(|(_, info)| (info.root, info.since)));
        for (id, value) in self.all_of(SNAPSHOT)? {
            let s = Snapshot::read(id, &value)?;
            roots.push((s.root, s.since));
        }
        // Blocks that a snapshot has are in all later states until they die, so newer roots only add newer blocks.
        let mut seen = BTreeSet::new();
        for (id, _) in self.list()? {
            for ptr in self.loose(id)?.iter().filter(|p| p.birth > newer) {
                seen.insert(ptr.at);
                f(&mut self.store, ptr)?;
            }
        }
        let mut whole = true;
        for (root, since) in roots {
            let Some(root) = root else { continue };
            let result = blocks(&mut self.store, &root, since.max(newer), &mut |store, ptr| {
                if seen.insert(ptr.at) {
                    f(store, ptr)
                } else {
                    Ok(())
                }
            });
            match result {
                Ok(()) => {}
                Err(Error::Damaged) => whole = false,
                Err(e) => return Err(e),
            }
        }
        Ok(whole)
    }

    /// Reads every copy of every block, repairs what is wrong, and counts the units in use again.
    pub fn scrub(&mut self) -> Result<Scrubbed> {
        let mut out = Scrubbed::default();
        let before = self.store.repaired;
        let units = self.store.space.units();
        let mut counted = Space::empty(self.store.space.start(), units, crate::pool::places_at_end());
        let mut twice = false;
        let whole = self.every_block(0, &mut |store, ptr| {
            out.blocks += 1;
            twice |= !counted.count(ptr.at, ptr.units as u64);
            match store.fetch(ptr, true) {
                Err(Error::Damaged) => out.damaged += 1,
                other => drop(other?),
            }
            Ok(())
        })?;
        if !whole {
            out.damaged = out.damaged.max(1);
        }
        out.repaired = self.store.repaired - before;
        out.space_is_right = !twice && self.store.space.same(&mut self.store.raw, &counted)?;
        Ok(out)
    }

    /// Brings disks up to date that missed some commits. `had` is the last commit of each.
    pub(crate) fn catch_up(&mut self, had: &[u64]) -> Result<()> {
        for (disk, &commit) in had.iter().enumerate() {
            if !self.store.raw.behind[disk] {
                continue;
            }
            // Blocks from a commit that wasn't finished can be there too, so all that is newer is written again.
            let mut copies: Vec<Ptr> = Vec::new();
            self.every_block(commit, &mut |_, ptr| {
                copies.push(*ptr);
                Ok(())
            })?;
            let mut whole = true;
            for ptr in copies {
                let sectors = (UNIT / SECTOR) as u64;
                let data = self.store.good_copy(&ptr)?;
                whole &= self.store.raw.disks[disk].write(ptr.at * sectors, &data).is_ok();
            }
            // Everything before the first block of a file: the bits for the units in use, and the starts, also those at the end
            let units = self.store.space.units();
            for unit in (0..self.store.space.first()).chain(units - crate::pool::places_at_end()..units) {
                let sectors = (UNIT / SECTOR) as u64;
                let mut data = alloc::vec![0; UNIT];
                let from = self.store.raw.behind.iter().position(|b| !b).ok_or(Error::Broken)?;
                self.store.raw.read_from(from, unit, &mut data)?;
                whole &= self.store.raw.disks[disk].write(unit * sectors, &data).is_ok();
            }
            whole &= self.store.raw.disks[disk].flush().is_ok();
            self.store.raw.behind[disk] = !whole;
        }
        Ok(())
    }
}

/// Visits the blocks of a tree and of the files in it. One that is damaged is visited, but what is below it can't be found.
fn blocks(store: &mut Store, root: &Ptr, since: u64, f: &mut dyn FnMut(&mut Store, &Ptr) -> Result<()>) -> Result<()> {
    if root.node {
        if root.birth <= since {
            return Ok(());
        }
        f(store, root)?;
        for ptr in store.pointers(root)? {
            if ptr.node {
                blocks(store, &ptr, since, f)?;
            } else if ptr.birth > since {
                f(store, &ptr)?;
            }
        }
        return Ok(());
    }
    walk(store, root, since, &mut |store, ptr, item| match item {
        None => f(store, ptr),
        Some((key, value)) if is_contents(&key) => match contents(value)? {
            Contents::At(all) => all.iter().filter(|ptr| ptr.birth > since).try_for_each(|ptr| f(store, ptr)),
            Contents::Here(_) => Ok(()),
        },
        _ => Ok(()),
    })
}
