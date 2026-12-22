//! The memory that devices use

use alloc::alloc::{alloc_zeroed, handle_alloc_error, Layout};
use core::sync::atomic::{fence, AtomicUsize, Ordering};

pub const PAGE: usize = 4096;

/// Where the memory is that the kernel gives out: its address here, how long it is, and by how much its physical address is
/// lower. A kernel for which both are the same doesn't set it.
static START: AtomicUsize = AtomicUsize::new(0);
static LEN: AtomicUsize = AtomicUsize::new(usize::MAX);
static LOWER: AtomicUsize = AtomicUsize::new(0);

pub fn set(start: usize, len: usize, physical: usize) {
    START.store(start, Ordering::Relaxed);
    LEN.store(len, Ordering::Relaxed);
    LOWER.store(start - physical, Ordering::Relaxed);
}

/// The address that a device uses for this one. `None` if it isn't in the memory that the kernel gives out.
pub fn physical(address: usize) -> Option<u64> {
    let at = address.checked_sub(START.load(Ordering::Relaxed))?;
    (at < LEN.load(Ordering::Relaxed)).then(|| (address - LOWER.load(Ordering::Relaxed)) as u64)
}

/// Makes what was written to memory visible to a device, before it is told to look.
pub fn finish_writes() {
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

/// Whole pages that a device reads or writes. It has their address, so they stay for as long as the machine is on.
#[derive(Clone, Copy)]
pub struct Shared {
    start: *mut u8,
    len: usize,
}

impl Shared {
    pub fn new(pages: usize) -> Shared {
        let len = pages * PAGE;
        let layout = Layout::from_size_align(len, PAGE).unwrap();
        let start = unsafe { alloc_zeroed(layout) };
        if start.is_null() {
            handle_alloc_error(layout);
        }
        Shared { start, len }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The address of this byte for the device
    pub fn address(&self, at: usize) -> u64 {
        physical(self.start as usize + at).expect("it is in the memory that the kernel gives out")
    }

    pub fn get<T: Copy>(&self, at: usize) -> T {
        assert!(at + size_of::<T>() <= self.len && at.is_multiple_of(align_of::<T>()));
        unsafe { self.start.add(at).cast::<T>().read_volatile() }
    }

    pub fn set<T: Copy>(&self, at: usize, value: T) {
        assert!(at + size_of::<T>() <= self.len && at.is_multiple_of(align_of::<T>()));
        unsafe { self.start.add(at).cast::<T>().write_volatile(value) }
    }

    pub fn copy_to(&self, at: usize, out: &mut [u8]) {
        assert!(at + out.len() <= self.len);
        fence(Ordering::SeqCst);
        unsafe { self.start.add(at).copy_to_nonoverlapping(out.as_mut_ptr(), out.len()) }
    }

    pub fn copy_from(&self, at: usize, data: &[u8]) {
        assert!(at + data.len() <= self.len);
        unsafe { self.start.add(at).copy_from_nonoverlapping(data.as_ptr(), data.len()) }
        fence(Ordering::SeqCst);
    }
}

/// The registers of a device
#[derive(Clone, Copy)]
pub struct Registers(usize);

impl Registers {
    /// `at` is where the kernel sees them.
    pub const fn new(at: usize) -> Registers {
        Registers(at)
    }

    pub fn get(&self, at: usize) -> u32 {
        unsafe { ((self.0 + at) as *const u32).read_volatile() }
    }

    pub fn set(&self, at: usize, value: u32) {
        unsafe { ((self.0 + at) as *mut u32).write_volatile(value) }
    }

    /// Two of them, the lower half first
    pub fn set_long(&self, at: usize, value: u64) {
        self.set(at, value as u32);
        self.set(at + 4, (value >> 32) as u32);
    }

    /// Waits until these bits have this value. False if that takes too long, which is some seconds.
    pub fn wait(&self, at: usize, bits: u32, value: u32) -> bool {
        (0..20_000_000).any(|_| {
            core::hint::spin_loop();
            self.get(at) & bits == value
        })
    }
}

/// Makes registers at a physical address readable. `None` if they are where a 32-bit kernel can't read.
#[cfg(target_arch = "x86")]
pub fn registers(address: u64, _len: usize) -> Option<Registers> {
    usize::try_from(address).ok().map(Registers)
}

/// Makes registers at a physical address readable. The boot loader has mapped the first 4 GB. Those above it get pages of
/// 2 MB in a part of the address space that nothing else uses.
#[cfg(target_arch = "x86_64")]
pub fn registers(address: u64, len: usize) -> Option<Registers> {
    const PRESENT: u64 = 1;
    const WRITE: u64 = 2;
    const NO_CACHE: u64 = 0x18;
    const LARGE: u64 = 0x80;
    const ADDRESS: u64 = 0x000f_ffff_ffff_f000;
    const STEP: u64 = 2 << 20;
    /// Where the next ones go. 0 before the first.
    static NEXT: AtomicUsize = AtomicUsize::new(0);

    let offset = LOWER.load(Ordering::Relaxed);
    if address + len as u64 <= 4 << 30 {
        return Some(Registers(offset + address as usize));
    }
    let entry = |table: u64, n: usize| ((offset as u64 + (table & ADDRESS)) as usize + n * 8) as *mut u64;
    let top: u64;
    unsafe { core::arch::asm!("mov {}, cr3", out(reg) top) };
    if NEXT.load(Ordering::Relaxed) == 0 {
        // The upper half of the addresses, whose first 16 bits are ones
        let free = (256..512).find(|&n| unsafe { entry(top, n).read_volatile() } == 0)?;
        NEXT.store(0xffff << 48 | free << 39, Ordering::Relaxed);
    }
    let first = address & !(STEP - 1);
    let pages = (address + len as u64 - first).div_ceil(STEP);
    let start = NEXT.fetch_add((pages * STEP) as usize, Ordering::Relaxed);
    for page in 0..pages {
        let here = start + (page * STEP) as usize;
        let mut table = top;
        for shift in [39, 30] {
            let place = entry(table, here >> shift & 511);
            unsafe {
                if place.read_volatile() & PRESENT == 0 {
                    place.write_volatile(Shared::new(1).address(0) | PRESENT | WRITE);
                }
                table = place.read_volatile();
            }
        }
        unsafe {
            entry(table, here >> 21 & 511).write_volatile((first + page * STEP) | PRESENT | WRITE | NO_CACHE | LARGE)
        };
    }
    finish_writes();
    Some(Registers(start + (address - first) as usize))
}
