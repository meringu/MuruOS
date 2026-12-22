//! Virtio 1.0, the disks, network cards and random numbers of virtual machines. The devices are at fixed addresses on ARM and
//! RISC-V, and on PCI in a PC. The kernel asks them whether something is done.

use crate::files::{Disk, DiskError};
use crate::net::Card;
use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::ptr::{addr_of_mut, read_volatile, write_volatile};
use core::sync::atomic::{fence, AtomicUsize, Ordering};

const NETWORK: u32 = 1;
const DISK: u32 = 2;
const RANDOM: u32 = 4;

/// Where the devices of a machine are
pub enum Bus {
    /// `places` devices from the address `first`, every `step` bytes
    Memory { first: usize, step: usize, places: usize },
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    Pci,
}

impl Bus {
    fn find(&self, kind: u32) -> Vec<Device> {
        match *self {
            Bus::Memory { first, step, places } => (0..places)
                .map(|n| Registers(first + n * step))
                .filter(|r| r.kind() == Some(kind))
                .map(Device::Memory)
                .collect(),
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            Bus::Pci => {
                crate::pci::all().into_iter().filter_map(|f| pci::Device::open(f, kind)).map(Device::Pci).collect()
            }
        }
    }

    pub fn disks(&self) -> Vec<Box<dyn Disk>> {
        self.find(DISK).into_iter().filter_map(VirtioDisk::open).map(|disk| Box::new(disk) as _).collect()
    }

    /// The first network card
    pub fn card(&self) -> Option<Box<dyn Card>> {
        self.find(NETWORK).into_iter().find_map(VirtioCard::open).map(|card| Box::new(card) as _)
    }

    /// Fills `out` with random numbers from the host. False if there is no device for that.
    pub fn random(&self, out: &mut [u8]) -> bool {
        self.find(RANDOM).into_iter().any(|device| random(device, out).is_some())
    }
}

/// Where the memory is that the kernel gives out: its address here, how long it is, and by how much its physical address is
/// lower. A kernel for which both are the same doesn't set it.
static START: AtomicUsize = AtomicUsize::new(0);
static LEN: AtomicUsize = AtomicUsize::new(usize::MAX);
static LOWER: AtomicUsize = AtomicUsize::new(0);

pub fn set_memory(start: usize, len: usize, physical: usize) {
    START.store(start, Ordering::Relaxed);
    LEN.store(len, Ordering::Relaxed);
    LOWER.store(start - physical, Ordering::Relaxed);
}

/// The address that a device uses for this one. `None` if it isn't in the memory that the kernel gives out.
fn physical(address: usize) -> Option<u64> {
    let at = address.checked_sub(START.load(Ordering::Relaxed))?;
    (at < LEN.load(Ordering::Relaxed)).then(|| (address - LOWER.load(Ordering::Relaxed)) as u64)
}

/// Makes what was written to memory visible to a device, before it is told to look.
fn finish_writes() {
    fence(Ordering::SeqCst);
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!("dsb sy")
    };
    #[cfg(target_arch = "riscv64")]
    unsafe {
        core::arch::asm!("fence iorw, iorw")
    };
}

#[derive(Clone, Copy)]
enum Device {
    Memory(Registers),
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    Pci(pci::Device),
}

/// Calls the same function of whichever it is.
macro_rules! either {
    ($device:expr, $d:ident => $call:expr) => {
        match $device {
            Device::Memory($d) => $call,
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            Device::Pci($d) => $call,
        }
    };
}

const FOUND: u32 = 1 | 2;
const AGREED: u32 = FOUND | 8;
const RUNNING: u32 = AGREED | 4;

impl Device {
    /// Agrees on what the device does, and gives what it does of `features`. `None` if it doesn't know virtio 1.0.
    fn start(&self, features: u32) -> Option<u32> {
        either!(self, d => {
            d.set_status(0);
            // It says 0 once it has stopped.
            (0..1_000_000).any(|_| d.status() == 0).then_some(())?;
            d.set_status(FOUND);
            // The first feature of the second part is virtio 1.0.
            if d.offered(1) & 1 == 0 {
                return None;
            }
            let features = d.offered(0) & features;
            d.want(0, features);
            d.want(1, 1);
            d.set_status(AGREED);
            (d.status() & 8 != 0).then_some(features)
        })
    }

    fn go(&self) {
        either!(self, d => d.set_status(RUNNING))
    }

    /// Four bytes of what is special to this kind of device
    fn about(&self, at: usize) -> u32 {
        either!(self, d => d.about(at))
    }
}

/// A device whose registers are in memory
#[derive(Clone, Copy)]
struct Registers(usize);

impl Registers {
    const MAGIC: usize = 0x00;
    const VERSION: usize = 0x04;
    const KIND: usize = 0x08;
    const OFFERED: usize = 0x10;
    const OFFERED_PART: usize = 0x14;
    const WANTED: usize = 0x20;
    const WANTED_PART: usize = 0x24;
    const QUEUE: usize = 0x30;
    const QUEUE_MOST: usize = 0x34;
    const QUEUE_SIZE: usize = 0x38;
    const QUEUE_READY: usize = 0x44;
    const NOTIFY: usize = 0x50;
    const STATUS: usize = 0x70;
    /// The addresses of the three parts of a queue
    const SHARED: [usize; 3] = [0x80, 0x90, 0xa0];
    const ABOUT: usize = 0x100;

    fn get(&self, at: usize) -> u32 {
        unsafe { read_volatile((self.0 + at) as *const u32) }
    }

    fn set(&self, at: usize, value: u32) {
        unsafe { write_volatile((self.0 + at) as *mut u32, value) }
    }

    fn kind(&self) -> Option<u32> {
        (self.get(Self::MAGIC) == 0x7472_6976 && self.get(Self::VERSION) == 2).then(|| self.get(Self::KIND))
    }

    fn status(&self) -> u32 {
        self.get(Self::STATUS)
    }

    fn set_status(&self, status: u32) {
        self.set(Self::STATUS, status)
    }

    fn offered(&self, part: u32) -> u32 {
        self.set(Self::OFFERED_PART, part);
        self.get(Self::OFFERED)
    }

    fn want(&self, part: u32, features: u32) {
        self.set(Self::WANTED_PART, part);
        self.set(Self::WANTED, features);
    }

    fn about(&self, at: usize) -> u32 {
        self.get(Self::ABOUT + at)
    }

    /// Gives how to tell the device about new requests. `None` if the queue would be too long for it.
    fn queue(&self, number: u32, shared: [u64; 3]) -> Option<Bell> {
        self.set(Self::QUEUE, number);
        if self.get(Self::QUEUE_MOST) < SIZE as u32 {
            return None;
        }
        self.set(Self::QUEUE_SIZE, SIZE as u32);
        for (at, address) in Self::SHARED.into_iter().zip(shared) {
            self.set(at, address as u32);
            self.set(at + 4, (address >> 32) as u32);
        }
        self.set(Self::QUEUE_READY, 1);
        Some(Bell::Memory(self.0 + Self::NOTIFY))
    }
}

/// Where the number of a queue is written after new requests were added to it
#[derive(Clone, Copy)]
enum Bell {
    Memory(usize),
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    Pci(pci::Window, u32),
}

impl Bell {
    fn ring(&self, queue: u32) {
        match *self {
            Bell::Memory(at) => unsafe { write_volatile(at as *mut u32, queue) },
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            Bell::Pci(window, at) => window.set(at, 2, queue),
        }
    }
}

/// Devices on PCI. Their registers are in memory that can be far above 4 GB, where not every kernel here can read, so all of
/// it goes through the window that virtio has for this in the configuration of the device.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
mod pci {
    use super::{Bell, SIZE};
    use crate::pci::Function;

    /// A part of the registers
    #[derive(Clone, Copy)]
    pub struct Window {
        function: Function,
        /// Where the window is in the configuration
        at: u32,
        bar: u32,
        offset: u32,
    }

    impl Window {
        fn aim(&self, at: u32, len: u32) {
            self.function.set(self.at + 4, self.bar);
            self.function.set(self.at + 8, self.offset + at);
            self.function.set(self.at + 12, len);
        }

        /// `len` is 1, 2 or 4 bytes.
        fn get(&self, at: u32, len: u32) -> u32 {
            self.aim(at, len);
            self.function.get(self.at + 16) & (u32::MAX >> (32 - 8 * len))
        }

        pub fn set(&self, at: u32, len: u32, value: u32) {
            self.aim(at, len);
            self.function.set(self.at + 16, value);
        }
    }

    #[derive(Clone, Copy)]
    pub struct Device {
        common: Window,
        notify: Window,
        /// How far the places for the numbers of the queues are apart
        step: u32,
        about: Option<Window>,
    }

    impl Device {
        const OFFERED_PART: u32 = 0;
        const OFFERED: u32 = 4;
        const WANTED_PART: u32 = 8;
        const WANTED: u32 = 12;
        const STATUS: u32 = 20;
        const QUEUE: u32 = 22;
        const QUEUE_SIZE: u32 = 24;
        const QUEUE_READY: u32 = 28;
        const QUEUE_PLACE: u32 = 30;
        /// The addresses of the three parts of a queue
        const SHARED: [u32; 3] = [32, 40, 48];

        pub fn open(function: Function, kind: u32) -> Option<Device> {
            let id = function.get(0);
            let found = match id >> 16 {
                _ if id & 0xffff != 0x1af4 => return None,
                // Those that also know the version before 1.0
                0x1000..0x1040 => function.get(0x2c) >> 16,
                id => id.wrapping_sub(0x1040),
            };
            if found != kind {
                return None;
            }
            let mut parts = [None; 6];
            for at in function.capabilities(9) {
                let part = (function.get(at) >> 24) as usize;
                // The first one of each is the one to use.
                if let Some(place @ None) = parts.get_mut(part) {
                    *place = Some((at, function.get(at + 4) & 0xff, function.get(at + 8)));
                }
            }
            let [_, common, notify, _, about, window] = parts;
            let at = window?.0;
            let open = |(_, bar, offset)| Window { function, at, bar, offset };
            let step = function.get(notify?.0 + 16);
            function.enable();
            Some(Device { common: open(common?), notify: open(notify?), step, about: about.map(open) })
        }

        pub fn status(&self) -> u32 {
            self.common.get(Self::STATUS, 1)
        }

        pub fn set_status(&self, status: u32) {
            self.common.set(Self::STATUS, 1, status)
        }

        pub fn offered(&self, part: u32) -> u32 {
            self.common.set(Self::OFFERED_PART, 4, part);
            self.common.get(Self::OFFERED, 4)
        }

        pub fn want(&self, part: u32, features: u32) {
            self.common.set(Self::WANTED_PART, 4, part);
            self.common.set(Self::WANTED, 4, features);
        }

        pub fn about(&self, at: usize) -> u32 {
            self.about.map_or(0, |a| a.get(at as u32, 4))
        }

        pub fn queue(&self, number: u32, shared: [u64; 3]) -> Option<Bell> {
            self.common.set(Self::QUEUE, 2, number);
            if self.common.get(Self::QUEUE_SIZE, 2) < SIZE as u32 {
                return None;
            }
            self.common.set(Self::QUEUE_SIZE, 2, SIZE as u32);
            for (at, address) in Self::SHARED.into_iter().zip(shared) {
                self.common.set(at, 4, address as u32);
                self.common.set(at + 4, 4, (address >> 32) as u32);
            }
            let place = self.common.get(Self::QUEUE_PLACE, 2);
            self.common.set(Self::QUEUE_READY, 2, 1);
            Some(Bell::Pci(self.notify, place * self.step))
        }
    }
}

const SIZE: usize = 16;

/// Another part follows.
const NEXT: u16 = 1;
/// The device writes it.
const FOR_DEVICE: u16 = 2;
/// The device needn't interrupt the processor.
const NO_INTERRUPTS: u16 = 1;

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
    bell: Bell,
    number: u32,
    shared: *mut Shared,
    asked: u16,
    seen: u16,
}

impl Queue {
    fn new(device: &Device, number: u32) -> Option<Queue> {
        let answers = Answers { flags: 0, count: 0, list: [[0; 2]; SIZE], event: 0 };
        let mut requests = [0; 3 + SIZE];
        requests[0] = NO_INTERRUPTS;
        // The device has its address, so it stays for as long as the machine is on.
        let shared = Box::into_raw(Box::new(Shared { parts: Default::default(), requests, answers }));
        let places = unsafe {
            [
                addr_of_mut!((*shared).parts) as usize,
                addr_of_mut!((*shared).requests) as usize,
                addr_of_mut!((*shared).answers) as usize,
            ]
        };
        let places = places.map(|p| physical(p).expect("a box is in the memory that the kernel gives out"));
        let bell = either!(device, d => d.queue(number, places))?;
        Some(Queue { bell, number, shared, asked: 0, seen: 0 })
    }

    fn put(&mut self, at: usize, address: u64, len: usize, flags: u16) {
        let part = Part { address, len: len as u32, flags, next: at as u16 + 1 };
        unsafe { write_volatile(addr_of_mut!((*self.shared).parts[at]), part) }
    }

    /// Hands over the parts that start with this one.
    fn ask(&mut self, first: usize) {
        unsafe {
            write_volatile(addr_of_mut!((*self.shared).requests[2 + self.asked as usize % SIZE]), first as u16);
            self.asked = self.asked.wrapping_add(1);
            fence(Ordering::SeqCst);
            write_volatile(addr_of_mut!((*self.shared).requests[1]), self.asked);
        }
        finish_writes();
        self.bell.ring(self.number);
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

    /// Waits for the next request to be done, and gives how many bytes the device wrote.
    fn wait(&mut self) -> Option<usize> {
        (0..1_000_000_000u64).find_map(|_| {
            core::hint::spin_loop();
            self.done().map(|d| d.1)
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

struct VirtioDisk {
    queue: Queue,
    order: Box<Order>,
    sectors: u64,
    flush: bool,
}

impl VirtioDisk {
    fn open(device: Device) -> Option<VirtioDisk> {
        const FLUSH: u32 = 1 << 9;
        let flush = device.start(FLUSH)? != 0;
        let queue = Queue::new(&device, 0)?;
        device.go();
        let sectors = device.about(0) as u64 | (device.about(4) as u64) << 32;
        let order = Box::new(Order { kind: 0, unused: 0, sector: 0, result: 0 });
        Some(VirtioDisk { queue, order, sectors, flush })
    }

    /// `kind` is 0 to read, 1 to write and 4 to flush.
    fn request(&mut self, kind: u32, sector: u64, data: u64, len: usize) -> Result<(), DiskError> {
        let order = &raw mut *self.order;
        unsafe { write_volatile(order, Order { kind, unused: 0, sector, result: 0xff }) };
        let result = unsafe { &raw mut (*order).result };
        let address = physical(order as usize).ok_or(DiskError)?;
        self.queue.put(0, address, 16, NEXT);
        let mut last = 1;
        if len != 0 {
            self.queue.put(1, data, len, if kind == 0 { NEXT | FOR_DEVICE } else { NEXT });
            last = 2;
        }
        self.queue.put(last, address + 16, 1, FOR_DEVICE);
        self.queue.ask(0);
        if self.queue.wait().is_some() && unsafe { read_volatile(result) } == 0 {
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
        if let Some(address) = physical(data.as_mut_ptr() as usize) {
            return self.request(0, sector, address, data.len());
        }
        let mut copy = vec![0; data.len()];
        self.request(0, sector, physical(copy.as_mut_ptr() as usize).ok_or(DiskError)?, copy.len())?;
        data.copy_from_slice(&copy);
        Ok(())
    }

    fn write(&mut self, sector: u64, data: &[u8]) -> Result<(), DiskError> {
        if let Some(address) = physical(data.as_ptr() as usize) {
            return self.request(1, sector, address, data.len());
        }
        let copy = data.to_vec();
        self.request(1, sector, physical(copy.as_ptr() as usize).ok_or(DiskError)?, copy.len())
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

struct VirtioCard {
    address: [u8; 6],
    arriving: Queue,
    leaving: Queue,
    /// Where frames arrive, one for each part of the queue
    room: Vec<u8>,
}

impl VirtioCard {
    fn open(device: Device) -> Option<VirtioCard> {
        const HAS_ADDRESS: u32 = 1 << 5;
        device.start(HAS_ADDRESS)?;
        let (arriving, leaving) = (Queue::new(&device, 0)?, Queue::new(&device, 1)?);
        device.go();
        let (low, high) = (device.about(0).to_le_bytes(), device.about(4).to_le_bytes());
        let address = [low[0], low[1], low[2], low[3], high[0], high[1]];
        let mut card = VirtioCard { address, arriving, leaving, room: vec![0; SIZE * ROOM] };
        let room = physical(card.room.as_mut_ptr() as usize)?;
        for i in 0..SIZE {
            card.arriving.put(i, room + (i * ROOM) as u64, ROOM, FOR_DEVICE);
            card.arriving.ask(i);
        }
        Some(card)
    }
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
        let Some(address) = physical(data.as_ptr() as usize) else { return };
        self.leaving.put(0, address, data.len(), 0);
        self.leaving.ask(0);
        self.leaving.wait();
    }
}

fn random(device: Device, out: &mut [u8]) -> Option<()> {
    device.start(0)?;
    let mut queue = Queue::new(&device, 0)?;
    device.go();
    let mut room = vec![0; out.len()];
    let address = physical(room.as_mut_ptr() as usize)?;
    let mut have = 0;
    // It may give fewer than it was asked for.
    while have < out.len() {
        queue.put(0, address, out.len() - have, FOR_DEVICE);
        queue.ask(0);
        let len = queue.wait()?.min(out.len() - have);
        for (to, from) in out[have..].iter_mut().zip(&room[..len]) {
            *to = unsafe { read_volatile(from) };
        }
        have += len;
    }
    Some(())
}
