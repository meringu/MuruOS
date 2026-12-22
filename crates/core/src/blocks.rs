//! What the drivers for disks on PCI have in common: they copy whole blocks between the disk and memory of their own

use crate::files::{Disk, DiskError, SECTOR};
use crate::memory::Shared;

/// How much is copied at once at most
pub const AT_ONCE: usize = 128 << 10;

pub trait Blocks {
    /// How many bytes a block has: a multiple of `SECTOR`
    fn size(&self) -> usize;
    fn count(&self) -> u64;
    /// How many bytes one request can move, up to `AT_ONCE`
    fn at_once(&self) -> usize {
        AT_ONCE
    }
    /// The memory that `load` and `store` copy to and from
    fn memory(&self) -> Shared;
    fn load(&mut self, first: u64, count: usize) -> Result<(), DiskError>;
    fn store(&mut self, first: u64, count: usize) -> Result<(), DiskError>;
    fn flush(&mut self) -> Result<(), DiskError>;
}

/// The disk that these blocks are
pub struct BlockDisk<T>(pub T);

impl<T: Blocks> Disk for BlockDisk<T> {
    fn sectors(&self) -> u64 {
        self.0.count() * (self.0.size() / SECTOR) as u64
    }

    fn read(&mut self, sector: u64, data: &mut [u8]) -> Result<(), DiskError> {
        let size = self.0.size();
        let mut at = sector * SECTOR as u64;
        let mut rest = data;
        while !rest.is_empty() {
            let skip = (at % size as u64) as usize;
            let len = rest.len().min(self.0.at_once() - skip);
            self.0.load(at / size as u64, (skip + len).div_ceil(size))?;
            let (part, after) = rest.split_at_mut(len);
            self.0.memory().copy_to(skip, part);
            at += len as u64;
            rest = after;
        }
        Ok(())
    }

    /// The log of the file system is written in sectors. If only a part of a block changes, the rest is read first.
    fn write(&mut self, sector: u64, data: &[u8]) -> Result<(), DiskError> {
        let size = self.0.size();
        let mut at = sector * SECTOR as u64;
        let mut rest = data;
        while !rest.is_empty() {
            let skip = (at % size as u64) as usize;
            let len = rest.len().min(self.0.at_once() - skip);
            let (first, count) = (at / size as u64, (skip + len).div_ceil(size));
            if skip != 0 || !len.is_multiple_of(size) {
                self.0.load(first, count)?;
            }
            let (part, after) = rest.split_at(len);
            self.0.memory().copy_from(skip, part);
            self.0.store(first, count)?;
            at += len as u64;
            rest = after;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), DiskError> {
        self.0.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    struct Fake(Vec<u8>, Shared);

    impl Blocks for Fake {
        fn size(&self) -> usize {
            4096
        }
        fn count(&self) -> u64 {
            self.0.len() as u64 / 4096
        }
        fn at_once(&self) -> usize {
            8192
        }
        fn memory(&self) -> Shared {
            self.1
        }
        fn load(&mut self, first: u64, count: usize) -> Result<(), DiskError> {
            self.1.copy_from(0, &self.0[first as usize * 4096..][..count * 4096]);
            Ok(())
        }
        fn store(&mut self, first: u64, count: usize) -> Result<(), DiskError> {
            self.1.copy_to(0, &mut self.0[first as usize * 4096..][..count * 4096]);
            Ok(())
        }
        fn flush(&mut self) -> Result<(), DiskError> {
            Ok(())
        }
    }

    #[test]
    fn sectors_of_large_blocks() {
        let mut disk = BlockDisk(Fake(vec![7; 10 * 4096], Shared::new(2)));
        assert_eq!(disk.sectors(), 80);
        let data: Vec<u8> = (0..50 * SECTOR).map(|i| (i / 100) as u8).collect();
        for (sector, count) in [(3, 1), (0, 8), (5, 40), (30, 50)] {
            let data = &data[..count * SECTOR];
            let mut wanted = disk.0 .0.clone();
            wanted[sector * SECTOR..][..data.len()].copy_from_slice(data);
            disk.write(sector as u64, data).unwrap();
            assert!(disk.0 .0 == wanted);
            let mut back = vec![0; data.len()];
            disk.read(sector as u64, &mut back).unwrap();
            assert!(back == data);
        }
    }
}
