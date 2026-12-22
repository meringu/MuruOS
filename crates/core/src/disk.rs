//! Keeps `/home` on a disk.
//!
//! The first sector says that the disk is for MuruOS; nothing is ever written to another one. The rest is a tree of
//! blocks. A folder lists its files with their first blocks, and whatever points to a block has its checksum. A block that
//! is in use is never overwritten: a change goes to free blocks, and so do the blocks that lead to it, up to `/home`. Then
//! one sector is written, the start, which says where `/home` is now. There are two starts, written in turns, so a write
//! that is cut off leaves the last state as it was.

use crate::host::Host;
use crate::vfs::{FsError, NodeId, NodeType, Vfs, ROOT};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

pub const SECTOR: usize = 512;
/// What the first sector starts with
pub const MARK: &[u8; 12] = b"MURUOS DISK\x02";
const HOME: &str = "/home";
const BLOCK: usize = 2 * SECTOR;
/// Block 0 has the mark, and the next two have the starts.
const FIRST: u32 = 3;
/// How many bytes a `Ref` takes on the disk
const REF: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskError {
    /// The disk doesn't answer, says that it failed, or has something else in a block than was written.
    Broken,
    Full,
}

pub trait Disk {
    fn sectors(&self) -> u64;
    /// `data` is a whole number of sectors.
    fn read(&mut self, sector: u64, data: &mut [u8]) -> Result<(), DiskError>;
    fn write(&mut self, sector: u64, data: &[u8]) -> Result<(), DiskError>;
    /// Waits until everything is on the disk itself.
    fn flush(&mut self) -> Result<(), DiskError>;
}

/// Whether the disk is for MuruOS
pub fn is_ours(disk: &mut dyn Disk) -> bool {
    let mut first = [0; SECTOR];
    disk.sectors() > 8 && disk.read(0, &mut first).is_ok() && first.starts_with(MARK)
}

/// A block, and the checksum of what is in it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ref {
    block: u32,
    sum: u64,
}

impl Ref {
    fn bytes(self) -> [u8; REF] {
        let mut out = [0; REF];
        out[..4].copy_from_slice(&self.block.to_le_bytes());
        out[4..].copy_from_slice(&self.sum.to_le_bytes());
        out
    }

    fn from(data: &[u8]) -> Ref {
        Ref { block: u32::from_le_bytes(data[..4].try_into().unwrap()), sum: number(&data[4..]) }
    }
}

/// Where a file or the list of a folder is. The first level has its blocks. If there are several, the next level has the
/// blocks with the `Ref`s of this one, until one is left.
#[derive(Debug, Clone, Default)]
struct Place {
    len: usize,
    levels: Vec<Vec<Ref>>,
}

impl Place {
    /// The length and the last `Ref`, from which the others can be found
    fn bytes(&self) -> [u8; 8 + REF] {
        let mut out = [0; 8 + REF];
        out[..8].copy_from_slice(&(self.len as u64).to_le_bytes());
        if let Some(top) = self.levels.last() {
            out[8..].copy_from_slice(&top[0].bytes());
        }
        out
    }
}

/// What is on the disk
#[derive(Default)]
pub struct Saved {
    /// Goes up by one with each save
    number: u64,
    /// `Vfs::changes` at that time
    changes: u64,
    places: BTreeMap<NodeId, Place>,
    used: BTreeSet<u32>,
}

/// Replaces `/home` by what is on the disk. A new disk leaves it as it is.
pub fn load(disk: &mut dyn Disk, fs: &mut Vfs) -> Result<Saved, DiskError> {
    let mut starts = Vec::new();
    for n in 0..2 {
        let mut data = [0; SECTOR];
        disk.read(start_sector(n), &mut data)?;
        if number(&data) != 0 && checksum(&data[..SECTOR - 8]) == number(&data[SECTOR - 8..]) {
            starts.push(data);
        }
    }
    starts.sort_by_key(|data| core::cmp::Reverse(number(data)));
    if starts.is_empty() {
        return Ok(Saved::default());
    }
    // The older one is for a disk that lost blocks of the last save.
    for data in starts {
        let mut saved = Saved { number: number(&data), ..Saved::default() };
        let home = fs.mkdir_p(ROOT, HOME).map_err(|_| DiskError::Broken)?;
        let old = fs.clone();
        fs.clear(home).map_err(|_| DiskError::Broken)?;
        if load_folder(disk, fs, home, &data[8..], &mut saved).is_ok() {
            saved.changes = fs.changes();
            saved.find_used();
            return Ok(saved);
        }
        *fs = old;
    }
    Err(DiskError::Broken)
}

fn load_folder(
    disk: &mut dyn Disk,
    fs: &mut Vfs,
    folder: NodeId,
    at: &[u8],
    saved: &mut Saved,
) -> Result<(), DiskError> {
    let (list, place) = load_place(disk, at)?;
    saved.places.insert(folder, place);
    let broken = |_: FsError| DiskError::Broken;
    let mut rest = &list[..];
    while let [kind, a, b, c, d, more @ ..] = rest {
        let len = u32::from_le_bytes([*a, *b, *c, *d]) as usize;
        let (name, more) = more.split_at_checked(len).ok_or(DiskError::Broken)?;
        let (at, more) = more.split_at_checked(8 + REF).ok_or(DiskError::Broken)?;
        let name = String::from_utf8_lossy(name);
        if *kind == 1 {
            let id = fs.create_dir(folder, &name).map_err(broken)?;
            load_folder(disk, fs, id, at, saved)?;
        } else {
            let (data, place) = load_place(disk, at)?;
            let id = fs.create_file(folder, &name).map_err(broken)?;
            fs.write(id, 0, &data).map_err(broken)?;
            saved.places.insert(id, place);
        }
        rest = more;
    }
    Ok(())
}

/// Reads what `Place::bytes` leads to.
fn load_place(disk: &mut dyn Disk, at: &[u8]) -> Result<(Vec<u8>, Place), DiskError> {
    let len = number(at);
    if len > disk.sectors() * SECTOR as u64 {
        return Err(DiskError::Broken);
    }
    let len = len as usize;
    if len == 0 {
        return Ok((Vec::new(), Place::default()));
    }
    // How many bytes each level has
    let mut sizes = alloc::vec![len];
    while sizes[sizes.len() - 1] > BLOCK {
        sizes.push(sizes[sizes.len() - 1].div_ceil(BLOCK) * REF);
    }
    let mut refs = alloc::vec![Ref::from(&at[8..])];
    let mut levels = Vec::new();
    let mut data = Vec::new();
    for size in sizes.into_iter().rev() {
        data = load_blocks(disk, &refs)?;
        data.truncate(size);
        let below = data.as_chunks::<REF>().0.iter().map(|r| Ref::from(r)).collect();
        levels.push(core::mem::replace(&mut refs, below));
    }
    levels.reverse();
    Ok((data, Place { len, levels }))
}

fn load_blocks(disk: &mut dyn Disk, refs: &[Ref]) -> Result<Vec<u8>, DiskError> {
    let mut data = alloc::vec![0; refs.len() * BLOCK];
    let mut at = 0;
    // Blocks that follow each other are read together.
    for run in refs.chunk_by(|a, b| a.block.checked_add(1) == Some(b.block)) {
        let end = at + run.len() * BLOCK;
        if run[0].block < FIRST || run[run.len() - 1].block >= blocks(disk) {
            return Err(DiskError::Broken);
        }
        disk.read(sector(run[0].block), &mut data[at..end])?;
        at = end;
    }
    let right = data.chunks(BLOCK).zip(refs).all(|(block, r)| checksum(block) == r.sum);
    if right {
        Ok(data)
    } else {
        Err(DiskError::Broken)
    }
}

/// Writes what has changed in `/home` since the last time.
pub fn save(disk: &mut dyn Disk, fs: &Vfs, saved: &mut Saved) -> Result<(), DiskError> {
    let mut save = Save { fs, old: saved, blocks: blocks(disk), next: FIRST, places: BTreeMap::new(), new: Vec::new() };
    let top = match fs.resolve(ROOT, HOME) {
        Ok(home) if fs.node_type(home) == NodeType::Dir => save.folder(home)?,
        _ => Place::default().bytes(),
    };
    let Save { places, new, .. } = save;
    for run in new.chunk_by(|a, b| a.0 + 1 == b.0) {
        let data: Vec<u8> = run.iter().flat_map(|(_, data)| data).copied().collect();
        disk.write(sector(run[0].0), &data)?;
    }
    disk.flush()?;
    let number = saved.number + 1;
    let mut start = [0; SECTOR];
    start[..8].copy_from_slice(&number.to_le_bytes());
    start[8..16 + REF].copy_from_slice(&top);
    let sum = checksum(&start[..SECTOR - 8]);
    start[SECTOR - 8..].copy_from_slice(&sum.to_le_bytes());
    disk.write(start_sector(number % 2), &start)?;
    disk.flush()?;
    *saved = Saved { number, changes: fs.changes(), places, used: BTreeSet::new() };
    saved.find_used();
    Ok(())
}

impl Saved {
    fn find_used(&mut self) {
        self.used = self.places.values().flat_map(|p| p.levels.iter().flatten()).map(|r| r.block).collect();
    }
}

struct Save<'a> {
    fs: &'a Vfs,
    old: &'a Saved,
    /// How many the disk has
    blocks: u32,
    /// Those before this one are in use.
    next: u32,
    places: BTreeMap<NodeId, Place>,
    /// The blocks to write, in order
    new: Vec<(u32, Vec<u8>)>,
}

impl Save<'_> {
    /// The place of a folder, after everything in it has one
    fn folder(&mut self, folder: NodeId) -> Result<[u8; 8 + REF], DiskError> {
        let mut list = Vec::new();
        for (name, id) in self.fs.list(folder).unwrap_or_default() {
            let is_folder = self.fs.node_type(id) == NodeType::Dir;
            let at = if is_folder { self.folder(id)? } else { self.place(id, self.fs.read_all(id).unwrap_or(&[]))? };
            list.push(is_folder as u8);
            list.extend_from_slice(&(name.len() as u32).to_le_bytes());
            list.extend_from_slice(name.as_bytes());
            list.extend_from_slice(&at);
        }
        self.place(folder, &list)
    }

    fn place(&mut self, id: NodeId, data: &[u8]) -> Result<[u8; 8 + REF], DiskError> {
        let old = self.old.places.get(&id);
        let place = match old {
            Some(old) if self.fs.changed_at(id) <= self.old.changes => old.clone(),
            _ => {
                let mut place = Place { len: data.len(), levels: Vec::new() };
                let mut above;
                let mut data = data;
                while !data.is_empty() {
                    let before = old.and_then(|old| old.levels.get(place.levels.len()));
                    let refs = self.level(data, before.map_or(&[], |refs| refs))?;
                    above = refs.iter().flat_map(|r| r.bytes()).collect::<Vec<_>>();
                    data = if refs.len() > 1 { &above } else { &[] };
                    place.levels.push(refs);
                }
                place
            }
        };
        let at = place.bytes();
        self.places.insert(id, place);
        Ok(at)
    }

    /// Finds a block for each piece of `data`: the one from before if it is the same, or a free one.
    fn level(&mut self, data: &[u8], before: &[Ref]) -> Result<Vec<Ref>, DiskError> {
        let mut refs = Vec::new();
        for (i, piece) in data.chunks(BLOCK).enumerate() {
            let mut piece = piece.to_vec();
            piece.resize(BLOCK, 0);
            let sum = checksum(&piece);
            if let Some(same) = before.get(i).filter(|r| r.sum == sum) {
                refs.push(*same);
                continue;
            }
            while self.old.used.contains(&self.next) {
                self.next += 1;
            }
            if self.next >= self.blocks {
                return Err(DiskError::Full);
            }
            refs.push(Ref { block: self.next, sum });
            self.new.push((self.next, piece));
            self.next += 1;
        }
        Ok(refs)
    }
}

fn blocks(disk: &dyn Disk) -> u32 {
    (disk.sectors() / (BLOCK / SECTOR) as u64).min(u32::MAX as u64) as u32
}

fn sector(block: u32) -> u64 {
    block as u64 * (BLOCK / SECTOR) as u64
}

fn start_sector(n: u64) -> u64 {
    sector(1 + n as u32)
}

/// The first eight bytes
fn number(data: &[u8]) -> u64 {
    u64::from_le_bytes(data[..8].try_into().unwrap())
}

/// What `/home` was like when it was last saved
#[derive(Default)]
pub struct Home {
    /// None without a disk
    saved: Option<Saved>,
    /// The folder, and when it had last changed
    seen: Option<(NodeId, u64)>,
    /// When the first change after that was noticed
    since: Option<u64>,
}

/// Programs that never wait have their changes saved this often.
const WAIT_NS: u64 = 2_000_000_000;

impl Home {
    /// Puts what is on the disk into `/home`.
    pub fn open(&mut self, fs: &mut Vfs, host: &mut dyn Host) {
        let Some(disk) = host.disk() else { return };
        match load(disk, fs) {
            Ok(saved) => self.saved = Some(saved),
            Err(_) => host.console_write(b"The disk can't be read, so changes in /home won't be saved.\n"),
        }
        self.seen = state(fs);
    }

    /// Saves `/home` if something in it has changed: at once, or if that was a while ago.
    pub fn save(&mut self, fs: &Vfs, host: &mut dyn Host, at_once: bool) {
        let Some(saved) = &mut self.saved else { return };
        let state = state(fs);
        if state == self.seen {
            return;
        }
        let now = host.monotonic_ns();
        if !at_once && now - *self.since.get_or_insert(now) < WAIT_NS {
            return;
        }
        let Some(disk) = host.disk() else { return };
        let result = save(disk, fs, saved);
        (self.seen, self.since) = (state, None);
        let why = match result {
            Ok(()) => return,
            Err(DiskError::Broken) => "The disk can't be written".to_string(),
            Err(DiskError::Full) => {
                format!("/home doesn't fit on the disk, which has {} KB", disk.sectors() * SECTOR as u64 / 1024)
            }
        };
        host.console_write(format!("{why}. The last changes aren't saved.\n").as_bytes());
    }
}

fn state(fs: &Vfs) -> Option<(NodeId, u64)> {
    fs.resolve(ROOT, HOME).ok().map(|home| (home, fs.changed_at(home)))
}

/// FNV-1a
fn checksum(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |sum, &b| (sum ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A disk that stops writing after some sectors, as when the power fails
    struct Memory(Vec<u8>, usize);

    impl Disk for Memory {
        fn sectors(&self) -> u64 {
            (self.0.len() / SECTOR) as u64
        }
        fn read(&mut self, sector: u64, data: &mut [u8]) -> Result<(), DiskError> {
            let at = sector as usize * SECTOR;
            data.copy_from_slice(&self.0[at..at + data.len()]);
            Ok(())
        }
        fn write(&mut self, sector: u64, data: &[u8]) -> Result<(), DiskError> {
            for (n, part) in data.chunks(SECTOR).enumerate() {
                if self.1 == 0 {
                    return Err(DiskError::Broken);
                }
                self.1 -= 1;
                let at = (sector as usize + n) * SECTOR;
                self.0[at..at + SECTOR].copy_from_slice(part);
            }
            Ok(())
        }
        fn flush(&mut self) -> Result<(), DiskError> {
            Ok(())
        }
    }

    fn new_disk(sectors: usize) -> Memory {
        let mut data = alloc::vec![0; sectors * SECTOR];
        data[..MARK.len()].copy_from_slice(MARK);
        Memory(data, usize::MAX)
    }

    fn text(fs: &Vfs, path: &str) -> Option<String> {
        let id = fs.resolve(ROOT, path).ok()?;
        fs.read_all(id).ok().map(|d| String::from_utf8_lossy(d).into_owned())
    }

    fn files(list: &[(&str, &str)]) -> Vfs {
        let mut fs = Vfs::new();
        fs.mkdir_p(ROOT, "/home/empty").unwrap();
        for (path, data) in list {
            let folder = path.rsplit_once('/').unwrap().0;
            fs.mkdir_p(ROOT, folder).unwrap();
            fs.write_file(ROOT, path, data.as_bytes()).unwrap();
        }
        fs
    }

    #[test]
    fn home_comes_back() {
        let mut disk = new_disk(101);
        assert!(is_ours(&mut disk));
        assert!(!is_ours(&mut Memory(alloc::vec![0; 100 * SECTOR], 0)));
        let long = "long ".repeat(1000);
        let fs = files(&[("/home/a", "one"), ("/home/b/c/d", &long), ("/etc/x", "not kept")]);
        let mut fresh = files(&[("/home/hello", "from the image"), ("/home/a", "old")]);
        let mut saved = load(&mut disk, &mut fresh).unwrap();
        assert_eq!(text(&fresh, "/home/hello").as_deref(), Some("from the image"));
        for _ in 0..3 {
            save(&mut disk, &fs, &mut saved).unwrap();
        }
        load(&mut disk, &mut fresh).unwrap();
        assert_eq!(text(&fresh, "/home/a").as_deref(), Some("one"));
        assert_eq!(text(&fresh, "/home/b/c/d"), Some(long));
        assert!(fresh.resolve(ROOT, "/home/empty").is_ok());
        assert_eq!((text(&fresh, "/home/hello"), text(&fresh, "/etc/x")), (None, None));
    }

    #[test]
    fn a_write_that_is_cut_off_changes_nothing() {
        for sectors in 0..20 {
            let mut disk = new_disk(101);
            let mut saved = load(&mut disk, &mut Vfs::new()).unwrap();
            let mut fs = files(&[("/home/a", "0")]);
            save(&mut disk, &fs, &mut saved).unwrap();
            fs.write_file(ROOT, "/home/a", b"1").unwrap();
            save(&mut disk, &fs, &mut saved).unwrap();
            disk.1 = sectors;
            fs.write_file(ROOT, "/home/a", b"2").unwrap();
            fs.write_file(ROOT, "/home/b", &[1; 5000]).unwrap();
            let whole = save(&mut disk, &fs, &mut saved).is_ok();
            let mut fs = Vfs::new();
            load(&mut disk, &mut fs).unwrap();
            assert_eq!(text(&fs, "/home/a").as_deref(), Some(if whole { "2" } else { "1" }), "{sectors} sectors");
            assert_eq!(whole, sectors > 16);
        }
    }

    #[test]
    fn a_full_disk_keeps_the_last_state() {
        let mut disk = new_disk(20);
        let mut saved = load(&mut disk, &mut Vfs::new()).unwrap();
        let mut fs = files(&[("/home/a", "1")]);
        save(&mut disk, &fs, &mut saved).unwrap();
        fs.write_file(ROOT, "/home/a", &[1; 9000]).unwrap();
        assert_eq!(save(&mut disk, &fs, &mut saved), Err(DiskError::Full));
        let mut fs = Vfs::new();
        load(&mut disk, &mut fs).unwrap();
        assert_eq!(text(&fs, "/home/a").as_deref(), Some("1"));
    }

    #[test]
    fn only_changes_are_written() {
        let mut disk = new_disk(5000);
        let mut fs = files(&[("/home/large", &"0123456789".repeat(100_000)), ("/home/b/c", "1"), ("/home/d", "2")]);
        let mut saved = load(&mut disk, &mut Vfs::new()).unwrap();
        save(&mut disk, &fs, &mut saved).unwrap();
        let mut written = |fs: &Vfs, saved: &mut Saved| {
            disk.1 = 1_000_000;
            save(&mut disk, fs, saved).unwrap();
            1_000_000 - disk.1
        };
        // One block of the file, three that lead to it, the list of /home, and the start
        let large = fs.resolve(ROOT, "/home/large").unwrap();
        fs.write(large, 500_000, b"new").unwrap();
        assert_eq!(written(&fs, &mut saved), 9);
        // The lists of both folders
        let home = fs.resolve(ROOT, "/home").unwrap();
        let b = fs.resolve(home, "b").unwrap();
        fs.rename(home, "large", b, "moved").unwrap();
        assert_eq!(written(&fs, &mut saved), 5);
        let mut fresh = Vfs::new();
        load(&mut disk, &mut fresh).unwrap();
        assert_eq!(text(&fresh, "/home/b/moved"), text(&fs, "/home/b/moved"));
        assert!(text(&fresh, "/home/b/moved").unwrap()[499_999..].starts_with("9new3"));
    }

    /// Random changes, with some writes cut off. After each, the disk has the last state or the one before.
    #[test]
    fn many_changes() {
        let mut random = 1u64;
        let mut below = |n: u64| {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (random >> 33) % n
        };
        let state = |fs: &Vfs| {
            fn walk(fs: &Vfs, folder: NodeId, path: &str, out: &mut Vec<(String, Vec<u8>)>) {
                for (name, id) in fs.list(folder).unwrap() {
                    let path = format!("{path}/{name}");
                    out.push((path.clone(), fs.read_all(id).unwrap_or(b"folder").to_vec()));
                    if fs.node_type(id) == NodeType::Dir {
                        walk(fs, id, &path, out);
                    }
                }
            }
            let mut out = Vec::new();
            walk(fs, fs.resolve(ROOT, "/home").unwrap(), "", &mut out);
            out
        };
        let mut disk = new_disk(600);
        let mut fs = files(&[]);
        let mut saved = load(&mut disk, &mut Vfs::new()).unwrap();
        save(&mut disk, &fs, &mut saved).unwrap();
        let mut last = state(&fs);
        let (mut kept, mut cut, mut full) = (0, 0, 0);
        for _ in 0..3000 {
            for _ in 0..below(4) {
                let folder = ["/home", "/home/empty", "/home/empty/x", "/tmp"][below(4) as usize];
                let Ok(folder) = fs.mkdir_p(ROOT, folder) else { continue };
                let name = ["a", "b", "c", "x"][below(4) as usize];
                match (below(6), fs.resolve(folder, name)) {
                    (0, _) => drop(fs.remove(folder, name, false)),
                    (1, _) => drop(fs.remove(folder, name, true)),
                    (2, _) => {
                        let to = fs.mkdir_p(ROOT, ["/home", "/tmp"][below(2) as usize]).unwrap();
                        let _ = fs.rename(folder, name, to, ["a", "b", "c"][below(3) as usize]);
                    }
                    (3, Ok(id)) => drop(fs.set_len(id, below(100_000))),
                    (_, Ok(id)) => {
                        let _ = fs.write(id, below(20_000), &alloc::vec![below(256) as u8; below(3000) as usize]);
                    }
                    _ => drop(fs.create_file(folder, name)),
                }
            }
            disk.1 = if below(4) == 0 { below(30) as usize } else { usize::MAX };
            match save(&mut disk, &fs, &mut saved) {
                Ok(()) => (last, kept) = (state(&fs), kept + 1),
                Err(DiskError::Broken) => cut += 1,
                Err(DiskError::Full) => full += 1,
            }
            let mut fresh = Vfs::new();
            let loaded = load(&mut disk, &mut fresh).unwrap();
            assert!(state(&fresh) == last);
            // As after a restart
            if below(10) == 0 {
                (fs, saved) = (fresh, loaded);
            }
        }
        assert!(kept > 500 && cut > 100 && full > 10, "{kept} {cut} {full}");
    }

    #[test]
    fn a_changed_block_is_noticed() {
        let mut disk = new_disk(100);
        let mut saved = load(&mut disk, &mut Vfs::new()).unwrap();
        save(&mut disk, &files(&[("/home/a", "1")]), &mut saved).unwrap();
        disk.0[sector(FIRST) as usize * SECTOR] ^= 1;
        let mut fs = files(&[("/home/hello", "from the image")]);
        assert_eq!(load(&mut disk, &mut fs).err(), Some(DiskError::Broken));
        assert_eq!(text(&fs, "/home/hello").as_deref(), Some("from the image"));
    }
}
