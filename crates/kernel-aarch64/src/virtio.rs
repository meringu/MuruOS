//! The disk of QEMU's `virt` machine: virtio 1.0 over MMIO, one request at a time.

use core::ptr::{addr_of_mut, read_volatile, write_volatile};
use core::sync::atomic::{fence, Ordering};
use muru_core::disk::{is_ours, Disk, DiskError, SECTOR};

const FIRST: usize = 0x0a00_0000;
const STEP: usize = 0x200;
const PLACES: usize = 32;

const MAGIC: usize = 0x00;
const VERSION: usize = 0x04;
const KIND: usize = 0x08;
const OFFERED: usize = 0x10;
const OFFERED_PART: usize = 0x14;
const WANTED: usize = 0x20;
const WANTED_PART: usize = 0x24;
const QUEUE_SIZE: usize = 0x38;
const QUEUE_READY: usize = 0x44;
const NOTIFY: usize = 0x50;
const STATUS: usize = 0x70;
const PARTS: usize = 0x80;
const REQUESTS: usize = 0x90;
const ANSWERS: usize = 0xa0;
const CAPACITY: usize = 0x100;

const FLUSH: u32 = 1 << 9;

const SIZE: usize = 4;

#[repr(C)]
#[derive(Clone, Copy)]
struct Part {
    address: u64,
    len: u32,
    flags: u16,
    next: u16,
}

/// What the kernel and the disk both read
#[repr(C, align(16))]
struct Queue {
    parts: [Part; SIZE],
    // Requests: flags, how many so far, and the first part of each
    requests: [u16; 3 + SIZE],
    // Answers: flags and how many so far, and two numbers for each
    answers: Answers,
    /// What to do, and the sector
    order: Order,
    result: u8,
}

#[repr(C, align(4))]
struct Answers {
    flags: u16,
    count: u16,
    list: [[u32; 2]; SIZE],
    event: u16,
}

#[repr(C)]
struct Order {
    kind: u32,
    unused: u32,
    sector: u64,
}

static mut QUEUE: Queue = Queue {
    parts: [Part { address: 0, len: 0, flags: 0, next: 0 }; SIZE],
    requests: [0; 3 + SIZE],
    answers: Answers { flags: 0, count: 0, list: [[0; 2]; SIZE], event: 0 },
    order: Order { kind: 0, unused: 0, sector: 0 },
    result: 0,
};

pub struct Virtio {
    base: usize,
    sectors: u64,
    flush: bool,
    count: u16,
}

/// The disk, if it is for MuruOS. QEMU gives a disk the last free place.
pub fn find() -> Option<Virtio> {
    let base = (0..PLACES).rev().map(|n| FIRST + n * STEP).find(|&base| {
        let read = |at| unsafe { read_volatile((base + at) as *const u32) };
        read(MAGIC) == 0x7472_6976 && read(VERSION) == 2 && read(KIND) == 2
    })?;
    let mut disk = Virtio { base, sectors: 0, flush: false, count: 0 };
    disk.start().then_some(())?;
    is_ours(&mut disk).then_some(disk)
}

impl Virtio {
    fn get(&self, at: usize) -> u32 {
        unsafe { read_volatile((self.base + at) as *const u32) }
    }

    fn set(&self, at: usize, value: u32) {
        unsafe { write_volatile((self.base + at) as *mut u32, value) }
    }

    fn set_address(&self, at: usize, address: usize) {
        self.set(at, address as u32);
        self.set(at + 4, (address >> 32) as u32);
    }

    fn start(&mut self) -> bool {
        self.set(STATUS, 0);
        self.set(STATUS, 1 | 2);
        self.set(OFFERED_PART, 0);
        self.flush = self.get(OFFERED) & FLUSH != 0;
        self.set(WANTED_PART, 0);
        self.set(WANTED, if self.flush { FLUSH } else { 0 });
        // Version 1 of the standard
        self.set(WANTED_PART, 1);
        self.set(WANTED, 1);
        self.set(STATUS, 1 | 2 | 8);
        if self.get(STATUS) & 8 == 0 {
            return false;
        }
        let queue = addr_of_mut!(QUEUE);
        self.set(QUEUE_SIZE, SIZE as u32);
        unsafe {
            self.set_address(PARTS, addr_of_mut!((*queue).parts) as usize);
            self.set_address(REQUESTS, addr_of_mut!((*queue).requests) as usize);
            self.set_address(ANSWERS, addr_of_mut!((*queue).answers) as usize);
        }
        self.set(QUEUE_READY, 1);
        self.set(STATUS, 1 | 2 | 8 | 4);
        self.sectors = self.get(CAPACITY) as u64 | (self.get(CAPACITY + 4) as u64) << 32;
        true
    }

    /// `kind` is 0 to read, 1 to write and 4 to flush.
    fn request(&mut self, kind: u32, sector: u64, data: *mut u8, len: usize) -> Result<(), DiskError> {
        const NEXT: u16 = 1;
        const DISK_WRITES: u16 = 2;
        let queue = addr_of_mut!(QUEUE);
        unsafe {
            write_volatile(addr_of_mut!((*queue).order), Order { kind, unused: 0, sector });
            write_volatile(addr_of_mut!((*queue).result), 0xff);
            let order = addr_of_mut!((*queue).order) as u64;
            let result = addr_of_mut!((*queue).result) as u64;
            let first = Part { address: order, len: 16, flags: NEXT, next: if len == 0 { 2 } else { 1 } };
            let flags = if kind == 0 { NEXT | DISK_WRITES } else { NEXT };
            let middle = Part { address: data as u64, len: len as u32, flags, next: 2 };
            let last = Part { address: result, len: 1, flags: DISK_WRITES, next: 0 };
            write_volatile(addr_of_mut!((*queue).parts), [first, middle, last, last]);
            write_volatile(addr_of_mut!((*queue).requests[2 + self.count as usize % SIZE]), 0);
            self.count = self.count.wrapping_add(1);
            fence(Ordering::SeqCst);
            write_volatile(addr_of_mut!((*queue).requests[1]), self.count);
            fence(Ordering::SeqCst);
            core::arch::asm!("dsb sy");
            self.set(NOTIFY, 0);
            for _ in 0..1_000_000_000u64 {
                if read_volatile(addr_of_mut!((*queue).answers.count)) == self.count {
                    fence(Ordering::SeqCst);
                    let result = read_volatile(addr_of_mut!((*queue).result));
                    return if result == 0 { Ok(()) } else { Err(DiskError::Broken) };
                }
                core::hint::spin_loop();
            }
        }
        Err(DiskError::Broken)
    }
}

impl Disk for Virtio {
    fn sectors(&self) -> u64 {
        self.sectors
    }

    fn read(&mut self, sector: u64, data: &mut [u8]) -> Result<(), DiskError> {
        debug_assert!(data.len() % SECTOR == 0);
        self.request(0, sector, data.as_mut_ptr(), data.len())
    }

    fn write(&mut self, sector: u64, data: &[u8]) -> Result<(), DiskError> {
        self.request(1, sector, data.as_ptr() as *mut u8, data.len())
    }

    fn flush(&mut self) -> Result<(), DiskError> {
        if self.flush {
            self.request(4, 0, core::ptr::null_mut(), 0)?;
        }
        Ok(())
    }
}
