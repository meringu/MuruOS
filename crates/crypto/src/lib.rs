//! Random numbers, encryption of blocks, signatures, TLS and SSH for the kernel of MuruOS
//!
//! The arithmetic is from the RustCrypto and dalek crates, in the versions that need no special instructions of the
//! processor: the kernels don't save the registers of those. The protocol is `rustls`.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod arithmetic;
pub mod random;
pub mod seal;
pub mod sign;
pub mod ssh;
pub mod tls;
