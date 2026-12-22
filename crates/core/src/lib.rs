#![no_std]
extern crate alloc;
#[cfg(test)]
extern crate std;

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub mod ata;
pub mod console;
pub mod fbcon;
pub mod files;
pub mod host;
pub mod keys;
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub mod ne2k;
pub mod net;
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub mod pc;
pub mod pipe;
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub mod port;
pub mod process;
pub mod tty;
pub mod wasi;
