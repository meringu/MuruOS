#![no_std]
extern crate alloc;
#[cfg(test)]
extern crate std;

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub mod ata;
pub mod console;
pub mod disk;
pub mod fbcon;
pub mod host;
pub mod keys;
pub mod pipe;
pub mod process;
pub mod tty;
pub mod vfs;
pub mod wasi;
