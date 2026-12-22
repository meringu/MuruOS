#![no_std]
extern crate alloc;
#[cfg(test)]
extern crate std;

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub mod ahci;
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub mod ata;
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub mod blocks;
pub mod console;
#[cfg(feature = "native")]
pub mod cores;
pub mod engine;
pub mod fbcon;
pub mod files;
pub mod host;
#[cfg(feature = "interpreter")]
pub mod interpreter;
pub mod keys;
pub mod memory;
#[cfg(feature = "native")]
pub mod native;
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub mod ne2k;
pub mod net;
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub mod nvme;
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub mod pc;
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub mod pci;
pub mod pipe;
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub mod port;
pub mod process;
pub mod remote;
pub mod tty;
pub mod users;
pub mod virtio;
pub mod wasi;
