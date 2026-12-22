//! A pool: its start blocks, its file systems, and commits

use crate::bytes::{Reader, Writer};
use crate::log::Log;
use crate::space::Space;
use crate::store::{Disk, Ptr, Raw, Store, SEALED_PTR, SECTOR, UNIT};
use crate::sum::sum;
use crate::tree::{Key, Tree};
use crate::{Error, Result};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// What the first sector of a disk for MuruOS starts with
pub const MARK: &[u8; 12] = b"MURUOS DISK\x03";
const START: &[u8; 8] = b"MURUPOOL";
/// How many of the last starts are kept, at the beginning of the disk and again at its end
const STARTS: u64 = 8;
const FIRST_START: u64 = 1;
const GROUPS: u64 = FIRST_START + STARTS;
/// The smallest disk
const LEAST: u64 = 64;

/// Kinds of items in the table of the pool. Files have others, so that a walk through all blocks can tell them apart.
pub(crate) const FILES: u8 = 11;
pub(crate) const SNAPSHOT: u8 = 12;
/// Blocks that the last snapshot still has, but the file system doesn't
const DEAD: u8 = 13;
/// Blocks of a stream that isn't complete yet, which nothing points to
pub(crate) const LOOSE: u8 = 14;
/// Keys, encrypted with a passphrase
pub(crate) const KEY: u8 = 15;
/// What was done to a file system before a power failure, and can only be done again once it is unlocked
pub(crate) const PENDING: u8 = 16;

/// How many changed pieces of files may be in memory
const RECORDS: usize = 64;

/// What the pool knows about a file system
#[derive(Debug, Clone, Default)]
pub(crate) struct Info {
    pub name: String,
    pub root: Option<Ptr>,
    pub next_node: u64,
    /// The newest snapshot, or 0
    pub latest: u64,
    /// The snapshot that it was cloned from, or 0
    pub origin: u64,
    /// The commit of `latest`, or else of `origin`. Older blocks belong to those too.
    pub since: u64,
    /// The number of its list of dead blocks
    pub dead: u64,
    pub units: u64,
    /// How many units it may have. 0 is no limit.
    pub quota: u64,
    /// It gets its changes from another pool, and has no others.
    pub copy: bool,
    /// The number of its key, or 0 if it isn't encrypted
    pub key: u32,
}

impl Info {
    pub fn write(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.text(&self.name);
        out.u8(self.root.is_some() as u8);
        self.root.unwrap_or_default().write(&mut out);
        for n in [self.next_node, self.latest, self.origin, self.since, self.dead, self.units, self.quota] {
            out.u64(n);
        }
        out.u8(self.copy as u8);
        out.u32(self.key);
        out
    }

    pub fn read(data: &[u8]) -> Result<Info> {
        let mut r = Reader(data);
        let name = r.text()?;
        let has_root = r.u8()? != 0;
        let root = Ptr::read(&mut r)?;
        Ok(Info {
            name,
            root: has_root.then_some(root),
            next_node: r.u64()?,
            latest: r.u64()?,
            origin: r.u64()?,
            since: r.u64()?,
            dead: r.u64()?,
            units: r.u64()?,
            quota: r.u64()?,
            copy: r.u8()? != 0,
            // Older versions had no keys.
            key: if r.0.is_empty() { 0 } else { r.u32()? },
        })
    }
}

/// A file system or a snapshot that is in use
pub struct FileSystem {
    pub(crate) info: Info,
    pub(crate) tree: Tree,
    /// Changed pieces of files: the file, and the number of the piece
    pub(crate) records: BTreeMap<(u64, u64), Vec<u8>>,
    /// How many programs have a file open
    pub(crate) open: BTreeMap<u64, u32>,
    pub(crate) read_only: bool,
    pub(crate) changed: bool,
    /// Files without a name stay as if programs had them open.
    pub(crate) keeps_all: bool,
}

impl FileSystem {
    pub(crate) fn new(info: Info, read_only: bool) -> FileSystem {
        let tree = Tree::new(info.root, info.key);
        let (records, open) = (BTreeMap::new(), BTreeMap::new());
        FileSystem { info, tree, records, open, read_only, changed: false, keeps_all: false }
    }
}

pub struct Pool {
    pub(crate) store: Store,
    /// The file systems, snapshots and dead blocks
    pub(crate) table: Tree,
    pub(crate) next_id: u64,
    pub(crate) id: [u8; 16],
    pub(crate) in_use: BTreeMap<u64, FileSystem>,
    pub(crate) log: Log,
    /// The time for files that change, in nanoseconds since 1970
    pub now: u64,
}

struct Start {
    id: [u8; 16],
    commit: u64,
    units: u64,
    free: u64,
    next_id: u64,
    table: Option<Ptr>,
}

impl Start {
    fn write(&self) -> Vec<u8> {
        let mut out = START.to_vec();
        out.extend_from_slice(&self.id);
        for n in [self.commit, self.units, self.free, self.next_id] {
            out.u64(n);
        }
        out.u8(self.table.is_some() as u8);
        self.table.unwrap_or_default().write(&mut out);
        // In one sector, because a disk writes that as a whole or not at all.
        out.resize(SECTOR - 8, 0);
        out.u64(sum(&out));
        out.resize(UNIT, 0);
        out
    }

    fn read(data: &[u8]) -> Option<Start> {
        let (data, end) = data[..SECTOR].split_at(SECTOR - 8);
        if &data[..8] != START || end != sum(data).to_le_bytes() {
            return None;
        }
        let mut r = Reader(&data[8..]);
        let id = r.take(16).ok()?.try_into().ok()?;
        let (commit, units) = (r.u64().ok()?, r.u64().ok()?);
        let (free, next_id) = (r.u64().ok()?, r.u64().ok()?);
        let has_table = r.u8().ok()? != 0;
        let table = Ptr::read(&mut r).ok()?;
        Some(Start { id, commit, units, free, next_id, table: has_table.then_some(table) })
    }
}

fn units(disk: &dyn Disk) -> u64 {
    disk.sectors() / (UNIT / SECTOR) as u64
}

/// Whether a disk belongs to a pool already
pub fn is_in_pool(disk: &mut dyn Disk) -> bool {
    let mut data = alloc::vec![0; UNIT];
    let ends = units(disk).checked_sub(STARTS).into_iter().flat_map(|end| end..end + STARTS);
    (FIRST_START..FIRST_START + STARTS)
        .chain(ends)
        .any(|unit| disk.read(unit * (UNIT / SECTOR) as u64, &mut data).is_ok() && Start::read(&data).is_some())
}

/// How many units at the end of the disk are for starts
pub(crate) fn places_at_end() -> u64 {
    STARTS
}

/// Where the start of a commit is
fn places(units: u64, commit: u64) -> [u64; 2] {
    [FIRST_START + commit % STARTS, units - STARTS + commit % STARTS]
}

/// Makes a new pool of disks, with one empty file system that has no name. `id` has to be random.
pub fn format(mut disks: Vec<Box<dyn Disk>>, id: [u8; 16], now: u64, cache: usize) -> Result<Pool> {
    let units = disks.iter().map(|d| units(&**d)).min().ok_or(Error::Invalid)?;
    if units < LEAST {
        return Err(Error::NoSpace);
    }
    let mut first = alloc::vec![0; UNIT];
    first[..MARK.len()].copy_from_slice(MARK);
    for disk in &mut disks {
        // Starts of an older pool have to go first.
        let none = alloc::vec![0; UNIT];
        for commit in 0..STARTS {
            for at in places(units, commit) {
                disk.write(at * (UNIT / SECTOR) as u64, &none).map_err(|_| Error::Broken)?;
            }
        }
        disk.write(0, &first).map_err(|_| Error::Broken)?;
    }
    let behind = alloc::vec![false; disks.len()];
    let space = Space::empty(GROUPS, units, STARTS);
    let store = Store::new(Raw { disks, behind }, space, 1, cache);
    let mut pool =
        Pool { store, table: Tree::new(None, 0), next_id: 1, id, in_use: BTreeMap::new(), log: Log::new(0), now };
    pool.create("")?;
    pool.commit()?;
    Ok(pool)
}

impl Pool {
    /// Opens the pool that is on some disks. Those that belong to another one are left alone.
    pub fn open(disks: Vec<Box<dyn Disk>>, now: u64, cache: usize) -> Result<Pool> {
        let mut found: Vec<(Box<dyn Disk>, Vec<Start>)> = Vec::new();
        for mut disk in disks {
            let mut starts = Vec::new();
            let size = units(&*disk);
            if size < LEAST {
                continue;
            }
            let mut data = alloc::vec![0; UNIT];
            for commit in 0..STARTS {
                let at = (FIRST_START + commit) * (UNIT / SECTOR) as u64;
                if disk.read(at, &mut data).is_ok() {
                    starts.extend(Start::read(&data));
                }
            }
            // The pool can be smaller than the disk, so the starts at its end are only known from here on, or guessed.
            let end = starts.first().map_or(size, |s| s.units);
            for commit in 0..STARTS {
                let at = (end.min(size) - STARTS + commit) * (UNIT / SECTOR) as u64;
                if disk.read(at, &mut data).is_ok() {
                    starts.extend(Start::read(&data));
                }
            }
            if !starts.is_empty() {
                found.push((disk, starts));
            }
        }
        let newest = found.iter().flat_map(|f| &f.1).max_by_key(|s| s.commit).ok_or(Error::NotFound)?;
        let (id, newest) = (newest.id, newest.commit);
        found.retain(|f| f.1.iter().any(|s| s.id == id));
        // If a disk lost what it said it had written, the commit before is still complete.
        let mut commits: Vec<u64> = found.iter().flat_map(|f| &f.1).filter(|s| s.id == id).map(|s| s.commit).collect();
        commits.sort_unstable();
        commits.dedup();
        commits.retain(|c| c + 2 > newest);
        let (disks, starts): (Vec<_>, Vec<_>) = found.into_iter().unzip();
        let has = |starts: &[Start], commit| starts.iter().any(|s| s.commit == commit && s.id == id);
        let mut raw = Raw { behind: alloc::vec![false; disks.len()], disks };
        for &commit in commits.iter().rev() {
            let start = starts.iter().flatten().find(|s| s.commit == commit && s.id == id).expect("it is from there");
            raw.behind = starts.iter().map(|s| !has(s, commit)).collect();
            let space = Space::new(GROUPS, start.units, commit, start.free);
            let store = Store::new(raw, space, commit + 1, cache);
            let table = Tree::new(start.table, 0);
            let log = Log::new(sum(&start.write()[..SECTOR]));
            let mut pool = Pool { store, table, next_id: start.next_id, id, in_use: BTreeMap::new(), log, now };
            if pool.usable() {
                pool.catch_up(
                    &starts.iter().map(|s| s.iter().map(|s| s.commit).max().unwrap_or(0)).collect::<Vec<_>>(),
                )?;
                pool.replay()?;
                return Ok(pool);
            }
            raw = pool.store.raw;
        }
        Err(Error::Damaged)
    }

    /// Adds an empty disk, which gets a copy of everything.
    pub fn attach(&mut self, disk: Box<dyn Disk>) -> Result<()> {
        if units(&*disk) < self.store.space.units() {
            return Err(Error::NoSpace);
        }
        self.commit()?;
        self.store.raw.disks.push(disk);
        self.store.raw.behind.push(true);
        let mut had = alloc::vec![self.last_commit(); self.store.raw.disks.len()];
        *had.last_mut().expect("it was just added") = 0;
        self.catch_up(&had)
    }

    /// Writes new blocks as they are from now on. In memory, compressing takes longer than it is worth.
    pub fn dont_compress(&mut self) {
        self.store.compress = false;
    }

    /// For each disk, whether it can be used. One that couldn't be written has to be opened again.
    pub fn disks(&self) -> Vec<bool> {
        self.store.raw.behind.iter().map(|b| !b).collect()
    }

    /// Whether the first blocks of everything can be read
    fn usable(&mut self) -> bool {
        self.list().is_ok_and(|all| {
            all.iter().all(|(_, info)| info.root.is_none_or(|root| self.store.fetch(&root, false).is_ok()))
        })
    }

    pub(crate) fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id - 1
    }

    /// Everything of one kind in the table
    pub(crate) fn all_of(&mut self, kind: u8) -> Result<Vec<(u64, Vec<u8>)>> {
        let mut out = Vec::new();
        let mut id = 0;
        while let Some((key, value)) = self.table.after(&mut self.store, &Key::new(id, 0, 0))? {
            if key.kind == kind && key.at == 0 {
                out.push((key.id, value));
            }
            id = key.id + 1;
        }
        Ok(out)
    }

    pub(crate) fn list(&mut self) -> Result<Vec<(u64, Info)>> {
        let all = self.all_of(FILES)?;
        all.into_iter()
            .map(|(id, value)| Ok((id, self.in_use.get(&id).map_or(Info::read(&value)?, |f| f.info.clone()))))
            .collect()
    }

    pub(crate) fn put_info(&mut self, id: u64, info: &Info) -> Result<()> {
        self.table.put(&mut self.store, Key::new(id, FILES, 0), info.write())
    }

    /// The names of the file systems, their numbers, and how many bytes they have
    pub fn file_systems(&mut self) -> Result<Vec<(String, u64, u64)>> {
        let all = self.list()?.into_iter().filter(|(_, info)| !info.name.starts_with('\0'));
        Ok(all.map(|(id, info)| (info.name, id, info.units * UNIT as u64)).collect())
    }

    /// The number of a file system, which is ready to be used then. If it is locked, its files give the same error as this.
    pub fn find(&mut self, name: &str) -> Result<u64> {
        let (id, info) = self.list()?.into_iter().find(|(_, info)| info.name == name).ok_or(Error::NotFound)?;
        let locked = self.is_locked(info.key);
        let copy = info.copy;
        self.in_use.entry(id).or_insert_with(|| FileSystem::new(info, copy));
        if locked {
            return Err(Error::Locked);
        }
        self.remove_orphans(id)?;
        Ok(id)
    }

    pub fn create(&mut self, name: &str) -> Result<u64> {
        if !name.is_empty() {
            check_name(name)?;
        }
        self.create_with(name, 0)
    }

    pub(crate) fn create_with(&mut self, name: &str, key: u32) -> Result<u64> {
        if self.list()?.iter().any(|(_, info)| info.name == name) {
            return Err(Error::Exists);
        }
        let (id, dead) = (self.id(), self.id());
        let info =
            Info { name: name.to_string(), next_node: crate::files::ROOT_FOLDER + 1, dead, key, ..Info::default() };
        self.put_info(id, &info)?;
        self.in_use.insert(id, FileSystem::new(info, false));
        self.make_root_folder(id)?;
        self.commit()?;
        Ok(id)
    }

    /// How many bytes a file system may have, or 0, and whether it is a copy from another pool
    pub fn limits(&mut self, id: u64) -> Result<(u64, bool)> {
        let (info, _) = self.info(id)?;
        Ok((info.quota * UNIT as u64, info.copy))
    }

    pub fn set_quota(&mut self, id: u64, bytes: u64) -> Result<()> {
        let fs = self.in_use.get_mut(&id).ok_or(Error::NotFound)?;
        fs.info.quota = bytes.div_ceil(UNIT as u64);
        fs.changed = true;
        self.commit()
    }

    /// How many bytes the pool has for files, and how many of those are free
    pub fn size(&self) -> (u64, u64) {
        (self.store.space.units() * UNIT as u64, self.store.space.free * UNIT as u64)
    }

    /// The number of the last commit
    pub fn last_commit(&self) -> u64 {
        self.store.commit - 1
    }

    /// How many bad copies of blocks were replaced since the pool was opened
    pub fn repaired(&self) -> u64 {
        self.store.repaired
    }

    /// Takes the disks back. Changes since the last commit are lost.
    pub fn into_disks(self) -> Vec<Box<dyn Disk>> {
        self.store.raw.disks
    }

    /// For something that changes a file system
    pub(crate) fn writable(&mut self, id: u64) -> Result<(&mut FileSystem, &mut Store)> {
        let fs = self.in_use.get_mut(&id).ok_or(Error::NotFound)?;
        if fs.read_only {
            return Err(Error::ReadOnly);
        }
        fs.changed = true;
        Ok((fs, &mut self.store))
    }

    /// Makes sure that a change fits, before it is made. A commit can't fail for lack of space then. Removing something may
    /// use the last part.
    pub(crate) fn reserve(&mut self, id: u64, units: u64, removes: bool) -> Result<()> {
        if self.log.replaying {
            // It fitted the first time.
            return Ok(());
        }
        if self.in_use.values().map(|fs| fs.records.len()).sum::<usize>() >= RECORDS {
            self.commit()?;
        }
        let fs = self.in_use.get(&id).ok_or(Error::NotFound)?;
        let own = |fs: &FileSystem| fs.records.len() as u64 * 17 + fs.tree.changed as u64 * 2;
        if !removes && fs.info.quota != 0 && fs.info.units + own(fs) + units > fs.info.quota {
            // What waits to be written can turn out smaller.
            self.commit()?;
            if self.in_use[&id].info.units + units > self.in_use[&id].info.quota {
                return Err(Error::OverQuota);
            }
        }
        let last_part = if removes { 8 } else { 16 + self.store.space.units() / 32 };
        for _ in 0..3 {
            let waiting: u64 = self.in_use.values().map(own).sum::<u64>() + self.table.changed as u64 * 2 + 16;
            let space = &self.store.space;
            if space.free.saturating_sub(space.held_units) >= units + waiting + last_part {
                return Ok(());
            }
            if waiting == 16 && space.held_units == 0 {
                break;
            }
            // Blocks that were freed can be used after two commits.
            self.commit_always()?;
        }
        // A scrub has less right to the space.
        if self.store.space.let_go() {
            return self.reserve(id, units, removes);
        }
        Err(Error::NoSpace)
    }

    /// Writes all changes. After that they survive a power failure, and before it none of them do.
    pub fn commit(&mut self) -> Result<()> {
        if self.table.changed == 0 && !self.in_use.values().any(|fs| fs.changed) {
            return Ok(());
        }
        self.commit_always()
    }

    pub(crate) fn commit_always(&mut self) -> Result<()> {
        let ids: Vec<u64> = self.in_use.iter().filter(|(_, fs)| fs.changed).map(|(id, _)| *id).collect();
        for id in ids {
            self.save_records(id)?;
            let fs = self.in_use.get_mut(&id).expect("it is from there");
            let before = self.store.written;
            fs.info.root = fs.tree.save(&mut self.store)?;
            fs.info.units += self.store.written - before;
            self.bury(id)?;
            let fs = self.in_use.get_mut(&id).expect("it is from there");
            fs.changed = false;
            let info = fs.info.clone();
            self.put_info(id, &info)?;
        }
        let table = self.table.save(&mut self.store)?;
        while let Some(ptr) = self.table.dead.pop() {
            self.store.free(&ptr)?;
        }
        let store = &mut self.store;
        store.space.save(&mut store.raw, store.commit)?;
        store.raw.flush()?;
        let (units, free) = (store.space.units(), store.space.free);
        let start = Start { id: self.id, commit: store.commit, units, free, next_id: self.next_id, table };
        let start = start.write();
        for at in places(units, store.commit) {
            store.raw.write(at, &start)?;
        }
        store.raw.flush()?;
        store.space.saved(&mut store.raw, store.commit);
        store.commit += 1;
        self.log = Log::new(sum(&start[..SECTOR]));
        Ok(())
    }

    /// Frees the blocks that a file system doesn't need any more, or puts them on its list if a snapshot has them.
    fn bury(&mut self, id: u64) -> Result<()> {
        let fs = self.in_use.get_mut(&id).ok_or(Error::NotFound)?;
        let all = core::mem::take(&mut fs.tree.dead);
        fs.info.units = fs.info.units.saturating_sub(all.iter().map(|p| p.units as u64).sum());
        let (since, list) = (fs.info.since, fs.info.dead);
        let (kept, gone): (Vec<Ptr>, Vec<Ptr>) = all.into_iter().partition(|p| p.birth <= since);
        for ptr in gone {
            self.store.free(&ptr)?;
        }
        self.add_dead(list, &kept)
    }

    pub(crate) fn add_dead(&mut self, list: u64, all: &[Ptr]) -> Result<()> {
        let last = self.table.before(&mut self.store, &Key::new(list, DEAD, u64::MAX))?;
        let first = last.filter(|(k, _)| k.id == list && k.kind == DEAD).map_or(0, |(k, _)| k.at + 1);
        for (at, part) in (first..).zip(all.chunks(1024 / SEALED_PTR)) {
            let mut value = Vec::new();
            part.iter().for_each(|p| p.write(&mut value));
            self.table.put(&mut self.store, Key::new(list, DEAD, at), value)?;
        }
        Ok(())
    }

    /// Empties a list of dead blocks, and gives what was in it.
    pub(crate) fn take_dead(&mut self, list: u64) -> Result<Vec<Ptr>> {
        let mut out = Vec::new();
        while let Some((key, value)) = self.table.after(&mut self.store, &Key::new(list, DEAD, 0))? {
            if (key.id, key.kind) != (list, DEAD) {
                break;
            }
            let mut r = Reader(&value);
            while !r.0.is_empty() {
                out.push(Ptr::read(&mut r)?);
            }
            self.table.remove(&mut self.store, &key)?;
        }
        Ok(out)
    }
}

/// Whether a file system or a snapshot can have a name
pub(crate) fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 200 || name.contains(['/', '\0']) {
        return Err(Error::Invalid);
    }
    Ok(())
}
