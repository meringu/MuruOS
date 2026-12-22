//! The file system of MuruOS.
//!
//! A pool is one disk, or several with the same contents. It holds file systems, and snapshots of them. Nothing that is in
//! use is overwritten: changes are collected in memory and written to free places, and then one block, the start, says
//! where everything is now. `docs/files.md` describes the format.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod bytes;
mod cipher;
mod copy;
mod files;
mod log;
mod pool;
mod scrub;
mod snapshot;
mod space;
mod store;
mod sum;
mod tree;

pub use copy::{Receiver, Sender};
pub use files::{Attributes, Entry, Kind, Node, ROOT_FOLDER};
pub use pool::{format, is_in_pool, FileSystem, Pool, MARK};
pub use scrub::{Scrub, Scrubbed};
pub use snapshot::Snapshot;
pub use store::{Disk, DiskError, Memory, SECTOR, UNIT};
pub use sum::sum;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    NotFound,
    Exists,
    NotFolder,
    IsFolder,
    NotEmpty,
    Invalid,
    NoSpace,
    OverQuota,
    ReadOnly,
    /// A clone or a program still needs it.
    Busy,
    /// A stream goes on from another state than the one here.
    Different,
    /// The file system is encrypted, and nobody has given its passphrase since the start.
    Locked,
    /// Another passphrase
    WrongPassphrase,
    /// No disk has a copy of a block that fits its checksum.
    Damaged,
    /// No disk of the pool can be written any more.
    Broken,
}

pub type Result<T> = core::result::Result<T, Error>;
