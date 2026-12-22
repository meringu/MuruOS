//! The disks and the network card of QEMU's `virt` machine: virtio 1.0 over MMIO. The kernel asks whether something is done.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::ptr::{addr_of_mut, read_volatile, write_volatile};
use core::sync::atomic::{fence, Ordering};
use muru_core::files::{Disk, DiskError};
use muru_core::net::Card;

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
const QUEUE: usize = 0x30;
const QUEUE_SIZE: usize = 0x38;
const QUEUE_READY: usize = 0x44;
const NOTIFY: usize = 0x50;
const STATUS: usize = 0x70;
const PARTS: usize = 0x80;
const REQUESTS: usize = 0x90;
const ANSWERS: usize = 0xa0;
const CONFIG: usize = 0x100;

const NETWORK: u32 = 1;
const DISK: u32 = 2;

/// The registers of a device
#[derive(Clone, Copy)]
struct Device(usize);

impl Device {
    fn find(kind: u32) -> impl Iterator<Item = Device> {
        (0..PLACES)
            .map(|n| Device(FIRST + n * STEP))
            .filter(move |d| d.get(MAGIC) == 0x7472_6976 && d.get(VERSION) == 2 && d.get(KIND) == kind)
    }

    fn get(&self, at: usize) -> u32 {
        unsafe { read_volatile((self.0 + at) as *const u32) }
    }

    fn set(&self, at: usize, value: u32) {
        unsafe { write_volatile((self.0 + at) as *mut u32, value) }
    }

    /// Agrees on what the device does, and gives what it does of `features`. `None` if it doesn't know virtio 1.0.
    fn start(&self, features: u32) -> Option<u32> {
        self.set(STATUS, 0);
        self.set(STATUS, 1 | 2);
        self.set(OFFERED_PART, 0);
        let features = self.get(OFFERED) & features;
        self.set(WANTED_PART, 0);
        self.set(WANTED, features);
        self.set(WANTED_PART, 1);
        self.set(WANTED, 1);
        self.set(STATUS, 1 | 2 | 8);
        (self.get(STATUS) & 8 != 0).then_some(features)
    }

    fn go(&self) {
        self.set(STATUS, 1 | 2 | 8 | 4);
    }
}

const SIZE: usize = 16;

/// Another part follows.
const NEXT: u16 = 1;
/// The device writes it.
const FOR_DEVICE: u16 = 2;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Part {
    address: u64,
    len: u32,
    flags: u16,
    next: u16,
}

/// What the kernel and a device both read
#[repr(C, align(16))]
struct Shared {
    parts: [Part; SIZE],
    /// Flags, how many so far, and the first part of each
    requests: [u16; 3 + SIZE],
    answers: Answers,
}

#[repr(C, align(4))]
struct Answers {
    flags: u16,
    count: u16,
    /// The first part, and how many bytes the device wrote
    list: [[u32; 2]; SIZE],
    event: u16,
}

struct Queue {
    device: Device,
    number: u32,
    shared: *mut Shared,
    asked: u16,
    seen: u16,
}

impl Queue {
    fn new(device: Device, number: u32) -> Queue {
        let answers = Answers { flags: 0, count: 0, list: [[0; 2]; SIZE], event: 0 };
        // The device has its address, so it stays for as long as the machine is on.
        let shared = Box::into_raw(Box::new(Shared { parts: Default::default(), requests: [0; 3 + SIZE], answers }));
        device.set(QUEUE, number);
        device.set(QUEUE_SIZE, SIZE as u32);
        let places = unsafe {
            [
                (PARTS, addr_of_mut!((*shared).parts) as usize),
                (REQUESTS, addr_of_mut!((*shared).requests) as usize),
                (ANSWERS, addr_of_mut!((*shared).answers) as usize),
            ]
        };
        for (at, address) in places {
            device.set(at, address as u32);
            device.set(at + 4, (address >> 32) as u32);
        }
        device.set(QUEUE_READY, 1);
        Queue { device, number, shared, asked: 0, seen: 0 }
    }

    fn put(&mut self, at: usize, address: usize, len: usize, flags: u16) {
        let part = Part { address: address as u64, len: len as u32, flags, next: at as u16 + 1 };
        unsafe { write_volatile(addr_of_mut!((*self.shared).parts[at]), part) }
    }

    /// Hands over the parts that start with this one.
    fn ask(&mut self, first: usize) {
        unsafe {
            write_volatile(addr_of_mut!((*self.shared).requests[2 + self.asked as usize % SIZE]), first as u16);
            self.asked = self.asked.wrapping_add(1);
            fence(Ordering::SeqCst);
            write_volatile(addr_of_mut!((*self.shared).requests[1]), self.asked);
            core::arch::asm!("dsb sy");
        }
        self.device.set(NOTIFY, self.number);
    }

    /// The next request that is done: its first part, and how many bytes the device wrote
    fn done(&mut self) -> Option<(usize, usize)> {
        unsafe {
            if read_volatile(addr_of_mut!((*self.shared).answers.count)) == self.seen {
                return None;
            }
            fence(Ordering::SeqCst);
            let [first, len] = read_volatile(addr_of_mut!((*self.shared).answers.list[self.seen as usize % SIZE]));
            self.seen = self.seen.wrapping_add(1);
            Some((first as usize, len as usize))
        }
    }

    fn wait(&mut self) -> bool {
        (0..1_000_000_000u64).any(|_| {
            core::hint::spin_loop();
            self.done().is_some()
        })
    }
}

/// What a disk is told, and how it answers
#[repr(C)]
struct Order {
    kind: u32,
    unused: u32,
    sector: u64,
    result: u8,
}

pub struct VirtioDisk {
    queue: Queue,
    order: Box<Order>,
    sectors: u64,
    flush: bool,
}

pub fn find_disks() -> Vec<Box<dyn Disk>> {
    Device::find(DISK).filter_map(open_disk).map(|disk| Box::new(disk) as _).collect()
}

fn open_disk(device: Device) -> Option<VirtioDisk> {
    const FLUSH: u32 = 1 << 9;
    let flush = device.start(FLUSH)? != 0;
    let queue = Queue::new(device, 0);
    device.go();
    let sectors = device.get(CONFIG) as u64 | (device.get(CONFIG + 4) as u64) << 32;
    let order = Box::new(Order { kind: 0, unused: 0, sector: 0, result: 0 });
    Some(VirtioDisk { queue, order, sectors, flush })
}

impl VirtioDisk {
    /// `kind` is 0 to read, 1 to write and 4 to flush.
    fn request(&mut self, kind: u32, sector: u64, data: usize, len: usize) -> Result<(), DiskError> {
        let order = &raw mut *self.order;
        unsafe { write_volatile(order, Order { kind, unused: 0, sector, result: 0xff }) };
        let result = unsafe { &raw mut (*order).result };
        self.queue.put(0, order as usize, 16, NEXT);
        let mut last = 1;
        if len != 0 {
            self.queue.put(1, data, len, if kind == 0 { NEXT | FOR_DEVICE } else { NEXT });
            last = 2;
        }
        self.queue.put(last, result as usize, 1, FOR_DEVICE);
        self.queue.ask(0);
        if self.queue.wait() && unsafe { read_volatile(result) } == 0 {
            Ok(())
        } else {
            Err(DiskError)
        }
    }
}

impl Disk for VirtioDisk {
    fn sectors(&self) -> u64 {
        self.sectors
    }

    fn read(&mut self, sector: u64, data: &mut [u8]) -> Result<(), DiskError> {
        self.request(0, sector, data.as_mut_ptr() as usize, data.len())
    }

    fn write(&mut self, sector: u64, data: &[u8]) -> Result<(), DiskError> {
        self.request(1, sector, data.as_ptr() as usize, data.len())
    }

    fn flush(&mut self) -> Result<(), DiskError> {
        if self.flush {
            self.request(4, 0, 0, 0)?;
        }
        Ok(())
    }
}

/// Before each frame come 12 bytes about it, which stay 0 here.
const ABOUT: usize = 12;
const ROOM: usize = 2048;

pub struct VirtioCard {
    address: [u8; 6],
    arriving: Queue,
    leaving: Queue,
    /// Where frames arrive, one for each part of the queue
    room: Vec<u8>,
}

pub fn find_card() -> Option<VirtioCard> {
    const HAS_ADDRESS: u32 = 1 << 5;
    let device = Device::find(NETWORK).next()?;
    device.start(HAS_ADDRESS)?;
    let (arriving, leaving) = (Queue::new(device, 0), Queue::new(device, 1));
    device.go();
    let (low, high) = (device.get(CONFIG).to_le_bytes(), device.get(CONFIG + 4).to_le_bytes());
    let address = [low[0], low[1], low[2], low[3], high[0], high[1]];
    let mut card = VirtioCard { address, arriving, leaving, room: vec![0; SIZE * ROOM] };
    for i in 0..SIZE {
        card.arriving.put(i, card.room.as_mut_ptr() as usize + i * ROOM, ROOM, FOR_DEVICE);
        card.arriving.ask(i);
    }
    Some(card)
}

impl Card for VirtioCard {
    fn address(&self) -> [u8; 6] {
        self.address
    }

    fn receive(&mut self, frame: &mut Vec<u8>) -> bool {
        let Some((i, len)) = self.arriving.done() else { return false };
        frame.extend_from_slice(&self.room[i * ROOM..][ABOUT..len.clamp(ABOUT, ROOM)]);
        self.arriving.ask(i);
        true
    }

    fn send(&mut self, frame: &[u8]) {
        let mut data = vec![0; ABOUT];
        data.extend_from_slice(frame);
        self.leaving.put(0, data.as_ptr() as usize, data.len(), 0);
        self.leaving.ask(0);
        self.leaving.wait();
    }
}
