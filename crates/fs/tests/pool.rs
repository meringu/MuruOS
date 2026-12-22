//! Compares the file system with a simple one in memory, while disks fail in every way that they can.

use muru_crypto::seal::Work;
use muru_fs::{format, Disk, DiskError, Error, Kind, Node, Pool, ROOT_FOLDER, SECTOR, UNIT};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

const CACHE: usize = 1 << 20;

/// A disk whose power can fail. What was written since the last flush is lost then, or a random part of it.
#[derive(Clone)]
struct TestDisk(Rc<RefCell<Inner>>);

struct Inner {
    safe: Vec<u8>,
    now: Vec<u8>,
    /// Sectors that were written since the last flush
    fresh: Vec<u64>,
    /// How many more sectors can be written before the power fails
    left: usize,
    writes: usize,
}

impl TestDisk {
    fn new(units: usize) -> TestDisk {
        let data = vec![0; units * UNIT];
        TestDisk(Rc::new(RefCell::new(Inner {
            safe: data.clone(),
            now: data,
            fresh: vec![],
            left: usize::MAX,
            writes: 0,
        })))
    }
    /// The power is back. Each sector that wasn't flushed is there or not, as `kept` says.
    fn restart(&self, mut kept: impl FnMut() -> bool) {
        let d = &mut *self.0.borrow_mut();
        for &sector in &d.fresh {
            let at = sector as usize * SECTOR;
            if kept() {
                let new = d.now[at..at + SECTOR].to_vec();
                d.safe[at..at + SECTOR].copy_from_slice(&new);
            }
        }
        d.fresh.clear();
        d.now = d.safe.clone();
        d.left = usize::MAX;
    }
    fn copy(&self) -> TestDisk {
        let d = self.0.borrow();
        TestDisk(Rc::new(RefCell::new(Inner {
            safe: d.safe.clone(),
            now: d.now.clone(),
            fresh: d.fresh.clone(),
            left: d.left,
            writes: 0,
        })))
    }
}

impl Disk for TestDisk {
    fn sectors(&self) -> u64 {
        (self.0.borrow().now.len() / SECTOR) as u64
    }
    fn read(&mut self, sector: u64, data: &mut [u8]) -> Result<(), DiskError> {
        let at = sector as usize * SECTOR;
        data.copy_from_slice(&self.0.borrow().now[at..at + data.len()]);
        Ok(())
    }
    fn write(&mut self, sector: u64, data: &[u8]) -> Result<(), DiskError> {
        let d = &mut *self.0.borrow_mut();
        for (n, part) in data.chunks(SECTOR).enumerate() {
            if d.left == 0 {
                return Err(DiskError);
            }
            d.left -= 1;
            d.writes += 1;
            let at = (sector as usize + n) * SECTOR;
            d.now[at..at + SECTOR].copy_from_slice(part);
            d.fresh.push(sector + n as u64);
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<(), DiskError> {
        let d = &mut *self.0.borrow_mut();
        if d.left == 0 {
            return Err(DiskError);
        }
        for sector in std::mem::take(&mut d.fresh) {
            let at = sector as usize * SECTOR;
            let new = d.now[at..at + SECTOR].to_vec();
            d.safe[at..at + SECTOR].copy_from_slice(&new);
        }
        Ok(())
    }
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

fn new_pool(disks: &[&TestDisk]) -> Pool {
    format(disks.iter().map(|d| Box::new((*d).clone()) as _).collect(), [7; 16], 1, CACHE).unwrap()
}

fn open(disks: &[&TestDisk]) -> Result<Pool, Error> {
    Pool::open(disks.iter().map(|d| Box::new((*d).clone()) as _).collect(), 1, CACHE)
}

const PASSPHRASE: &[u8] = b"kia ora";
const WORK: Work = Work { kilobytes: 8, passes: 1 };

/// The file system that a test is about, which it uses without encryption and with it
fn files(pool: &mut Pool, sealed: bool) -> u64 {
    let name = if sealed { "safe" } else { "" };
    if sealed && pool.number(name) == Err(Error::NotFound) {
        pool.create_encrypted(name, PASSPHRASE, WORK).unwrap();
    }
    find_open(pool, name).unwrap()
}

/// Unlocks it if needed.
fn find_open(pool: &mut Pool, name: &str) -> Result<u64, Error> {
    if pool.find(name) == Err(Error::Locked) {
        let id = pool.number(name).unwrap();
        assert_eq!(pool.unlock(id, b"something else"), Err(Error::WrongPassphrase));
        assert_eq!(pool.find(name), Err(Error::Locked));
        pool.unlock(id, PASSPHRASE).unwrap();
    }
    pool.find(name)
}

/// All paths with their contents. Folders have none.
type State = BTreeMap<String, Option<Vec<u8>>>;

fn state(pool: &mut Pool, fs: u64) -> State {
    fn walk(pool: &mut Pool, folder: Node, path: &str, out: &mut State) {
        let mut from = 0;
        let mut count = 0;
        loop {
            // A few at a time, as programs do it
            let entries = pool.list_folder(folder, from, 3).unwrap();
            let Some(last) = entries.last() else { break };
            from = last.next;
            for e in entries {
                count += 1;
                let path = format!("{path}/{}", e.name);
                let node = Node { id: e.id, ..folder };
                assert_eq!(pool.lookup(folder, &e.name), Ok((node, e.kind)));
                if e.kind == Kind::Folder {
                    out.insert(path.clone(), None);
                    walk(pool, node, &path, out);
                } else {
                    let mut data = vec![1; pool.attributes(node).unwrap().size as usize];
                    assert_eq!(pool.read(node, 0, &mut data), Ok(data.len()));
                    out.insert(path, Some(data));
                }
            }
        }
        assert_eq!(pool.attributes(folder).unwrap().links, count, "{path}");
    }
    let mut out = State::new();
    walk(pool, Node { fs, id: ROOT_FOLDER }, "", &mut out);
    out
}

fn find(pool: &mut Pool, fs: u64, path: &str) -> Option<Node> {
    let mut at = Node { fs, id: ROOT_FOLDER };
    for name in path.split('/').filter(|p| !p.is_empty()) {
        at = pool.lookup(at, name).ok()?.0;
    }
    Some(at)
}

/// Makes a random change to both, which have to agree on whether it works.
fn change(pool: &mut Pool, fs: u64, model: &mut State, r: &mut Random) -> Result<(), Error> {
    let folders = ["", "/d", "/d/e", "/f"];
    let names = ["a", "b", "c", "d", "e", "f", "long name with spaces", "ā"];
    let parent = folders[r.below(4) as usize];
    let path = format!("{parent}/{}", names[r.below(8) as usize]);
    let name = path.rsplit('/').next().unwrap().to_string();
    let is_folder = |m: &State, p: &str| p.is_empty() || m.get(p) == Some(&None);
    let folder = match find(pool, fs, parent) {
        Some(folder) if is_folder(model, parent) => folder,
        other => {
            assert!(other.is_none() || !is_folder(model, parent), "{parent}");
            return Ok(());
        }
    };
    let empty = |m: &State, p: &str| !m.keys().any(|k| k.starts_with(&format!("{p}/")));
    let known = |e: Error, m: bool| -> Result<(), Error> {
        if matches!(e, Error::NoSpace | Error::Broken) {
            return Err(e);
        }
        assert!(!m, "{e:?}");
        Ok(())
    };
    match r.below(10) {
        0 | 1 => {
            let kind = if r.below(2) == 0 { Kind::Folder } else { Kind::File };
            match pool.make(folder, &name, kind, 0o644) {
                Ok(_) => {
                    let new = (kind == Kind::File).then(Vec::new);
                    assert!(model.insert(path, new).is_none());
                }
                Err(e) => known(e, !model.contains_key(&path))?,
            }
        }
        2 => {
            let folder_wanted = r.below(2) == 0;
            let fine = match model.get(&path) {
                Some(None) => folder_wanted && empty(model, &path),
                Some(Some(_)) => !folder_wanted,
                None => false,
            };
            match pool.remove(folder, &name, folder_wanted) {
                Ok(()) => {
                    assert!(fine, "{path}");
                    model.remove(&path);
                }
                Err(e) => known(e, fine)?,
            }
        }
        3 => {
            let to_parent = folders[r.below(4) as usize];
            let new = format!("{to_parent}/{}", names[r.below(8) as usize]);
            let Some(to) = find(pool, fs, to_parent) else { return Ok(()) };
            let new_name = new.rsplit('/').next().unwrap();
            let fine = match (model.get(&path), model.get(&new)) {
                (None, _) => false,
                _ if !is_folder(model, to_parent) => false,
                (Some(None), _) if format!("{new}/").starts_with(&format!("{path}/")) => path == new,
                (Some(None), Some(None)) => empty(model, &new),
                (Some(a), Some(b)) => a.is_some() == b.is_some(),
                _ => true,
            };
            match pool.rename(folder, &name, to, new_name) {
                Ok(()) => {
                    assert!(fine, "{path} to {new}");
                    if path != new {
                        let moved = |k: &String| *k == path || k.starts_with(&format!("{path}/"));
                        let all: Vec<String> = model.keys().filter(|k| moved(k)).cloned().collect();
                        for k in all {
                            let value = model.remove(&k).unwrap();
                            model.insert(format!("{new}{}", &k[path.len()..]), value);
                        }
                    }
                }
                Err(e) => known(e, fine)?,
            }
        }
        n => {
            let Some(node) = find(pool, fs, &path) else { return Ok(()) };
            let Some(Some(data)) = model.get_mut(&path) else {
                assert!(matches!(pool.write(node, 0, b"x"), Err(Error::IsFolder | Error::NoSpace | Error::Broken)));
                return Ok(());
            };
            if n == 4 {
                let size = r.below(200_000);
                match pool.set_size(node, size) {
                    Ok(()) => data.resize(size as usize, 0),
                    Err(e) => return Err(e),
                }
            } else {
                let at = if r.below(2) == 0 { data.len() } else { r.below(150_000) as usize };
                let len = [10, 900, 5000, 70_000][r.below(4) as usize];
                let new: Vec<u8> = match r.below(3) {
                    0 => vec![0; len],
                    1 => vec![b'x'; len],
                    _ => (0..len).map(|_| r.below(256) as u8).collect(),
                };
                pool.write(node, at as u64, &new)?;
                data.resize(data.len().max(at + len), 0);
                data[at..at + len].copy_from_slice(&new);
            }
        }
    }
    Ok(())
}

fn check(pool: &mut Pool) {
    let s = pool.scrub().unwrap();
    assert!(s.damaged == 0 && s.space_is_right, "{s:?}");
}

#[test]
fn random_changes() {
    [false, true].into_iter().for_each(random_changes_with);
}

fn random_changes_with(sealed: bool) {
    for seed in 0..8 {
        let mut r = Random(seed);
        let disk = TestDisk::new(3000);
        let mut pool = new_pool(&[&disk]);
        let mut fs = files(&mut pool, sealed);
        let mut model = State::new();
        for step in 0..1500 {
            change(&mut pool, fs, &mut model, &mut r).unwrap();
            if step % 50 == 0 {
                assert!(state(&mut pool, fs) == model, "seed {seed}, step {step}");
            }
            if r.below(40) == 0 {
                pool.commit().unwrap();
            }
            if r.below(200) == 0 {
                pool.commit().unwrap();
                pool = open(&[&disk]).unwrap();
                fs = files(&mut pool, sealed);
                assert!(state(&mut pool, fs) == model, "seed {seed}, step {step}");
                check(&mut pool);
            }
        }
    }
}

/// The power fails after every number of sectors that a commit writes. Then the disk has the state before the commit or
/// after it, whichever part of the last writes had arrived.
#[test]
fn power_failures() {
    [false, true].into_iter().for_each(power_failures_with);
}

fn power_failures_with(sealed: bool) {
    let mut r = Random(1);
    let disk = TestDisk::new(1500);
    let mut pool = new_pool(&[&disk]);
    let mut fs = files(&mut pool, sealed);
    let mut model = State::new();
    let (mut old, mut new) = (0, 0);
    for round in 0..25 {
        for _ in 0..60 {
            change(&mut pool, fs, &mut model, &mut r).unwrap();
        }
        pool.commit().unwrap();
        drop(pool);
        let before = model.clone();
        let changes = r.0;
        let mut left = 0;
        loop {
            // The same changes again, with the power on for a little longer
            r.0 = changes;
            let trial = disk.copy();
            let mut after = before.clone();
            let mut pool = open(&[&trial]).unwrap();
            let fs = files(&mut pool, sealed);
            for _ in 0..6 {
                change(&mut pool, fs, &mut after, &mut r).unwrap();
            }
            trial.0.borrow_mut().left = left;
            let whole = pool.commit().is_ok();
            drop(pool);
            let mut coin = Random(left as u64);
            trial.restart(|| coin.below(2) == 0);
            let mut pool = open(&[&trial]).unwrap();
            let fs = files(&mut pool, sealed);
            let now = state(&mut pool, fs);
            if whole {
                assert!(now == after, "round {round}, all written");
            } else {
                assert!(now == before || now == after, "round {round}, {left} sectors");
                if now == before {
                    old += 1
                } else {
                    new += 1
                }
            }
            if left % 7 == 0 || whole {
                check(&mut pool);
                // It can be used as if nothing had happened.
                let mut model = now.clone();
                change(&mut pool, fs, &mut model, &mut r).unwrap();
                pool.commit().unwrap();
                assert!(state(&mut pool, fs) == model);
            }
            if whole {
                break;
            }
            left += 1;
        }
        pool = open(&[&disk]).unwrap();
        fs = files(&mut pool, sealed);
    }
    assert!(old > 500 && new > 5, "{old} {new}");
}

#[test]
fn a_full_disk() {
    let mut r = Random(3);
    let disk = TestDisk::new(120);
    let mut pool = new_pool(&[&disk]);
    let mut fs = pool.find("").unwrap();
    let mut full = 0;
    for step in 0..4000 {
        let mut model = state(&mut pool, fs);
        match change(&mut pool, fs, &mut model, &mut r) {
            Ok(()) => assert!(state(&mut pool, fs) == model),
            Err(Error::NoSpace) => {
                full += 1;
                // There is always room to remove something.
                pool.commit().unwrap();
                let all = state(&mut pool, fs);
                if let Some((path, _)) =
                    all.iter().filter_map(|(p, d)| Some((p, d.as_ref()?.len()))).max_by_key(|x| x.1)
                {
                    let (parent, name) = path.rsplit_once('/').unwrap();
                    let folder = find(&mut pool, fs, parent).unwrap();
                    pool.remove(folder, name, false).unwrap();
                }
            }
            Err(e) => panic!("{e:?}"),
        }
        if step % 40 == 0 {
            pool.commit().unwrap();
            check(&mut pool);
            pool = open(&[&disk]).unwrap();
            fs = pool.find("").unwrap();
        }
    }
    assert!(full > 10, "{full}");
}

#[test]
fn snapshots_stay_as_they_were() {
    [false, true].into_iter().for_each(snapshots_stay_as_they_were_with);
}

fn snapshots_stay_as_they_were_with(sealed: bool) {
    for seed in 0..6 {
        let mut r = Random(seed);
        let disk = TestDisk::new(12_000);
        let mut pool = new_pool(&[&disk]);
        // Each file system with its state, and its snapshots with theirs
        type One = (String, State, Vec<(u64, State)>, Option<u64>);
        let mut all: Vec<One> = vec![(if sealed { "safe" } else { "" }.into(), State::new(), vec![], None)];
        files(&mut pool, sealed);
        for step in 0..500u64 {
            let i = r.below(all.len() as u64) as usize;
            let fs = find_open(&mut pool, &all[i].0).unwrap();
            for _ in 0..r.below(8) {
                change(&mut pool, fs, &mut all[i].1, &mut r).unwrap();
            }
            let origins: Vec<u64> = all.iter().filter_map(|o| o.3).collect();
            match r.below(12) {
                0..3 if all[i].2.len() < 6 => {
                    let id = pool.snapshot(fs, &format!("s{step}"), step).unwrap();
                    let now = all[i].1.clone();
                    all[i].2.push((id, now));
                }
                3 | 4 if !all[i].2.is_empty() => {
                    let n = r.below(all[i].2.len() as u64) as usize;
                    let id = all[i].2[n].0;
                    if origins.contains(&id) {
                        assert_eq!(pool.remove_snapshot(id), Err(Error::Busy));
                    } else {
                        pool.remove_snapshot(id).unwrap();
                        all[i].2.remove(n);
                    }
                }
                5 if !all[i].2.is_empty() => {
                    pool.go_back(fs).unwrap();
                    all[i].1 = all[i].2.last().unwrap().1.clone();
                }
                6 if all.len() < 4 && !all[i].2.is_empty() => {
                    let n = r.below(all[i].2.len() as u64) as usize;
                    let (id, state) = all[i].2[n].clone();
                    let name = format!("clone{step}");
                    pool.clone_snapshot(id, &name).unwrap();
                    all.push((name, state, vec![], Some(id)));
                }
                7 if i > 0 => {
                    if all[i].2.is_empty() {
                        pool.destroy(fs).unwrap();
                        all.remove(i);
                    } else {
                        assert_eq!(pool.destroy(fs), Err(Error::Busy));
                    }
                }
                8 => {
                    pool.commit().unwrap();
                    pool = open(&[&disk]).unwrap();
                }
                _ => {}
            }
            if step % 25 == 0 {
                for (name, now, snapshots, _) in &all {
                    let fs = find_open(&mut pool, name).unwrap();
                    assert!(state(&mut pool, fs) == *now, "seed {seed}, step {step}");
                    for (id, then) in snapshots {
                        pool.open_snapshot(*id).unwrap();
                        assert!(state(&mut pool, *id) == *then, "seed {seed}, step {step}");
                        assert_eq!(pool.write(Node { fs: *id, id: 9 }, 0, b"x"), Err(Error::ReadOnly));
                    }
                }
                check(&mut pool);
            }
        }
        // Without any snapshots and files, everything is free again.
        for (name, _, snapshots, _) in all.iter().rev() {
            let fs = find_open(&mut pool, name).unwrap();
            for (id, _) in snapshots {
                pool.remove_snapshot(*id).unwrap();
            }
            if name.starts_with("clone") {
                pool.destroy(fs).unwrap();
            }
        }
        let fs = files(&mut pool, sealed);
        while let Some(e) = pool.list_folder(Node { fs, id: ROOT_FOLDER }, 0, 1).unwrap().pop() {
            remove_all(&mut pool, Node { fs, id: ROOT_FOLDER }, &e.name);
        }
        pool.commit().unwrap();
        check(&mut pool);
        assert_eq!(pool.scrub().unwrap().blocks, 2 + sealed as u64, "the table, and the root folders");
    }
}

fn remove_all(pool: &mut Pool, folder: Node, name: &str) {
    let (node, kind) = pool.lookup(folder, name).unwrap();
    if kind == Kind::Folder {
        while let Some(e) = pool.list_folder(node, 0, 1).unwrap().pop() {
            remove_all(pool, node, &e.name);
        }
    }
    pool.remove(folder, name, kind == Kind::Folder).unwrap();
}

#[test]
fn a_scrub_while_files_change() {
    [false, true].into_iter().for_each(a_scrub_while_files_change_with);
}

fn a_scrub_while_files_change_with(sealed: bool) {
    let mut r = Random(9);
    let (a, b) = (TestDisk::new(4000), TestDisk::new(4000));
    let mut pool = new_pool(&[&a, &b]);
    let fs = files(&mut pool, sealed);
    let mut model = State::new();
    (0..60).for_each(|_| change(&mut pool, fs, &mut model, &mut r).unwrap());
    let mut big = vec![0; 2_000_000];
    big.iter_mut().for_each(|b| *b = r.below(256) as u8);
    let file = pool.make(Node { fs, id: ROOT_FOLDER }, "big", Kind::File, 0o644).unwrap();
    pool.write(file, 0, &big).unwrap();
    let mut repaired = 0;
    for round in 0..12 {
        pool.snapshot(fs, &format!("{round}"), round + 1).unwrap();
        let mut scrub = pool.start_scrub().unwrap();
        assert_eq!(pool.start_scrub().err(), Some(Error::Busy));
        let mut steps = 0;
        while !scrub.is_done() {
            for _ in 0..r.below(4) {
                change(&mut pool, fs, &mut model, &mut r).unwrap();
            }
            let (at, new) = (r.below(1_900_000) as usize, [r.below(256) as u8; 20_000]);
            pool.write(file, at as u64, &new).unwrap();
            big[at..at + new.len()].copy_from_slice(&new);
            if r.below(3) == 0 {
                pool.commit().unwrap();
            }
            // Rubbish on one of the disks, also in blocks that are read later
            for _ in 0..10 {
                let at = (700 + r.below(3200)) as usize * UNIT;
                a.0.borrow_mut().now[at] ^= 0x40;
                a.0.borrow_mut().safe[at] ^= 0x40;
            }
            pool.scrub_on(&mut scrub, 100_000).unwrap();
            steps += 1;
        }
        let found = scrub.found();
        assert!(steps > 5 && found.damaged == 0 && found.space_is_right, "{steps} steps, {found:?}");
        repaired += found.repaired;
        drop(scrub);
        let mut all = state(&mut pool, fs);
        assert!(all.remove("/big") == Some(Some(big.clone())) && all == model);
        check(&mut pool);
        if round >= 2 {
            let old = pool.snapshots(fs).unwrap()[0].id;
            pool.remove_snapshot(old).unwrap();
        }
    }
    assert!(repaired > 20, "{repaired}");
}

#[test]
fn a_scrub_makes_room() {
    let disk = TestDisk::new(1000);
    let mut pool = new_pool(&[&disk]);
    let fs = files(&mut pool, false);
    let mut r = Random(3);
    let file = pool.make(Node { fs, id: ROOT_FOLDER }, "x", Kind::File, 0o644).unwrap();
    let mut scrub = pool.start_scrub().unwrap();
    // The same place in the file again and again needs more than the disk has, if nothing is used twice.
    for _ in 0..60 {
        let data: Vec<u8> = (0..200_000).map(|_| r.below(256) as u8).collect();
        pool.write(file, 0, &data).unwrap();
        pool.commit().unwrap();
    }
    assert_eq!(pool.scrub_on(&mut scrub, 1), Err(Error::NoSpace));
    check(&mut pool);
}

#[test]
fn two_disks_repair_each_other() {
    [false, true].into_iter().for_each(two_disks_repair_each_other_with);
}

fn two_disks_repair_each_other_with(sealed: bool) {
    let mut r = Random(5);
    let (a, b) = (TestDisk::new(2000), TestDisk::new(2100));
    let mut pool = new_pool(&[&a, &b]);
    let mut fs = files(&mut pool, sealed);
    let mut model = State::new();
    for round in 0..30 {
        for _ in 0..40 {
            change(&mut pool, fs, &mut model, &mut r).unwrap();
        }
        pool.commit().unwrap();
        drop(pool);
        // Rubbish in random places, on one of the disks
        let bad = if round % 2 == 0 { &a } else { &b };
        for _ in 0..200 {
            let at = (20 + r.below(1900)) as usize * UNIT + r.below(4000) as usize;
            bad.0.borrow_mut().now[at] ^= 0x40;
            bad.0.borrow_mut().safe[at] ^= 0x40;
        }
        pool = open(&[&a, &b]).unwrap();
        fs = files(&mut pool, sealed);
        assert!(state(&mut pool, fs) == model);
        check(&mut pool);
        let again = pool.scrub().unwrap();
        assert_eq!((again.repaired, again.damaged), (0, 0));
    }
    assert!(pool.repaired() > 0);
}

#[test]
fn a_disk_that_was_away_catches_up() {
    [false, true].into_iter().for_each(a_disk_that_was_away_catches_up_with);
}

fn a_disk_that_was_away_catches_up_with(sealed: bool) {
    let mut r = Random(6);
    let (a, b) = (TestDisk::new(2000), TestDisk::new(2000));
    let mut pool = new_pool(&[&a, &b]);
    let mut model = State::new();
    for round in 0..20 {
        let fs = files(&mut pool, sealed);
        for _ in 0..50 {
            change(&mut pool, fs, &mut model, &mut r).unwrap();
        }
        // One of them stops in the middle of something. The other goes on alone.
        let (gone, stays) = if round % 2 == 0 { (&a, &b) } else { (&b, &a) };
        gone.0.borrow_mut().left = r.below(300) as usize;
        for _ in 0..5 {
            for _ in 0..20 {
                change(&mut pool, fs, &mut model, &mut r).unwrap();
            }
            pool.commit().unwrap();
        }
        drop(pool);
        gone.restart(|| r.below(2) == 0);
        gone.0.borrow_mut().writes = 0;
        pool = open(&[&a, &b]).unwrap();
        drop(pool);
        // Now it has everything on its own.
        let mut alone = open(&[gone]).unwrap();
        let fs = files(&mut alone, sealed);
        assert!(state(&mut alone, fs) == model, "round {round}");
        check(&mut alone);
        drop(alone);
        let _ = stays;
        pool = open(&[&a, &b]).unwrap();
    }
}

#[test]
fn files_without_a_name() {
    [false, true].into_iter().for_each(files_without_a_name_with);
}

fn files_without_a_name_with(sealed: bool) {
    let disk = TestDisk::new(500);
    let mut pool = new_pool(&[&disk]);
    let fs = files(&mut pool, sealed);
    let root = Node { fs, id: ROOT_FOLDER };
    let free = pool.size().1;
    let file = pool.make(root, "a", Kind::File, 0o600).unwrap();
    pool.write(file, 0, &[1; 100_000]).unwrap();
    pool.hold(file).unwrap();
    pool.add_name(file, root, "b").unwrap();
    pool.remove(root, "a", false).unwrap();
    pool.remove(root, "b", false).unwrap();
    pool.commit().unwrap();
    let mut data = [0; 10];
    assert_eq!((pool.read(file, 99_995, &mut data), data), (Ok(5), [1, 1, 1, 1, 1, 0, 0, 0, 0, 0]));
    // The power fails before it is closed.
    drop(pool);
    let mut pool = open(&[&disk]).unwrap();
    let fs = files(&mut pool, sealed);
    assert_eq!(pool.attributes(Node { fs, id: file.id }), Err(Error::NotFound));
    pool.commit().unwrap();
    check(&mut pool);
    assert_eq!(pool.size().1, free);
    let link = pool.make_link(Node { fs, id: ROOT_FOLDER }, "link", "../some/where").unwrap();
    assert_eq!(pool.read_link(link).unwrap(), "../some/where");
}

#[test]
fn quotas_and_sizes() {
    let disk = TestDisk::new(4000);
    let mut pool = new_pool(&[&disk]);
    let fs = pool.create("small").unwrap();
    pool.set_quota(fs, 400_000).unwrap();
    let mut r = Random(1);
    let noise: Vec<u8> = (0..200_000).map(|_| r.below(256) as u8).collect();
    let root = Node { fs, id: ROOT_FOLDER };
    let a = pool.make(root, "a", Kind::File, 0).unwrap();
    pool.write(a, 0, &noise).unwrap();
    let b = pool.make(root, "b", Kind::File, 0).unwrap();
    assert_eq!(pool.write(b, 0, &noise), Err(Error::OverQuota));
    pool.remove(root, "a", false).unwrap();
    pool.write(b, 0, &noise).unwrap();
    // Text takes less room than it has bytes, and zeros take none.
    let c = pool.create("text").unwrap();
    let file = pool.make(Node { fs: c, id: ROOT_FOLDER }, "a", Kind::File, 0).unwrap();
    pool.write(file, 0, "Kia ora, world! ".repeat(100_000).as_bytes()).unwrap();
    pool.set_size(file, 1 << 40).unwrap();
    pool.commit().unwrap();
    let used = pool.file_systems().unwrap().into_iter().find(|f| f.0 == "text").unwrap().2;
    assert!(used < 200_000, "{used}");
    assert_eq!(pool.make(Node { fs: c, id: ROOT_FOLDER }, "a/b", Kind::File, 0), Err(Error::Invalid));
}

/// After `sync`, everything up to then is there, in the state after one of the changes.
#[test]
fn power_failures_after_sync() {
    [false, true].into_iter().for_each(power_failures_after_sync_with);
}

fn power_failures_after_sync_with(sealed: bool) {
    let mut r = Random(9);
    let disk = TestDisk::new(3000);
    let mut pool = new_pool(&[&disk]);
    let mut fs = files(&mut pool, sealed);
    let mut model = State::new();
    let mut from_log = 0;
    for round in 0..400 {
        // A few changes that are safe, and some that may be
        let mut states = vec![model.clone()];
        disk.0.borrow_mut().left = if round % 3 == 0 { usize::MAX } else { r.below(400) as usize };
        let commit = pool.last_commit();
        let mut held = None;
        for _ in 0..r.below(30) {
            // Programs have files open while their names go.
            if let Some(node) = find(&mut pool, fs, "/a").filter(|_| held.is_none() && r.below(4) == 0) {
                pool.hold(node).unwrap();
                held = Some(node);
            }
            if change(&mut pool, fs, &mut model, &mut r).is_err() {
                break;
            }
            states.push(model.clone());
            if r.below(3) == 0 {
                if pool.sync().is_err() {
                    break;
                }
                states.drain(..states.len() - 1);
            }
        }
        from_log += (pool.last_commit() == commit) as u32;
        drop(pool);
        disk.restart(|| r.below(2) == 0);
        pool = open(&[&disk]).unwrap();
        fs = files(&mut pool, sealed);
        model = state(&mut pool, fs);
        assert!(states.contains(&model), "round {round}");
        check(&mut pool);
    }
    assert!(from_log > 100, "{from_log}");
}

/// Everything in a stream, in pieces of random sizes
fn send_all(from: &mut Pool, base: Option<u64>, to: u64) -> Vec<u8> {
    let mut sender = from.send(base, to).unwrap();
    let mut out = vec![];
    while let Some(part) = sender.next(from).unwrap() {
        out.extend(part);
    }
    out
}

fn receive_all(pool: &mut Pool, name: &str, stream: &[u8], r: &mut Random) -> Result<u64, Error> {
    let mut receiver = pool.receive(name)?;
    let mut rest = stream;
    while !rest.is_empty() {
        let n = (1 + r.below(50_000) as usize).min(rest.len());
        receiver.push(pool, &rest[..n])?;
        rest = &rest[n..];
    }
    receiver.finish(pool)
}

#[test]
fn copies_in_another_pool() {
    [false, true].into_iter().for_each(copies_in_another_pool_with);
}

fn copies_in_another_pool_with(sealed: bool) {
    for seed in 0..6 {
        let mut r = Random(seed);
        let (a, b) = (TestDisk::new(8000), TestDisk::new(9000));
        let (mut one, mut two) = (new_pool(&[&a]), new_pool(&[&b]));
        let fs = files(&mut one, sealed);
        let mut model = State::new();
        let mut sent: Vec<(u64, u64, State)> = vec![];
        for round in 0..40 {
            for _ in 0..r.below(60) {
                change(&mut one, fs, &mut model, &mut r).unwrap();
            }
            let snapshot = one.snapshot(fs, &format!("s{round}"), 1000 + round).unwrap();
            let last = sent.last().map(|s| s.0);
            let stream = send_all(&mut one, last, snapshot);
            // Cut off, or with a wrong bit: nothing changes.
            for cut in [true, false] {
                let mut bad = stream.clone();
                let at = r.below(bad.len() as u64) as usize;
                if cut {
                    bad.truncate(at)
                } else {
                    bad[at] ^= 1 << r.below(8)
                }
                assert!(receive_all(&mut two, "copy", &bad, &mut r).is_err());
                if r.below(3) == 0 {
                    two = open(&[&b]).unwrap();
                }
                match (find_open(&mut two, "copy"), sent.last()) {
                    (Ok(copy), Some(s)) => assert!(state(&mut two, copy) == s.2),
                    (found, _) => assert_eq!(found, Err(Error::NotFound)),
                }
            }
            let received = receive_all(&mut two, "copy", &stream, &mut r).unwrap();
            assert_eq!(receive_all(&mut two, "copy", &stream, &mut r), Err(Error::Exists));
            sent.push((snapshot, received, model.clone()));
            let copy = find_open(&mut two, "copy").unwrap();
            assert!(state(&mut two, copy) == model, "seed {seed}, round {round}");
            let root = Node { fs: copy, id: ROOT_FOLDER };
            assert_eq!(two.make(root, "new", Kind::File, 0), Err(Error::ReadOnly));
            // Older ones can go on both sides, but not the last.
            if sent.len() > 3 {
                let (old, theirs, _) = sent.remove(r.below(3) as usize);
                one.remove_snapshot(old).unwrap();
                two.remove_snapshot(theirs).unwrap();
            }
            for (_, id, then) in &sent {
                two.open_snapshot(*id).unwrap();
                assert!(state(&mut two, *id) == *then);
            }
            check(&mut two);
            assert_eq!(two.file_systems().unwrap().len(), 2);
        }
        // Without changes, there is next to nothing to send.
        let snapshot = one.snapshot(fs, "same", 1).unwrap();
        let stream = send_all(&mut one, sent.last().map(|s| s.0), snapshot);
        assert!(stream.len() < 400, "{}", stream.len());
        // Once it can be changed, it takes no more streams.
        let copy = find_open(&mut two, "copy").unwrap();
        two.set_copy(copy, false).unwrap();
        two.make(Node { fs: copy, id: ROOT_FOLDER }, "new", Kind::File, 0).unwrap();
        assert_eq!(receive_all(&mut two, "copy", &stream, &mut r), Err(Error::Different));
        check(&mut one);
    }
}

#[test]
fn a_new_disk_for_a_mirror() {
    [false, true].into_iter().for_each(a_new_disk_for_a_mirror_with);
}

fn a_new_disk_for_a_mirror_with(sealed: bool) {
    let mut r = Random(8);
    let (a, b) = (TestDisk::new(2000), TestDisk::new(2500));
    let mut pool = new_pool(&[&a]);
    let mut model = State::new();
    let fs = files(&mut pool, sealed);
    for _ in 0..300 {
        change(&mut pool, fs, &mut model, &mut r).unwrap();
    }
    pool.commit().unwrap();
    assert!(!muru_fs::is_in_pool(&mut b.clone()) && muru_fs::is_in_pool(&mut a.clone()));
    assert_eq!(pool.attach(Box::new(TestDisk::new(1000))), Err(Error::NoSpace));
    pool.attach(Box::new(b.clone())).unwrap();
    assert_eq!(pool.disks(), [true, true]);
    for _ in 0..100 {
        change(&mut pool, fs, &mut model, &mut r).unwrap();
    }
    pool.commit().unwrap();
    drop(pool);
    let mut pool = open(&[&b]).unwrap();
    let fs = files(&mut pool, sealed);
    assert!(state(&mut pool, fs) == model);
    check(&mut pool);
}

/// Nothing of the files is on the disk, or in a stream, and nothing can be changed there without being noticed.
#[test]
fn encrypted_files() {
    let (a, b) = (TestDisk::new(1000), TestDisk::new(1000));
    let mut pool = new_pool(&[&a]);
    let has = |data: &[u8], text: &[u8]| data.windows(text.len()).any(|w| w == text);
    let disk = |d: &TestDisk, text: &[u8]| has(&d.0.borrow().now, text);
    let text = b"This is a secret. ".repeat(2000);
    let secret = b"a secret.";
    let write = |pool: &mut Pool, fs: u64| {
        let root = Node { fs, id: ROOT_FOLDER };
        for (name, data) in [("small name", &text[..100]), ("large name", &text[..])] {
            let node = pool.make(root, name, Kind::File, 0o600).unwrap();
            pool.write(node, 0, data).unwrap();
        }
    };

    // A file system that has files already
    let old = pool.create("home").unwrap();
    write(&mut pool, old);
    pool.sync().unwrap();
    assert!(disk(&a, secret) && disk(&a, b"small name"));
    let before = state(&mut pool, old);
    pool.set_quota(old, 2 << 20).unwrap();
    let home = pool.encrypt(old, PASSPHRASE, WORK).unwrap();
    assert_eq!((pool.find("home"), pool.limits(home)), (Ok(home), Ok((2 << 20, false))));
    assert!(state(&mut pool, home) == before);
    assert_eq!((pool.encryption(home), pool.encryption(old)), (Ok(Some(false)), Err(Error::NotFound)));
    check(&mut pool);

    // The log, the blocks, and a stream
    let mut pool = new_pool(&[&a]);
    a.0.borrow_mut().now.fill(0);
    a.0.borrow_mut().safe.fill(0);
    pool = {
        drop(pool);
        new_pool(&[&a])
    };
    let fs = files(&mut pool, true);
    write(&mut pool, fs);
    pool.sync().unwrap();
    assert!(!disk(&a, secret) && !disk(&a, b" name"));
    drop(pool);
    a.restart(|| false);
    let mut pool = open(&[&a]).unwrap();
    assert_eq!(pool.find("safe"), Err(Error::Locked));
    // A second start before anybody unlocks it
    drop(pool);
    pool = open(&[&a]).unwrap();
    let fs = files(&mut pool, true);
    assert!(state(&mut pool, fs) == before);
    assert!(!disk(&a, secret) && !disk(&a, b" name"));
    let snapshot = pool.snapshot(fs, "one", 1).unwrap();
    pool.lock(fs).unwrap();
    assert_eq!(pool.snapshot(fs, "two", 2), Err(Error::Locked));
    let stream = send_all(&mut pool, None, snapshot);
    assert!(!has(&stream, secret) && !has(&stream, b" name"));

    // Another passphrase, which the copy gets too
    assert_eq!(pool.set_passphrase(fs, b"no", b"new", WORK), Err(Error::WrongPassphrase));
    pool.set_passphrase(fs, PASSPHRASE, b"new", WORK).unwrap();
    assert_eq!(pool.find("safe"), Err(Error::Locked));
    assert_eq!(pool.unlock(fs, PASSPHRASE), Err(Error::WrongPassphrase));
    let mut two = new_pool(&[&b]);
    receive_all(&mut two, "copy", &stream, &mut Random(1)).unwrap();
    let copy = find_open(&mut two, "copy").unwrap();
    assert!(state(&mut two, copy) == before);
    pool.unlock(fs, b"new").unwrap();
    assert_eq!(pool.find("safe"), Ok(fs));
    let file = pool.make(Node { fs, id: ROOT_FOLDER }, "more", Kind::File, 0o600).unwrap();
    pool.write(file, 0, b"more").unwrap();
    let next = pool.snapshot(fs, "two", 2).unwrap();
    let after = state(&mut pool, fs);
    let changes = send_all(&mut pool, Some(snapshot), next);
    assert!(changes.len() < 10_000, "{}", changes.len());
    receive_all(&mut two, "copy", &changes, &mut Random(1)).unwrap();
    two.lock(copy).unwrap();
    assert_eq!(two.unlock(copy, PASSPHRASE), Err(Error::WrongPassphrase));
    two.unlock(copy, b"new").unwrap();
    let copy = two.find("copy").unwrap();
    assert!(state(&mut two, copy) == after);

    // It can go without the passphrase, and its key goes too.
    pool.lock(fs).unwrap();
    for id in [snapshot, next] {
        pool.remove_snapshot(id).unwrap();
    }
    pool.destroy(fs).unwrap();
    check(&mut pool);
}
