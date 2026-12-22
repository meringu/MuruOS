//! The files that programs see
//!
//! They are in a pool of `muru_fs`: on the disks that are for MuruOS, or in memory without one. The file system without a
//! name is `/`, and one that is called `home` is at `/home`. Each has its snapshots in a folder `.snapshots`, which isn't
//! listed.

use crate::users::{FIRST, ROOT, WORK};
use alloc::borrow::ToOwned;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;
pub use muru_fs::{Attributes, Disk, DiskError, Entry, Error, Kind, Node, Receiver, MARK, SECTOR};
use muru_fs::{Memory, Pool, Scrub, Sender, ROOT_FOLDER};

/// The number that the folder with the snapshots has in each file system
const SNAPSHOTS: u64 = 1;
const SNAPSHOTS_NAME: &str = ".snapshots";
/// In a list of names, file systems come after everything else.
const MOUNTS: u64 = 1 << 63;
/// The folder `/dev` counts as a file system with this number.
const DEVICES: u64 = u64::MAX;
const DEVICES_NAME: &str = "dev";
/// How many symbolic links a path can go through
const LINKS: usize = 40;
/// In the mode of a folder: only its owner, that of a file, and root can remove the file.
const OWN_ONLY: u16 = 0o1000;
/// What the image put on the disk, and what was in those files
const INSTALLED: &str = "/etc/installed";
/// Random numbers for the next start
pub const SEED: &str = "/etc/seed";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsError {
    Pool(Error),
    /// Too many symbolic links
    Loop,
    /// A file can't have names in two file systems.
    OtherFileSystem,
    /// It is where a file system is.
    InUse,
    /// There are newer snapshots than the one to go back to.
    NotTheLast,
    /// The user may not read, change or go through it.
    Denied,
    /// Only its owner may do this, or root.
    NotOwner,
}

impl From<Error> for FsError {
    fn from(e: Error) -> FsError {
        FsError::Pool(e)
    }
}

pub const NOT_FOUND: FsError = FsError::Pool(Error::NotFound);

/// What isn't a file, but has a path
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Device {
    /// It is always empty, and forgets what is written.
    Null,
    Zero,
    Random,
    Terminal,
}

const ALL_DEVICES: [(&str, Device); 5] = [
    ("null", Device::Null),
    ("random", Device::Random),
    ("tty", Device::Terminal),
    ("urandom", Device::Random),
    ("zero", Device::Zero),
];
/// The number of the first one. Those before 16 have other uses.
const FIRST_DEVICE: u64 = 17;

pub fn device(node: Node) -> Option<Device> {
    let i = node.id.checked_sub(FIRST_DEVICE).filter(|_| node.fs == DEVICES)?;
    ALL_DEVICES.get(i as usize).map(|d| d.1)
}

type Result<T> = core::result::Result<T, FsError>;

/// A program that isn't running has none.
#[derive(Default)]
pub struct Files(Option<Box<Inner>>);

struct Inner {
    pool: Pool,
    root: u64,
    /// Who asks. 0 is root, who may do everything.
    user: u32,
    /// The other file systems, which are folders in `/`
    mounts: Vec<(String, u64)>,
    /// Snapshots that were opened, and the file systems that they are from
    snapshots: BTreeMap<u64, u64>,
    /// Files that programs have closed, but the pool hasn't yet
    closed: Rc<RefCell<Vec<Node>>>,
    /// Whether they are on a disk
    kept: bool,
    synced: u64,
    committed: u64,
}

/// While a program has this, the file stays, even when its last name is removed.
pub struct Held {
    node: Node,
    closed: Rc<RefCell<Vec<Node>>>,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.closed.borrow_mut().push(self.node);
    }
}

/// What the machine has for files
pub struct Machine {
    pub disks: Vec<Box<dyn Disk>>,
    /// How many bytes of memory there are for everything
    pub memory: usize,
    pub now: u64,
    pub id: [u8; 16],
}

/// Whether a disk is for MuruOS. Nothing is written to others.
fn is_ours(disk: &mut dyn Disk) -> bool {
    let mut first = [0; SECTOR];
    disk.read(0, &mut first).is_ok() && first.starts_with(MARK)
}

impl Files {
    /// Finds the files on the disks, and puts what is in the image there, an archive in the format of `tar`.
    pub fn start(machine: Machine, image: &[u8], say: &mut dyn FnMut(&str)) -> Files {
        let Machine { disks, memory, now, id } = machine;
        let cache = (memory / 16).clamp(1 << 20, 64 << 20);
        let (mut old, mut new) = (Vec::new(), Vec::new());
        for mut disk in disks {
            if is_ours(&mut *disk) {
                let list = if muru_fs::is_in_pool(&mut *disk) { &mut old } else { &mut new };
                list.push(disk);
            }
        }
        let mut pool = None;
        if !old.is_empty() {
            match Pool::open(old, now, cache) {
                Ok(mut open) => {
                    for disk in new {
                        match open.attach(disk) {
                            Ok(()) => say("There is a new disk. It has a copy of all files now.\n"),
                            Err(e) => say(&format!("The new disk can't be used: {}.\n", describe(e))),
                        }
                    }
                    pool = Some(open);
                }
                Err(e) => say(&format!(
                    "The files on the disk can't be read: {}. Nothing is written to it, and new files are gone after a restart.\n",
                    describe(e)
                )),
            }
        } else if !new.is_empty() {
            match muru_fs::format(new, id, now, cache) {
                Ok(new) => pool = Some(new),
                Err(e) => say(&format!("The disk can't be used: {}.\n", describe(e))),
            }
        }
        let kept = pool.is_some();
        let pool = pool.unwrap_or_else(|| {
            let disk = Memory::new((memory / 2).max(16 << 20));
            let mut pool = muru_fs::format(alloc::vec![Box::new(disk)], id, now, cache).expect("memory doesn't fail");
            pool.dont_compress();
            pool
        });
        let mut inner = Inner {
            pool,
            root: 0,
            user: ROOT,
            mounts: Vec::new(),
            snapshots: BTreeMap::new(),
            closed: Rc::default(),
            kept,
            synced: 0,
            committed: 0,
        };
        if let Err(e) = inner.prepare(image, id, say) {
            say(&format!("The files of the system can't be written: {}.\n", describe_all(e)));
        }
        Files(Some(Box::new(inner)))
    }

    fn inner(&mut self) -> &mut Inner {
        self.0.as_mut().expect("the running program has the files")
    }

    pub fn root(&self) -> Node {
        self.0.as_ref().map_or(Node { fs: 0, id: ROOT_FOLDER }, |i| Node { fs: i.root, id: ROOT_FOLDER })
    }

    /// Who asks for everything from now on
    pub fn set_user(&mut self, user: u32) {
        self.inner().user = user;
    }

    pub fn as_root<T>(&mut self, f: impl FnOnce(&mut Files) -> T) -> T {
        let user = core::mem::replace(&mut self.inner().user, ROOT);
        let result = f(self);
        self.inner().user = user;
        result
    }

    /// Whether the user may do something with a file: 4 read, 2 write, 1 go through a folder, or a sum of these
    pub fn may(&mut self, node: Node, what: u16) -> Result<()> {
        self.inner().may(node, what)
    }

    pub fn set_time(&mut self, now: u64) {
        self.inner().pool.now = now;
    }

    /// Between two turns of programs: writes to the disk what has changed, at once if nothing runs.
    pub fn settle(&mut self, now: u64, at_once: bool) -> Result<()> {
        const SECOND: u64 = 1_000_000_000;
        let inner = self.inner();
        inner.close()?;
        if !inner.kept {
            return Ok(());
        }
        if at_once || now >= inner.synced + 2 * SECOND {
            inner.synced = now;
            inner.pool.sync()?;
        }
        if now >= inner.committed + 30 * SECOND {
            inner.committed = now;
            inner.pool.commit()?;
        }
        Ok(())
    }

    /// Makes sure that everything is on the disk.
    pub fn sync(&mut self) -> Result<()> {
        Ok(self.inner().pool.sync()?)
    }

    /// The same, so that the next start has nothing to do again
    pub fn commit(&mut self) -> Result<()> {
        self.inner().close()?;
        Ok(self.inner().pool.commit()?)
    }

    pub fn attributes(&mut self, node: Node) -> Result<Attributes> {
        self.inner().attributes(node)
    }

    pub fn is_folder(&mut self, node: Node) -> bool {
        self.attributes(node).is_ok_and(|a| a.kind == Kind::Folder)
    }

    pub fn size(&mut self, node: Node) -> Result<u64> {
        Ok(self.attributes(node)?.size)
    }

    fn change(&mut self, node: Node, f: impl FnOnce(&mut Attributes)) -> Result<()> {
        if node.fs == DEVICES {
            return Ok(());
        }
        let mut a = self.attributes(node)?;
        f(&mut a);
        Ok(self.inner().pool.set_attributes(node, &a)?)
    }

    pub fn set_modified(&mut self, node: Node, time: u64) -> Result<()> {
        if self.inner().owns(node).is_err() {
            self.may(node, 2)?;
        }
        self.change(node, |a| a.modified = time)
    }

    /// Who may do what with a file, as in Unix
    pub fn set_mode(&mut self, node: Node, mode: u16) -> Result<()> {
        self.inner().owns(node)?;
        self.change(node, |a| a.mode = mode & 0o7777)
    }

    /// Gives a file to another user, which only root can do.
    pub fn set_owner(&mut self, node: Node, user: u32) -> Result<()> {
        if self.inner().user != ROOT {
            return Err(FsError::NotOwner);
        }
        self.change(node, |a| (a.user, a.group) = (user, user))
    }

    /// Follows a path from a folder, or from `/`. `last` says whether to follow a symbolic link at its end.
    pub fn resolve(&mut self, base: Node, path: &str, last: bool) -> Result<Node> {
        let root = self.root();
        self.inner().resolve(root, base, path, last)
    }

    /// The folder of a path, which must exist, and the name in it
    pub fn resolve_parent<'a>(&mut self, base: Node, path: &'a str) -> Result<(Node, &'a str)> {
        let path = path.trim_end_matches('/');
        let (folder, name) = path.rsplit_once('/').map_or(("", path), |(f, n)| (&path[..f.len() + 1], n));
        if name.is_empty() || name == "." || name == ".." {
            return Err(Error::Invalid.into());
        }
        let folder = self.resolve(base, folder, true)?;
        if !self.is_folder(folder) {
            return Err(Error::NotFolder.into());
        }
        self.may(folder, 1)?;
        Ok((folder, name))
    }

    /// Where a file for a path has to be made: at the end of the symbolic links, if the path is one that leads nowhere.
    pub fn resolve_new(&mut self, base: Node, path: &str) -> Result<(Node, String)> {
        let (mut folder, name) = self.resolve_parent(base, path)?;
        let mut name = name.to_string();
        for _ in 0..LINKS {
            let Ok((node, Kind::Link)) = self.inner().lookup(folder, &name) else { return Ok((folder, name)) };
            let to = self.read_link(node)?;
            let (next, last) = self.resolve_parent(folder, &to)?;
            (folder, name) = (next, last.to_string());
        }
        Err(FsError::Loop)
    }

    pub fn parent(&mut self, folder: Node) -> Result<Node> {
        self.inner().lookup(folder, "..").map(|(node, _)| node)
    }

    /// Up to `most` names in a folder, from a place on
    pub fn list(&mut self, folder: Node, from: u64, most: usize) -> Result<Vec<(Entry, Node)>> {
        self.may(folder, 4)?;
        self.inner().list(folder, from, most)
    }

    pub fn make(&mut self, folder: Node, name: &str, kind: Kind) -> Result<Node> {
        let inner = self.inner();
        inner.free_name(folder, name)?;
        inner.may(folder, 3)?;
        let node = inner.pool.make(folder, name, kind, if kind == Kind::Folder { 0o755 } else { 0o644 })?;
        inner.give(node, inner.user)?;
        Ok(node)
    }

    pub fn make_link(&mut self, folder: Node, name: &str, to: &str) -> Result<()> {
        let inner = self.inner();
        inner.free_name(folder, name)?;
        inner.may(folder, 3)?;
        let node = inner.pool.make_link(folder, name, to)?;
        inner.give(node, inner.user)
    }

    pub fn read_link(&mut self, node: Node) -> Result<String> {
        Ok(self.inner().pool.read_link(node)?)
    }

    pub fn add_name(&mut self, node: Node, folder: Node, name: &str) -> Result<()> {
        let inner = self.inner();
        inner.free_name(folder, name)?;
        if node.fs != folder.fs {
            return Err(FsError::OtherFileSystem);
        }
        inner.may(folder, 3)?;
        // Otherwise others could keep a file that its owner removes.
        inner.owns(node)?;
        Ok(inner.pool.add_name(node, folder, name)?)
    }

    pub fn remove(&mut self, folder: Node, name: &str, is_folder: bool) -> Result<()> {
        let inner = self.inner();
        inner.not_a_mount(folder, name)?;
        inner.may_remove(folder, name)?;
        Ok(inner.pool.remove(folder, name, is_folder)?)
    }

    pub fn rename(&mut self, from: Node, name: &str, to: Node, new: &str) -> Result<()> {
        let inner = self.inner();
        inner.not_a_mount(from, name)?;
        inner.not_a_mount(to, new)?;
        if from.fs != to.fs {
            // It has to be there for this to be the reason.
            inner.pool.lookup(from, name)?;
            return Err(FsError::OtherFileSystem);
        }
        inner.may_remove(from, name)?;
        inner.may_remove(to, new)?;
        Ok(inner.pool.rename(from, name, to, new)?)
    }

    pub fn read(&mut self, node: Node, at: u64, out: &mut [u8]) -> Result<usize> {
        Ok(self.inner().pool.read(node, at, out)?)
    }

    pub fn write(&mut self, node: Node, at: u64, data: &[u8]) -> Result<()> {
        Ok(self.inner().pool.write(node, at, data)?)
    }

    pub fn set_size(&mut self, node: Node, size: u64) -> Result<()> {
        if node.fs == DEVICES {
            return Ok(());
        }
        Ok(self.inner().pool.set_size(node, size)?)
    }

    pub fn hold(&mut self, node: Node) -> Result<Held> {
        let inner = self.inner();
        inner.close()?;
        inner.pool.hold(node)?;
        Ok(Held { node, closed: inner.closed.clone() })
    }

    /// Everything in a file
    pub fn read_all(&mut self, path: &str) -> Result<Vec<u8>> {
        let root = self.root();
        self.inner().read_all(root, path)
    }

    pub fn write_all(&mut self, path: &str, data: &[u8]) -> Result<()> {
        let root = self.root();
        self.inner().write_all(root, path, data)
    }

    /// Writes a file that only root can read.
    pub fn write_secret(&mut self, path: &str, data: &[u8]) -> Result<()> {
        if self.read_all(path) == Err(NOT_FOUND) {
            self.write_all(path, b"")?;
        }
        let node = self.resolve(self.root(), path, true)?;
        self.set_mode(node, 0o600)?;
        self.write_all(path, data)
    }
}

impl Inner {
    fn may(&mut self, node: Node, what: u16) -> Result<()> {
        if self.user == ROOT {
            return Ok(());
        }
        let a = self.attributes(node)?;
        let mode = match self.user {
            user if user == a.user => a.mode >> 6,
            user if user == a.group => a.mode >> 3,
            _ => a.mode,
        };
        if mode & what == what {
            Ok(())
        } else {
            Err(FsError::Denied)
        }
    }

    fn owns(&mut self, node: Node) -> Result<()> {
        if self.user == ROOT || self.attributes(node)?.user == self.user {
            Ok(())
        } else {
            Err(FsError::NotOwner)
        }
    }

    /// Whether the user may remove a name from a folder. In one such as `/tmp` only the owner of a file can.
    fn may_remove(&mut self, folder: Node, name: &str) -> Result<()> {
        self.may(folder, 3)?;
        if self.user != ROOT && self.attributes(folder)?.mode & OWN_ONLY != 0 && self.owns(folder).is_err() {
            match self.pool.lookup(folder, name) {
                Ok((node, _)) => self.owns(node)?,
                Err(Error::NotFound) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn give(&mut self, node: Node, user: u32) -> Result<()> {
        if user != ROOT {
            let a = self.pool.attributes(node)?;
            self.pool.set_attributes(node, &Attributes { user, group: user, ..a })?;
        }
        Ok(())
    }

    /// Gives a folder to a user, with everything in it.
    fn give_all(&mut self, folder: Node, user: u32) -> Result<()> {
        self.give(folder, user)?;
        let mut from = 0;
        while let Some(e) = self.pool.list_folder(folder, from, 1)?.pop() {
            from = e.next;
            let node = Node { id: e.id, ..folder };
            if e.kind == Kind::Folder {
                self.give_all(node, user)?
            } else {
                self.give(node, user)?
            }
        }
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        let all = core::mem::take(&mut *self.closed.borrow_mut());
        for node in all {
            self.pool.close(node)?;
        }
        Ok(())
    }

    /// Looks again which file systems there are.
    fn find_mounts(&mut self) -> Result<()> {
        self.root = self.pool.find("")?;
        self.mounts.clear();
        self.mounts.push((DEVICES_NAME.to_string(), DEVICES));
        for (name, _, _) in self.pool.file_systems()? {
            if !name.is_empty() && name != DEVICES_NAME {
                // One that is locked is there too, but nothing in it can be read.
                let id = match self.pool.find(&name) {
                    Err(Error::Locked) => self.pool.number(&name)?,
                    found => found?,
                };
                self.mounts.push((name, id));
            }
        }
        Ok(())
    }

    fn mount(&self, folder: Node, name: &str) -> Option<u64> {
        let all = if folder == (Node { fs: self.root, id: ROOT_FOLDER }) { &self.mounts[..] } else { &[] };
        all.iter().find(|m| m.0 == name).map(|m| m.1)
    }

    fn not_a_mount(&self, folder: Node, name: &str) -> Result<()> {
        if self.mount(folder, name).is_some() || folder.id == ROOT_FOLDER && name == SNAPSHOTS_NAME {
            return Err(FsError::InUse);
        }
        if folder.id == SNAPSHOTS || folder.fs == DEVICES {
            return Err(Error::ReadOnly.into());
        }
        Ok(())
    }

    fn free_name(&self, folder: Node, name: &str) -> Result<()> {
        self.not_a_mount(folder, name).map_err(|e| if e == FsError::InUse { Error::Exists.into() } else { e })
    }

    fn attributes(&mut self, node: Node) -> Result<Attributes> {
        if node.fs == DEVICES {
            let a = self.pool.attributes(Node { fs: self.root, id: ROOT_FOLDER })?;
            return Ok(match device(node) {
                Some(_) => Attributes { kind: Kind::File, mode: 0o666, size: 0, links: 1, ..a },
                None => Attributes { mode: 0o555, ..a },
            });
        }
        if node.id == SNAPSHOTS {
            let a = self.pool.attributes(Node { id: ROOT_FOLDER, ..node })?;
            return Ok(Attributes { mode: 0o555, ..a });
        }
        match self.pool.attributes(node) {
            Err(Error::Locked) if node.id == ROOT_FOLDER => {
                Ok(Attributes { mode: 0, ..self.pool.attributes(Node { fs: self.root, id: ROOT_FOLDER })? })
            }
            found => Ok(found?),
        }
    }

    fn lookup(&mut self, folder: Node, name: &str) -> Result<(Node, Kind)> {
        let found = |fs, id| Ok((Node { fs, id }, Kind::Folder));
        match (folder.id, name) {
            (SNAPSHOTS, "..") => return found(folder.fs, ROOT_FOLDER),
            (SNAPSHOTS, ".") => return found(folder.fs, SNAPSHOTS),
            (SNAPSHOTS, _) => {
                let all = self.pool.snapshots(folder.fs)?;
                let id = all.iter().find(|s| s.name == name).ok_or(NOT_FOUND)?.id;
                self.pool.open_snapshot(id)?;
                self.snapshots.insert(id, folder.fs);
                return found(id, ROOT_FOLDER);
            }
            (ROOT_FOLDER, "..") => {
                return match self.snapshots.get(&folder.fs) {
                    Some(&of) => found(of, SNAPSHOTS),
                    None => found(self.root, ROOT_FOLDER),
                }
            }
            _ if folder.fs == DEVICES => {
                let i = ALL_DEVICES.iter().position(|d| d.0 == name).ok_or(NOT_FOUND)?;
                return Ok((Node { fs: DEVICES, id: FIRST_DEVICE + i as u64 }, Kind::File));
            }
            (ROOT_FOLDER, SNAPSHOTS_NAME) if !self.snapshots.contains_key(&folder.fs) => {
                return found(folder.fs, SNAPSHOTS)
            }
            _ => {}
        }
        if let Some(fs) = self.mount(folder, name) {
            return found(fs, ROOT_FOLDER);
        }
        Ok(self.pool.lookup(folder, name)?)
    }

    fn resolve(&mut self, root: Node, base: Node, path: &str, last: bool) -> Result<Node> {
        let start = |path: &str, at: Node| if path.starts_with('/') { root } else { at };
        let mut at = start(path, base);
        // The rest of the path, with the next name at the end
        let mut rest: Vec<String> = path.split('/').rev().map(|p| p.to_owned()).collect();
        let mut links = 0;
        while let Some(name) = rest.pop() {
            if name.is_empty() || name == "." {
                // `file/` and `file/.` aren't paths.
                let must = name == "." || rest.is_empty() && path.ends_with('/');
                if must && self.attributes(at)?.kind != Kind::Folder {
                    return Err(Error::NotFolder.into());
                }
                continue;
            }
            self.may(at, 1)?;
            let (node, kind) = self.lookup(at, &name)?;
            if kind == Kind::Link && (last || !rest.is_empty()) {
                links += 1;
                if links > LINKS {
                    return Err(FsError::Loop);
                }
                let to = self.pool.read_link(node)?;
                at = start(&to, at);
                rest.extend(to.split('/').rev().map(|p| p.to_owned()));
            } else {
                at = node;
            }
        }
        Ok(at)
    }

    fn list(&mut self, folder: Node, from: u64, most: usize) -> Result<Vec<(Entry, Node)>> {
        let entry = |name: &str, node: Node, next| {
            (Entry { name: name.to_string(), id: node.id, kind: Kind::Folder, next }, node)
        };
        if folder.id == SNAPSHOTS {
            let all = self.pool.snapshots(folder.fs)?;
            // The numbers before 16 are for `.` and `..`, as in other folders.
            let all = all.iter().enumerate().skip(from.saturating_sub(16) as usize).take(most);
            return Ok(all.map(|(i, s)| entry(&s.name, Node { fs: s.id, id: ROOT_FOLDER }, i as u64 + 17)).collect());
        }
        if folder.fs == DEVICES {
            let all = ALL_DEVICES.iter().zip(FIRST_DEVICE..).skip(from.saturating_sub(16) as usize).take(most);
            let entry = |(d, id): (&(&str, _), _)| Entry { name: d.0.to_string(), id, kind: Kind::File, next: id };
            return Ok(all.map(|d| (entry(d), Node { fs: DEVICES, id: d.1 })).collect());
        }
        let mut out = Vec::new();
        if from < MOUNTS {
            let mut at = from;
            while out.len() < most {
                let all = self.pool.list_folder(folder, at, most)?;
                let Some(last) = all.last() else { break };
                at = last.next;
                for e in all {
                    // A file system hides what has the same name.
                    if self.mount(folder, &e.name).is_none() {
                        let node = Node { id: e.id, ..folder };
                        out.push((e, node));
                    }
                }
            }
        }
        if folder == (Node { fs: self.root, id: ROOT_FOLDER }) {
            for (i, (name, fs)) in self.mounts.iter().enumerate().skip(from.saturating_sub(MOUNTS) as usize) {
                if out.len() < most {
                    out.push(entry(name, Node { fs: *fs, id: ROOT_FOLDER }, MOUNTS + i as u64 + 1));
                }
            }
        }
        Ok(out)
    }

    fn read_all(&mut self, root: Node, path: &str) -> Result<Vec<u8>> {
        let node = self.resolve(root, root, path, true)?;
        let mut data = alloc::vec![0; self.attributes(node)?.size as usize];
        self.pool.read(node, 0, &mut data)?;
        Ok(data)
    }

    /// The folder for a path, with those above it. It is made if there is none.
    fn folder(&mut self, root: Node, path: &str) -> Result<Node> {
        let mut at = root;
        for name in path.split('/').filter(|p| !p.is_empty()) {
            at = match self.lookup(at, name) {
                Ok((node, Kind::Folder)) => node,
                Ok(_) => return Err(Error::NotFolder.into()),
                Err(NOT_FOUND) => self.make_inside(at, name, Kind::Folder, 0o755)?,
                Err(e) => return Err(e),
            };
        }
        Ok(at)
    }

    /// What the system makes belongs to whoever has the folder.
    fn make_inside(&mut self, folder: Node, name: &str, kind: Kind, mode: u16) -> Result<Node> {
        let node = self.pool.make(folder, name, kind, mode)?;
        let user = self.pool.attributes(folder)?.user;
        self.give(node, user)?;
        Ok(node)
    }

    fn write_all(&mut self, root: Node, path: &str, data: &[u8]) -> Result<()> {
        let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
        let folder = self.folder(root, folder)?;
        let node = match self.lookup(folder, name) {
            Ok((node, _)) => node,
            Err(NOT_FOUND) => self.make_inside(folder, name, Kind::File, 0o644)?,
            Err(e) => return Err(e),
        };
        self.pool.set_size(node, 0)?;
        self.pool.write(node, 0, data)?;
        Ok(())
    }

    fn remove_all(&mut self, folder: Node) -> Result<()> {
        while let Some(e) = self.pool.list_folder(folder, 0, 1)?.pop() {
            if e.kind == Kind::Folder {
                self.remove_all(Node { id: e.id, ..folder })?;
            }
            self.pool.remove(folder, &e.name, e.kind == Kind::Folder)?;
        }
        Ok(())
    }

    /// Puts the files of the image in place. If it is another one than the last time, there is a snapshot from before.
    fn prepare(&mut self, image: &[u8], id: [u8; 16], say: &mut dyn FnMut(&str)) -> Result<()> {
        if self.pool.find("home") == Err(Error::NotFound) {
            self.pool.create("home")?;
        }
        self.find_mounts()?;
        let root = Node { fs: self.root, id: ROOT_FOLDER };
        if let Ok((tmp, Kind::Folder)) = self.lookup(root, "tmp") {
            self.remove_all(tmp)?;
        }
        let new = format!("{:016x}", muru_fs::sum(image));
        let old = match self.read_all(root, INSTALLED) {
            Ok(data) => String::from_utf8_lossy(&data).into_owned(),
            Err(NOT_FOUND) => String::new(),
            Err(e) => return Err(e),
        };
        if old.lines().next() == Some(&new) {
            return Ok(());
        }
        if !old.is_empty() {
            let global = u64::from_le_bytes(id[..8].try_into().expect("8 bytes"));
            let name = format!("before-{}", &new[..8]);
            match self.pool.snapshot(self.root, &name, global) {
                Ok(_) => say(&format!(
                    "This is another version of MuruOS. The files from before are in /.snapshots/{name}.\n"
                )),
                Err(Error::Exists) => {}
                Err(e) => return Err(e.into()),
            }
        }
        let home = Node { fs: self.pool.number("home")?, id: ROOT_FOLDER };
        match self.pool.attributes(home) {
            // Disks from before there were users
            Ok(a) if a.user == ROOT => self.give_all(home, FIRST)?,
            Ok(_) | Err(Error::Locked) => {}
            Err(e) => return Err(e.into()),
        }
        // A file that was changed or removed since it was installed stays that way.
        let before: BTreeMap<&str, &str> =
            old.lines().skip(1).filter_map(|l| l.split_once(' ')).map(|(s, p)| (p, s)).collect();
        let mut list = new + "\n";
        let mut names = Vec::new();
        for (path, data) in archive(image) {
            let Some(data) = data else {
                self.folder(root, &path)?;
                continue;
            };
            let sum = format!("{:016x}", muru_fs::sum(data));
            let last = before.get(&path[..]).copied();
            if last != Some(&sum[..]) && self.sum_of(root, &path)?.as_deref() == last {
                self.write_all(root, &path, data)?;
            }
            list += &format!("{sum} {path}\n");
            names.push(path);
        }
        for (path, sum) in before {
            if !names.iter().any(|n| n == path) && self.sum_of(root, path)?.as_deref() == Some(sum) {
                let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
                let folder = self.folder(root, folder)?;
                self.pool.remove(folder, name, false)?;
            }
        }
        // Everybody can make files there, but can't remove those of others.
        let tmp = self.folder(root, "tmp")?;
        let a = self.pool.attributes(tmp)?;
        self.pool.set_attributes(tmp, &Attributes { mode: OWN_ONLY | 0o777, ..a })?;
        self.write_all(root, INSTALLED, list.as_bytes())?;
        Ok(self.pool.commit()?)
    }

    fn sum_of(&mut self, root: Node, path: &str) -> Result<Option<String>> {
        match self.read_all(root, path) {
            Ok(data) => Ok(Some(format!("{:016x}", muru_fs::sum(&data)))),
            Err(NOT_FOUND) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

pub fn describe(e: Error) -> &'static str {
    match e {
        Error::NotFound => "there is no such file system or snapshot",
        Error::Exists => "it exists already",
        Error::NoSpace => "there isn't enough space",
        Error::OverQuota => "it would have more than its quota",
        Error::ReadOnly => "it can't be changed",
        Error::Busy => "something still uses it",
        Error::Different => "the stream starts from another snapshot than the last one here",
        Error::Damaged => "a part of it is damaged",
        Error::Broken => "the disk doesn't work",
        Error::Invalid => "that isn't possible",
        Error::NotFolder => "it isn't a folder",
        Error::IsFolder => "it is a folder",
        Error::NotEmpty => "it isn't empty",
        Error::Locked => "it is locked",
        Error::WrongPassphrase => "the passphrase is wrong",
    }
}

fn describe_all(e: FsError) -> &'static str {
    match e {
        FsError::Pool(e) => describe(e),
        FsError::Loop => "there are too many symbolic links",
        FsError::OtherFileSystem => "it is in another file system",
        FsError::InUse => "a file system is there",
        FsError::NotTheLast => "there are newer snapshots",
        FsError::Denied | FsError::NotOwner => "the user may not do that",
    }
}

/// The files and folders in a `tar` archive. Folders have no data.
fn archive(tar: &[u8]) -> impl Iterator<Item = (String, Option<&[u8]>)> {
    fn text(b: &[u8]) -> &str {
        let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        core::str::from_utf8(&b[..end]).unwrap_or("")
    }
    let mut rest = tar;
    core::iter::from_fn(move || loop {
        let (head, data) = rest.split_at_checked(512).filter(|(head, _)| head[0] != 0)?;
        let size = usize::from_str_radix(text(&head[124..136]).trim(), 8).ok()?;
        let (name, prefix) = (text(&head[..100]), text(&head[345..500]));
        rest = data.get(size.next_multiple_of(512)..).unwrap_or_default();
        let path = if prefix.is_empty() { name.to_string() } else { format!("{prefix}/{name}") };
        let path = path.trim_start_matches("./").trim_end_matches('/').to_string();
        match head[156] {
            _ if path.is_empty() => {}
            b'5' => return Some((path, None)),
            0 | b'0' => return Some((path, Some(data.get(..size)?))),
            _ => {}
        }
    })
}

/// What a command for the storage gives back
pub enum Answer {
    Text(String),
    /// A stream to read, and one to write
    Send(Box<Sending>),
    Receive(Box<Receiver>),
}

/// A stream that is made while it is read
pub struct Sending {
    source: Source,
    part: Vec<u8>,
    done: usize,
}

// It is in a box already.
#[allow(clippy::large_enum_variant)]
enum Source {
    Snapshot(Sender),
    /// A line after each step. None once it is done
    Scrub(Option<Scrub>),
}

/// How much a scrub reads before other programs get a turn
const SCRUB_STEP: usize = 2 << 20;

impl Source {
    fn next(&mut self, pool: &mut Pool) -> Result<Option<Vec<u8>>> {
        let slot = match self {
            Source::Snapshot(sender) => return Ok(sender.next(pool)?),
            Source::Scrub(slot) => slot,
        };
        let Some(scrub) = slot else { return Ok(None) };
        pool.scrub_on(scrub, SCRUB_STEP)?;
        let (found, (all, read)) = (scrub.found(), scrub.progress());
        let state = match (scrub.is_done(), found.space_is_right) {
            (false, _) => "running",
            (true, true) => "right",
            (true, false) => "wrong",
        };
        let line = format!("{}\t{}\t{}\t{state}\t{all}\t{read}\n", found.blocks, found.repaired, found.damaged);
        if scrub.is_done() {
            *slot = None;
        }
        Ok(Some(line.into_bytes()))
    }
}

impl Files {
    /// Does what the program `fs` asks for. A file system is written as its path, and a snapshot as `/home@name`.
    pub fn command(&mut self, args: &[String], random: u64) -> Result<Answer> {
        let inner = self.inner();
        inner.close()?;
        let args: Vec<&str> = args.iter().map(|a| &a[..]).collect();
        inner.may_command(&args)?;
        let answer = inner.command(&args, random);
        inner.find_mounts()?;
        answer
    }

    pub fn read_stream(&mut self, s: &mut Sending, out: &mut [u8]) -> Result<usize> {
        if s.done == s.part.len() {
            s.part = s.source.next(&mut self.inner().pool)?.unwrap_or_default();
            s.done = 0;
        }
        let n = out.len().min(s.part.len() - s.done);
        out[..n].copy_from_slice(&s.part[s.done..s.done + n]);
        s.done += n;
        Ok(n)
    }

    pub fn write_stream(&mut self, r: &mut Receiver, data: &[u8]) -> Result<()> {
        Ok(r.push(&mut self.inner().pool, data)?)
    }

    pub fn finish_stream(&mut self, r: Receiver) -> Result<()> {
        let inner = self.inner();
        r.finish(&mut inner.pool)?;
        inner.find_mounts()
    }
}

/// The name of a file system at a path
fn name_of(path: &str) -> Result<&str> {
    path.strip_prefix('/').filter(|name| !name.contains('/') && *name != DEVICES_NAME).ok_or(Error::Invalid.into())
}

impl Inner {
    fn file_system(&mut self, path: &str) -> Result<u64> {
        Ok(self.pool.number(name_of(path)?)?)
    }

    fn snapshot(&mut self, path: &str) -> Result<muru_fs::Snapshot> {
        let (path, name) = path.split_once('@').ok_or(Error::Invalid)?;
        let id = self.file_system(path)?;
        Ok(self.pool.snapshots(id)?.into_iter().find(|s| s.name == name).ok_or(Error::NotFound)?)
    }

    /// Whoever owns the folder at the top of a file system can use its snapshots and its encryption. The rest is for root.
    fn may_command(&mut self, args: &[&str]) -> Result<()> {
        let path = match args {
            _ if self.user == ROOT => return Ok(()),
            ["list" | "status" | "snapshots", ..] => return Ok(()),
            // These take the passphrase.
            ["unlock" | "passphrase", ..] => return Ok(()),
            ["snapshot" | "back" | "lock" | "encrypt" | "send", path, ..] => path,
            ["remove", path] if path.contains('@') => path,
            _ => return Err(FsError::NotOwner),
        };
        let id = self.file_system(path.split('@').next().unwrap_or(path))?;
        self.owns(Node { fs: id, id: ROOT_FOLDER })
    }

    fn command(&mut self, args: &[&str], random: u64) -> Result<Answer> {
        let mut out = String::new();
        match args {
            ["list"] => {
                self.pool.commit()?;
                for (name, id, used) in self.pool.file_systems()? {
                    let (quota, copy) = self.pool.limits(id)?;
                    let lock = match self.pool.encryption(id)? {
                        None => "",
                        Some(true) => "locked",
                        Some(false) => "encrypted",
                    };
                    out += &format!("/{name}\t{used}\t{quota}\t{}\t{}\n", if copy { "copy" } else { "" }, lock);
                }
            }
            ["snapshots", path] => {
                let id = self.file_system(path)?;
                for s in self.pool.snapshots(id)? {
                    out += &format!("{path}@{}\t{}\t{}\n", s.name, s.bytes(), s.time / 1_000_000_000);
                }
            }
            ["status"] => {
                let (size, free) = self.pool.size();
                let (disks, repaired) = (self.pool.disks(), self.pool.repaired());
                let working = disks.iter().filter(|&&d| d).count();
                let kept = if self.kept { "disk" } else { "memory" };
                out = format!("{kept}\t{size}\t{free}\t{}\t{working}\t{repaired}\n", disks.len());
            }
            ["scrub"] => {
                let source = Source::Scrub(Some(self.pool.start_scrub()?));
                return Ok(Answer::Send(Box::new(Sending { source, part: Vec::new(), done: 0 })));
            }
            ["snapshot", path] => {
                let (path, name) = path.split_once('@').ok_or(Error::Invalid)?;
                let id = self.file_system(path)?;
                self.pool.snapshot(id, name, random)?;
            }
            ["remove", path] if path.contains('@') => {
                let s = self.snapshot(path)?;
                self.forget(s.id)?;
                self.pool.remove_snapshot(s.id)?;
            }
            // Programs need this one.
            ["remove", "/"] => return Err(FsError::InUse),
            ["remove", path] => {
                let id = self.file_system(path)?;
                self.pool.destroy(id)?;
            }
            ["back", path] => {
                let s = self.snapshot(path)?;
                let later: Vec<u64> =
                    self.pool.snapshots(s.of)?.iter().filter(|o| o.commit > s.commit).map(|o| o.id).collect();
                if !later.is_empty() {
                    return Err(FsError::NotTheLast);
                }
                self.pool.go_back(s.of)?;
            }
            ["create", path] => {
                self.pool.create(name_of(path)?)?;
            }
            ["create", path, passphrase] => {
                self.pool.create_encrypted(name_of(path)?, passphrase.as_bytes(), WORK)?;
            }
            // The system couldn't start.
            ["encrypt", "/", _] => return Err(FsError::InUse),
            ["encrypt", path, passphrase] => {
                let id = self.file_system(path)?;
                self.pool.encrypt(id, passphrase.as_bytes(), WORK)?;
            }
            ["unlock", path, passphrase] => {
                let id = self.file_system(path)?;
                self.pool.unlock(id, passphrase.as_bytes())?;
            }
            ["lock", path] => {
                let id = self.file_system(path)?;
                let all = self.snapshots.iter().filter(|(_, of)| **of == id).map(|(id, _)| *id).collect::<Vec<_>>();
                all.into_iter().try_for_each(|id| self.forget(id))?;
                self.pool.lock(id)?;
            }
            ["passphrase", path, old, new] => {
                let id = self.file_system(path)?;
                self.pool.set_passphrase(id, old.as_bytes(), new.as_bytes(), WORK)?;
            }
            ["clone", from, to] => {
                let s = self.snapshot(from)?;
                self.pool.clone_snapshot(s.id, name_of(to)?)?;
            }
            ["quota", path, bytes] => {
                let id = self.file_system(path)?;
                self.pool.set_quota(id, bytes.parse().map_err(|_| Error::Invalid)?)?;
            }
            ["copy", path, on] => {
                let id = self.file_system(path)?;
                self.pool.set_copy(id, *on == "on")?;
            }
            ["send", to, from @ ..] => {
                let to = self.snapshot(to)?.id;
                let from = from.first().map(|from| self.snapshot(from)).transpose()?.map(|s| s.id);
                let source = Source::Snapshot(self.pool.send(from, to)?);
                return Ok(Answer::Send(Box::new(Sending { source, part: Vec::new(), done: 0 })));
            }
            ["receive", path] => return Ok(Answer::Receive(Box::new(self.pool.receive(name_of(path)?)?))),
            _ => return Err(Error::Invalid.into()),
        }
        Ok(Answer::Text(out))
    }

    /// Stops showing a snapshot.
    fn forget(&mut self, id: u64) -> Result<()> {
        self.pool.leave(id)?;
        self.snapshots.remove(&id);
        Ok(())
    }
}
