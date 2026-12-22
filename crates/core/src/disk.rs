//! Keeps `/home` on a disk.
//!
//! The first sector says that the disk is for MuruOS; nothing is ever written to another one. The rest is two halves,
//! which take turns: each holds all of `/home`, with a number that goes up and a checksum. A write that is cut off leaves
//! the other half as it was.

use crate::host::Host;
use crate::vfs::{FsError, NodeId, NodeType, Vfs, ROOT};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

pub const SECTOR: usize = 512;
/// What the first sector starts with
pub const MARK: &[u8; 12] = b"MURUOS DISK\x01";
const HOME: &str = "/home";
/// Of a half: its number, how many bytes follow, and their checksum
const HEADER: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskError {
    /// The disk doesn't answer, or says that it failed.
    Broken,
    /// How many bytes there are, and how many fit
    Full(usize, usize),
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
    disk.sectors() > 4 && disk.read(0, &mut first).is_ok() && first.starts_with(MARK)
}

/// Where the last copy is, and its number.
#[derive(Default)]
pub struct Saved {
    number: u64,
    half: u64,
}

/// The first sector of a half, and how many sectors it has
fn half(disk: &dyn Disk, n: u64) -> (u64, u64) {
    let size = (disk.sectors() - 1) / 2;
    (1 + n * size, size)
}

/// Replaces `/home` by what is on the disk. A new disk leaves it as it is.
pub fn load(disk: &mut dyn Disk, fs: &mut Vfs) -> Result<Saved, DiskError> {
    let mut best: Option<(Saved, Vec<u8>)> = None;
    for n in 0..2 {
        let (start, sectors) = half(disk, n);
        let mut data = alloc::vec![0; SECTOR];
        disk.read(start, &mut data)?;
        let field = |i: usize| u64::from_le_bytes(data[i * 8..i * 8 + 8].try_into().unwrap());
        let (number, len, sum) = (field(0), field(1), field(2));
        let new = best.as_ref().is_none_or(|b| b.0.number < number);
        if number == 0 || !new || len > sectors * SECTOR as u64 - HEADER as u64 {
            continue;
        }
        data.resize((HEADER + len as usize).next_multiple_of(SECTOR), 0);
        if data.len() > SECTOR {
            disk.read(start + 1, &mut data[SECTOR..])?;
        }
        data.truncate(HEADER + len as usize);
        data.drain(..HEADER);
        if checksum(&data) == sum {
            best = Some((Saved { number, half: n }, data));
        }
    }
    let Some((saved, data)) = best else { return Ok(Saved { number: 0, half: 1 }) };
    // The checksum was right, so this can only fail if there is a mistake in `pack`.
    let _ = unpack(fs, &data);
    Ok(saved)
}

/// Writes `/home` to the half that has the older copy.
pub fn save(disk: &mut dyn Disk, fs: &Vfs, last: &mut Saved) -> Result<(), DiskError> {
    let mut data = alloc::vec![0; HEADER];
    if let Ok(home) = fs.resolve(ROOT, HOME) {
        pack(fs, home, "", &mut data);
    }
    let (start, sectors) = half(disk, 1 - last.half);
    let room = sectors as usize * SECTOR;
    if data.len() > room {
        return Err(DiskError::Full(data.len(), room));
    }
    let number = last.number + 1;
    let sum = checksum(&data[HEADER..]);
    for (i, field) in [number, (data.len() - HEADER) as u64, sum].into_iter().enumerate() {
        data[i * 8..i * 8 + 8].copy_from_slice(&field.to_le_bytes());
    }
    data.resize(data.len().next_multiple_of(SECTOR), 0);
    // The first sector goes last: it says that the others are there.
    if data.len() > SECTOR {
        disk.write(start + 1, &data[SECTOR..])?;
        disk.flush()?;
    }
    disk.write(start, &data[..SECTOR])?;
    disk.flush()?;
    *last = Saved { number, half: 1 - last.half };
    Ok(())
}

/// What `/home` was like when it was last saved
#[derive(Default)]
pub struct Home {
    /// None without a disk
    saved: Option<Saved>,
    folder: Option<NodeId>,
    changes: u64,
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
        self.folder = fs.resolve(ROOT, HOME).ok();
        fs.watch(self.folder);
        self.changes = fs.changes();
    }

    /// Saves `/home` if something in it has changed: at once, or if that was a while ago.
    pub fn save(&mut self, fs: &mut Vfs, host: &mut dyn Host, at_once: bool) {
        let Some(saved) = &mut self.saved else { return };
        let folder = fs.resolve(ROOT, HOME).ok();
        if (folder, fs.changes()) == (self.folder, self.changes) {
            return;
        }
        let now = host.monotonic_ns();
        if !at_once && now - *self.since.get_or_insert(now) < WAIT_NS {
            return;
        }
        let Some(disk) = host.disk() else { return };
        let result = save(disk, fs, saved);
        fs.watch(folder);
        (self.folder, self.changes, self.since) = (folder, fs.changes(), None);
        let why = match result {
            Ok(()) => return,
            Err(DiskError::Broken) => "The disk can't be written".into(),
            Err(DiskError::Full(size, room)) => {
                format!("/home needs {} KB, and the disk has room for {} KB", size.div_ceil(1024), room / 1024)
            }
        };
        host.console_write(format!("{why}. The last changes aren't saved.\n").as_bytes());
    }
}

/// For each file and folder: whether it is a folder, the lengths of its path and contents, and those two
fn pack(fs: &Vfs, folder: usize, path: &str, out: &mut Vec<u8>) {
    for (name, id) in fs.list(folder).unwrap_or_default() {
        let path = if path.is_empty() { name } else { format!("{path}/{name}") };
        let data = fs.read_all(id).unwrap_or_default();
        let is_folder = fs.node_type(id) == NodeType::Dir;
        out.push(is_folder as u8);
        out.extend_from_slice(&(path.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(path.as_bytes());
        out.extend_from_slice(data);
        if is_folder {
            pack(fs, id, &path, out);
        }
    }
}

fn unpack(fs: &mut Vfs, mut data: &[u8]) -> Result<(), FsError> {
    let home = fs.mkdir_p(ROOT, HOME)?;
    fs.clear(home)?;
    while let [kind, a, b, c, d, e, f, g, h, rest @ ..] = data {
        let (path, contents) =
            (u32::from_le_bytes([*a, *b, *c, *d]) as usize, u32::from_le_bytes([*e, *f, *g, *h]) as usize);
        let (path, rest) = rest.split_at_checked(path).ok_or(FsError::Invalid)?;
        let (contents, rest) = rest.split_at_checked(contents).ok_or(FsError::Invalid)?;
        let path = String::from_utf8_lossy(path);
        if *kind == 1 {
            fs.mkdir_p(home, &path)?;
        } else {
            fs.write_file(home, &path, contents)?;
        }
        data = rest;
    }
    Ok(())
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
        for sectors in 0..12 {
            let mut disk = new_disk(101);
            let mut saved = load(&mut disk, &mut Vfs::new()).unwrap();
            save(&mut disk, &files(&[("/home/a", "0")]), &mut saved).unwrap();
            save(&mut disk, &files(&[("/home/a", "1")]), &mut saved).unwrap();
            disk.1 = sectors;
            let new = files(&[("/home/a", "2"), ("/home/b", &"x".repeat(5000))]);
            let whole = save(&mut disk, &new, &mut saved).is_ok();
            let mut fs = Vfs::new();
            load(&mut disk, &mut fs).unwrap();
            assert_eq!(text(&fs, "/home/a").as_deref(), Some(if whole { "2" } else { "1" }), "{sectors} sectors");
        }
    }

    #[test]
    fn a_full_disk_keeps_the_last_copy() {
        let mut disk = new_disk(9);
        let mut saved = load(&mut disk, &mut Vfs::new()).unwrap();
        save(&mut disk, &files(&[("/home/a", "1")]), &mut saved).unwrap();
        let large = files(&[("/home/a", &"x".repeat(5000))]);
        assert!(matches!(save(&mut disk, &large, &mut saved), Err(DiskError::Full(_, 2048))));
        let mut fs = Vfs::new();
        load(&mut disk, &mut fs).unwrap();
        assert_eq!(text(&fs, "/home/a").as_deref(), Some("1"));
    }
}
