//! Encrypted file systems
//!
//! Every block of such a file system is encrypted with a random key. The table of the pool has that key, encrypted with
//! one that is made from a passphrase, so changing the passphrase writes only that. Names of file systems and snapshots,
//! their sizes, and which blocks belong together can be seen without the key, but nothing about files.

use crate::bytes::{Reader, Writer};
use crate::files::{contents, is_contents, Contents};
use crate::pool::{check_name, FileSystem, Pool, KEY, LOOSE, PENDING};
use crate::store::Ptr;
use crate::tree::Key;
use crate::{Error, Result};
use alloc::string::String;
use alloc::vec::Vec;
use muru_crypto::random;
use muru_crypto::seal::{self, Seal, Work};

/// The key of file systems, as it is on the disk
pub(crate) struct Locker {
    /// The same in all copies in other pools, also with another passphrase
    pub mark: [u8; 16],
    salt: [u8; 16],
    work: Work,
    seal: Seal,
    key: [u8; 32],
}

impl Locker {
    fn new(mark: [u8; 16], mut key: [u8; 32], passphrase: &[u8], work: Work) -> Result<Locker> {
        let salt = random::bytes();
        let outer = seal::from_passphrase(passphrase, &salt, work).ok_or(Error::Invalid)?;
        let seal = outer.seal(&mark, &mut key);
        Ok(Locker { mark, salt, work, seal, key })
    }

    fn open(&self, passphrase: &[u8]) -> Result<[u8; 32]> {
        let outer = seal::from_passphrase(passphrase, &self.salt, self.work).ok_or(Error::Invalid)?;
        let mut key = self.key;
        outer.open(&self.seal, &self.mark, &mut key).then_some(key).ok_or(Error::WrongPassphrase)
    }

    pub fn write(&self) -> Vec<u8> {
        let mut out = [self.mark, self.salt].concat();
        out.u32(self.work.kilobytes);
        out.u32(self.work.passes);
        out.extend_from_slice(&self.seal.nonce);
        out.extend_from_slice(&self.seal.tag);
        out.extend_from_slice(&self.key);
        out
    }

    pub fn read(data: &[u8]) -> Result<Locker> {
        let mut r = Reader(data);
        Ok(Locker {
            mark: array(&mut r)?,
            salt: array(&mut r)?,
            // A stream from someone else could ask for more work than any computer can do.
            work: Work { kilobytes: r.u32()?.min(1 << 20), passes: r.u32()?.min(100) },
            seal: Seal { nonce: array(&mut r)?, tag: array(&mut r)? },
            key: array(&mut r)?,
        })
    }
}

fn array<const N: usize>(r: &mut Reader) -> Result<[u8; N]> {
    Ok(r.take(N)?.try_into().expect("it has this length"))
}

/// What part of the log belongs to: the file system, and the commit that it comes after
fn origin(fs: u64, commit: u64) -> [u8; 16] {
    let mut out = [0; 16];
    out[..8].copy_from_slice(&fs.to_le_bytes());
    out[8..].copy_from_slice(&commit.to_le_bytes());
    out
}

impl Pool {
    pub(crate) fn is_locked(&self, key: u32) -> bool {
        key != 0 && !self.store.keys.contains_key(&key)
    }

    pub(crate) fn locker(&mut self, key: u32) -> Result<Locker> {
        let value = self.table.get(&mut self.store, &Key::new(key as u64, KEY, 0))?;
        Locker::read(&value.ok_or(Error::NotFound)?)
    }

    pub(crate) fn put_locker(&mut self, key: u32, locker: &Locker) -> Result<()> {
        self.table.put(&mut self.store, Key::new(key as u64, KEY, 0), locker.write())
    }

    /// A number for a new key
    pub(crate) fn key_id(&mut self) -> Result<u32> {
        u32::try_from(self.id()).map_err(|_| Error::NoSpace)
    }

    /// Makes an encrypted file system, which can be used until it is locked or the pool is opened again.
    pub fn create_encrypted(&mut self, name: &str, passphrase: &[u8], work: Work) -> Result<u64> {
        check_name(name)?;
        let key = self.new_key(passphrase, work)?;
        self.create_with(name, key).inspect_err(|_| _ = self.remove_unused_key(key))
    }

    fn new_key(&mut self, passphrase: &[u8], work: Work) -> Result<u32> {
        let secret = random::bytes();
        let locker = Locker::new(random::bytes(), secret, passphrase, work)?;
        let key = self.key_id()?;
        self.put_locker(key, &locker)?;
        self.store.keys.insert(key, seal::Key::new(&secret));
        Ok(key)
    }

    /// `None` if a file system isn't encrypted, otherwise whether it is locked
    pub fn encryption(&mut self, id: u64) -> Result<Option<bool>> {
        let key = self.info(id)?.0.key;
        Ok((key != 0).then(|| self.is_locked(key)))
    }

    /// Makes an encrypted file system usable, and its clones, which have the same key.
    pub fn unlock(&mut self, id: u64, passphrase: &[u8]) -> Result<()> {
        let key = self.info(id)?.0.key;
        if !self.is_locked(key) {
            return Ok(());
        }
        let known = seal::Key::new(&self.locker(key)?.open(passphrase)?);
        // What was done before a power failure, and couldn't be done again without the key
        let mut waiting = Vec::new();
        for (fs, info) in self.list()? {
            if info.key != key {
                continue;
            }
            let all: Vec<u8> = self.items(fs, PENDING)?.into_iter().flat_map(|(_, v)| v).collect();
            let mut r = Reader(&all);
            while !r.0.is_empty() {
                let (commit, seal) = (r.u64()?, Seal { nonce: array(&mut r)?, tag: array(&mut r)? });
                let len = r.u32()? as usize;
                let mut data = r.take(len)?.to_vec();
                if !known.open(&seal, &origin(fs, commit), &mut data) {
                    return Err(Error::Damaged);
                }
                waiting.push((fs, data));
            }
        }
        self.store.keys.insert(key, known);
        self.in_use.retain(|_, fs| fs.info.key != key);
        if waiting.is_empty() {
            return Ok(());
        }
        let data: Vec<u8> = waiting.iter().flat_map(|(_, d)| d.iter().copied()).collect();
        let result = self.do_all_again(&data);
        for (fs, _) in &waiting {
            // It is put together again from what is on the disk.
            if result.is_err() {
                self.in_use.remove(fs);
            } else {
                self.remove_items(*fs, PENDING)?;
            }
        }
        if result.is_err() {
            self.store.lock(key);
            return result;
        }
        self.commit_always()?;
        waiting.iter().for_each(|(fs, _)| _ = self.in_use.remove(fs));
        Ok(())
    }

    /// Forgets the key of a file system, and stops using it and its clones.
    pub fn lock(&mut self, id: u64) -> Result<()> {
        let key = self.info(id)?.0.key;
        if key == 0 {
            return Err(Error::Invalid);
        }
        let users: Vec<u64> = self.in_use.iter().filter(|(_, fs)| fs.info.key == key).map(|(id, _)| *id).collect();
        if users.iter().any(|id| !self.in_use[id].open.is_empty()) {
            return Err(Error::Busy);
        }
        // The log has changes for it that need the key.
        self.commit()?;
        users.iter().for_each(|id| _ = self.in_use.remove(id));
        self.store.lock(key);
        Ok(())
    }

    /// Replaces the passphrase. Copies in other pools keep theirs until they receive the next snapshot.
    pub fn set_passphrase(&mut self, id: u64, old: &[u8], new: &[u8], work: Work) -> Result<()> {
        let key = self.info(id)?.0.key;
        if key == 0 {
            return Err(Error::Invalid);
        }
        let locker = self.locker(key)?;
        self.put_locker(key, &Locker::new(locker.mark, locker.open(old)?, new, work)?)?;
        self.commit_always()
    }

    /// Encrypts a file system by copying all of it, after which its number is another one. It can't have snapshots, since
    /// those would still have the files without encryption.
    pub fn encrypt(&mut self, id: u64, passphrase: &[u8], work: Work) -> Result<u64> {
        let (info, _) = self.info(id)?;
        if info.key != 0 {
            return Err(Error::Exists);
        }
        if info.latest != 0 || info.origin != 0 || self.in_use.get(&id).is_some_and(|fs| !fs.open.is_empty()) {
            return Err(Error::Busy);
        }
        self.commit()?;
        let name = alloc::format!("\0encrypt {}", info.name);
        if let Some((old, _)) = self.list()?.into_iter().find(|(_, info)| info.name == name) {
            self.remove_file_system(old)?;
        }
        let key = self.new_key(passphrase, work)?;
        let new = self.create_with(&name, key)?;
        self.copy_all(id, new).inspect_err(|_| _ = self.remove_file_system(new))?;
        let (mut old_info, _) = self.info(id)?;
        let (mut new_info, _) = self.info(new)?;
        new_info.quota = old_info.quota;
        // Both change their names in the same commit.
        core::mem::swap(&mut old_info.name, &mut new_info.name);
        self.put_info(id, &old_info)?;
        self.put_info(new, &new_info)?;
        self.in_use.remove(&id);
        self.in_use.remove(&new);
        self.commit()?;
        self.remove_file_system(id)?;
        Ok(new)
    }

    fn copy_all(&mut self, from: u64, to: u64) -> Result<()> {
        let (info, _) = self.info(from)?;
        let tree = crate::tree::Tree::new(info.root, info.key);
        let mut next = Some(Key::new(0, 0, 0));
        while let Some((key, value)) = next.map_or(Ok(None), |key| tree.after(&mut self.store, &key))? {
            next = key.next();
            match if is_contents(&key) { contents(&value)? } else { Contents::Here(&value) } {
                Contents::Here(_) if is_contents(&key) => {
                    self.change_copy(to, key, Some(Contents::Here(&value)), &[])?;
                }
                Contents::Here(value) => self.change_copy(to, key, Some(Contents::Here(value)), &[])?,
                Contents::At(blocks) => {
                    let mut data = Vec::new();
                    for block in blocks {
                        data.extend_from_slice(&self.store.read(&block)?);
                    }
                    self.change_copy(to, key, Some(Contents::At(Vec::new())), &data)?;
                }
            }
        }
        self.in_use.get_mut(&to).ok_or(Error::NotFound)?.info.next_node = info.next_node;
        self.commit()
    }

    /// Removes a key that no file system has any more. What was encrypted with it can't be read after that.
    pub(crate) fn remove_unused_key(&mut self, key: u32) -> Result<()> {
        if key != 0 && !self.list()?.iter().any(|(_, info)| info.key == key) {
            self.table.remove(&mut self.store, &Key::new(key as u64, KEY, 0))?;
            self.store.lock(key);
        }
        Ok(())
    }

    /// Everything of one kind that belongs to a number, and removing it
    fn items(&mut self, id: u64, kind: u8) -> Result<Vec<(u64, Vec<u8>)>> {
        let (mut out, mut at) = (Vec::new(), 0);
        while let Some((key, value)) = self.table.after(&mut self.store, &Key::new(id, kind, at))? {
            if (key.id, key.kind) != (id, kind) {
                break;
            }
            at = key.at + 1;
            out.push((key.at, value));
        }
        Ok(out)
    }

    fn remove_items(&mut self, id: u64, kind: u8) -> Result<()> {
        for (at, _) in self.items(id, kind)? {
            self.table.remove(&mut self.store, &Key::new(id, kind, at))?;
        }
        Ok(())
    }

    pub(crate) fn remove_pending(&mut self, id: u64) -> Result<()> {
        self.remove_items(id, PENDING)
    }

    /// Blocks that were received for a copy, but don't belong to it yet
    pub(crate) fn loose(&mut self, id: u64) -> Result<Vec<Ptr>> {
        self.items(id, LOOSE)?.iter().map(|(_, value)| Ptr::read(&mut Reader(value))).collect()
    }

    pub(crate) fn remove_loose(&mut self, id: u64) -> Result<()> {
        self.remove_items(id, LOOSE)
    }

    /// Writes a block of a stream as it is.
    pub(crate) fn add_loose(&mut self, id: u64, n: u64, ptr: &mut Ptr, text: &[u8], inner: &[Ptr]) -> Result<()> {
        self.reserve(id, ptr.units as u64 + 1, false)?;
        self.store.write_copy(ptr, text, inner)?;
        let mut value = Vec::new();
        ptr.write(&mut value);
        self.table.put(&mut self.store, Key::new(id, LOOSE, n), value)
    }

    /// Puts a tree in place whose blocks were all received. `dead` are those that it doesn't have any more.
    pub(crate) fn adopt(&mut self, id: u64, root: Ptr, dead: Vec<Ptr>) -> Result<()> {
        let new: u64 = self.loose(id)?.iter().map(|p| p.units as u64).sum();
        self.remove_loose(id)?;
        let fs = self.in_use.get_mut(&id).ok_or(Error::NotFound)?;
        fs.info.root = Some(root);
        fs.info.units += new;
        *fs = FileSystem::new(fs.info.clone(), fs.read_only);
        fs.tree.dead = dead;
        fs.changed = true;
        self.commit()
    }

    /// A part of the log for one file system, encrypted if that is
    pub(crate) fn seal_log(&mut self, fs: u64, mut data: Vec<u8>, out: &mut Vec<u8>) -> Result<()> {
        let key = self.info(fs)?.0.key;
        if key == 0 {
            out.extend_from_slice(&data);
            return Ok(());
        }
        let commit = self.store.commit;
        let seal = self.store.keys.get(&key).ok_or(Error::Locked)?.seal(&origin(fs, commit), &mut data);
        out.u8(crate::log::SEALED);
        out.u64(fs);
        out.u64(commit);
        out.extend_from_slice(&seal.nonce);
        out.extend_from_slice(&seal.tag);
        out.u32(data.len() as u32);
        out.extend_from_slice(&data);
        Ok(())
    }

    /// Keeps such a part until the file system is unlocked.
    pub(crate) fn keep_log(&mut self, r: &mut Reader) -> Result<()> {
        let fs = r.u64()?;
        let mut whole = Reader(r.0);
        r.take(8 + 24 + 16)?;
        let len = r.u32()? as usize;
        r.take(len)?;
        let whole = whole.take(8 + 24 + 16 + 4 + len)?;
        let first = self.items(fs, PENDING)?.last().map_or(0, |(at, _)| at + 1);
        for (at, part) in (first..).zip(whole.chunks(1024)) {
            self.table.put(&mut self.store, Key::new(fs, PENDING, at), part.to_vec())?;
        }
        Ok(())
    }

    /// The number of a file system, also if it is locked
    pub fn number(&mut self, name: &str) -> Result<u64> {
        let found = self.list()?.into_iter().find(|(_, info)| info.name == name);
        found.map(|(id, _)| id).ok_or(Error::NotFound)
    }

    /// The name of a file system, to tell someone which one it is
    pub fn name(&mut self, id: u64) -> Result<String> {
        Ok(self.info(id)?.0.name)
    }
}
