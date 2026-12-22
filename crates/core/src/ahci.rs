//! SATA disks, on PCI controllers with AHCI. One request at a time, and the kernel asks whether it is done.

use crate::blocks::{BlockDisk, Blocks, AT_ONCE};
use crate::files::{Disk, DiskError};
use crate::memory::{finish_writes, registers, Registers, Shared, PAGE};
use crate::pci::{self, Function};
use alloc::boxed::Box;
use alloc::vec::Vec;

// Of the controller
const ABLE: usize = 0x00;
const SETTINGS: usize = 0x04;
const PORTS: usize = 0x0c;
const ABLE_MORE: usize = 0x24;
const OWNER: usize = 0x28;

// Of each port
const LIST: usize = 0x00;
const REPLIES: usize = 0x08;
const EVENTS: usize = 0x10;
const INTERRUPTS: usize = 0x14;
const COMMAND: usize = 0x18;
const DISK_STATE: usize = 0x20;
const KIND: usize = 0x24;
const LINK: usize = 0x28;
const ERRORS: usize = 0x30;
const ACTIVE: usize = 0x38;

// Bits of `COMMAND`
const START: u32 = 1;
const POWER: u32 = 1 << 1 | 1 << 2;
const TAKE_REPLIES: u32 = 1 << 4;
const TAKING_REPLIES: u32 = 1 << 14;
const RUNNING: u32 = 1 << 15;

const FAILED: u32 = 1 << 30;
const BUSY: u32 = 0x88;

// What a disk can be told
const DESCRIBE: u8 = 0xec;
const READ: u8 = 0x25;
const WRITE: u8 = 0x35;
const FLUSH: u8 = 0xea;

/// Where things are in the page that a port and the kernel share: the list of requests, the replies, and the request
const REPLIES_AT: usize = 0x400;
const REQUEST_AT: usize = 0x800;

pub fn find() -> Vec<Box<dyn Disk>> {
    // Mass storage, SATA, with AHCI
    pci::of_class(0x01_06_01).into_iter().filter_map(open).flatten().collect()
}

fn open(function: Function) -> Option<Vec<Box<dyn Disk>>> {
    function.enable();
    let registers = registers(function.memory(5)?, 0x1100)?;
    // The firmware may be using it. It says when it has let go.
    if registers.get(ABLE_MORE) & 1 != 0 {
        registers.set(OWNER, registers.get(OWNER) | 2);
        registers.wait(OWNER, 1, 0);
    }
    registers.set(SETTINGS, 1 << 31);
    // Without this it can only use the first 4 GB of the memory.
    let far = registers.get(ABLE) >> 31 != 0;
    let ports = registers.get(PORTS);
    let disks = (0..32).filter(|n| ports >> n & 1 != 0).filter_map(|n| Sata::open(registers, 0x100 + n * 0x80, far));
    Some(disks.map(|d| Box::new(BlockDisk(d)) as Box<dyn Disk>).collect())
}

struct Sata {
    registers: Registers,
    port: usize,
    shared: Shared,
    data: Shared,
    size: usize,
    count: u64,
}

impl Sata {
    fn open(registers: Registers, port: usize, far: bool) -> Option<Sata> {
        // Nothing is connected, or no disk: a DVD drive has another number.
        if registers.get(port + LINK) & 15 != 3 {
            return None;
        }
        let (shared, data) = (Shared::new(1), Shared::new(AT_ONCE / PAGE));
        let mut disk = Sata { registers, port, shared, data, size: 512, count: 0 };
        if !far && (shared.address(0) | data.address(AT_ONCE - 1)) >> 32 != 0 {
            return None;
        }
        disk.stop()?;
        disk.set(INTERRUPTS, 0);
        registers.set_long(port + LIST, shared.address(0));
        registers.set_long(port + REPLIES, shared.address(REPLIES_AT));
        disk.start()?;
        if disk.get(KIND) != 0x101 {
            return None;
        }
        disk.ask(DESCRIBE, 0, 0, 512).ok()?;
        let word = |n: usize| data.get::<u16>(n * 2);
        // It has to know the commands with 48-bit numbers. All since 2003 do.
        if word(83) >> 10 & 1 == 0 {
            return None;
        }
        disk.count = (0..4).map(|i| (word(100 + i) as u64) << (16 * i)).sum();
        if word(106) >> 12 & 0b1101 == 0b0101 {
            disk.size = (word(117) as usize | (word(118) as usize) << 16) * 2;
        }
        (512..=4096).contains(&disk.size).then_some(disk)
    }

    fn get(&self, at: usize) -> u32 {
        self.registers.get(self.port + at)
    }

    fn set(&self, at: usize, value: u32) {
        self.registers.set(self.port + at, value)
    }

    fn wait(&self, at: usize, bits: u32, value: u32) -> Option<()> {
        self.registers.wait(self.port + at, bits, value).then_some(())
    }

    fn stop(&self) -> Option<()> {
        self.set(COMMAND, self.get(COMMAND) & !START);
        self.wait(COMMAND, RUNNING, 0)?;
        self.set(COMMAND, self.get(COMMAND) & !TAKE_REPLIES);
        self.wait(COMMAND, TAKING_REPLIES, 0)
    }

    fn start(&self) -> Option<()> {
        // Ones clear what is there.
        self.set(ERRORS, u32::MAX);
        self.set(EVENTS, u32::MAX);
        self.set(COMMAND, self.get(COMMAND) | TAKE_REPLIES | POWER);
        self.wait(DISK_STATE, BUSY, 0)?;
        self.set(COMMAND, self.get(COMMAND) | START);
        Some(())
    }

    /// `len` is how much of `data` it uses.
    fn ask(&self, what: u8, first: u64, count: usize, len: usize) -> Result<(), DiskError> {
        let at = first.to_le_bytes();
        let request = [
            // It comes from the computer and is a command.
            [0x27, 0x80, what, 0],
            [at[0], at[1], at[2], 0x40],
            [at[3], at[4], at[5], 0],
            [count as u8, (count >> 8) as u8, 0, 0],
            [0; 4],
        ];
        for (i, part) in request.into_iter().enumerate() {
            self.shared.set(REQUEST_AT + i * 4, u32::from_le_bytes(part));
        }
        // One piece of memory
        self.shared.set(REQUEST_AT + 0x80, self.data.address(0));
        self.shared.set(REQUEST_AT + 0x88, 0u32);
        self.shared.set(REQUEST_AT + 0x8c, (len as u32).saturating_sub(1));
        let writes = (what == WRITE) as u32;
        self.shared.set(0, 5 | writes << 6 | ((len > 0) as u32) << 16);
        self.shared.set(4, 0u32);
        self.shared.set(8, self.shared.address(REQUEST_AT));
        finish_writes();
        self.set(ACTIVE, 1);
        let done = (0..200_000_000).any(|_| {
            core::hint::spin_loop();
            self.get(ACTIVE) & 1 == 0 || self.get(EVENTS) & FAILED != 0
        });
        if done && self.get(EVENTS) & FAILED == 0 {
            return Ok(());
        }
        // After an error the port has to be started again.
        self.stop().and_then(|_| self.start());
        Err(DiskError)
    }
}

impl Blocks for Sata {
    fn size(&self) -> usize {
        self.size
    }

    fn count(&self) -> u64 {
        self.count
    }

    fn memory(&self) -> Shared {
        self.data
    }

    fn load(&mut self, first: u64, count: usize) -> Result<(), DiskError> {
        self.ask(READ, first, count, count * self.size)
    }

    fn store(&mut self, first: u64, count: usize) -> Result<(), DiskError> {
        self.ask(WRITE, first, count, count * self.size)
    }

    fn flush(&mut self) -> Result<(), DiskError> {
        self.ask(FLUSH, 0, 0, 0)
    }
}
