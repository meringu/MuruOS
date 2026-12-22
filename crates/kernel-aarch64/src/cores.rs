//! Starts the other cores, which then run programs

use crate::platform::p;
use alloc::vec::Vec;
use core::arch::asm;
use core::ptr::write_volatile;
use muru_core::cores::{Cores, MOST};

/// The other cores. They wait for an event.
pub static CORES: Cores = Cores::new(|| unsafe { asm!("dsb ish", "sev") });

const STACK: usize = 64 << 10;

/// Where each core has its stack. A core reads this before it has page tables, so it can't be in memory that is cleared at
/// the start.
#[no_mangle]
#[link_section = ".data"]
static mut STACKS: [usize; MOST] = [0; MOST];
/// Tells cores that wait in `boot` to go on.
#[no_mangle]
#[link_section = ".data"]
static mut ENTRY: usize = 0;

extern "C" {
    fn start_core();
}

/// Writes to memory itself, for cores that don't use their caches yet.
unsafe fn write_through(at: *mut usize, value: usize) {
    write_volatile(at, value);
    asm!("dc civac, {}", "dsb sy", in(reg) at);
}

/// Starts all cores that the board has, and waits until they are there.
pub fn start() {
    let mut started = 0;
    for core in 1..if p::PSCI { MOST } else { 4 } {
        let stack = Vec::leak(alloc::vec![0u128; STACK / 16]).as_ptr_range().end as usize;
        unsafe { write_through((&raw mut STACKS).cast::<usize>().add(core), stack) };
        if !start_one(core) {
            break;
        }
        started += 1;
    }
    unsafe {
        write_through(&raw mut ENTRY, start_core as *const () as usize);
        asm!("sev");
    }
    let until = crate::time::monotonic_ns() + 100_000_000;
    while CORES.count() < started && crate::time::monotonic_ns() < until {
        core::hint::spin_loop();
    }
}

fn start_one(core: usize) -> bool {
    let entry = start_core as *const () as usize;
    if p::PSCI {
        const CPU_ON: u64 = 0xC400_0003;
        let result: i64;
        // SMCCC lets a call change these registers.
        unsafe {
            asm!("hvc #0", inout("x0") CPU_ON => result, inout("x1") core => _, inout("x2") entry => _,
                inout("x3") 0 => _, lateout("x4") _, lateout("x5") _, lateout("x6") _, lateout("x7") _,
                lateout("x8") _, lateout("x9") _, lateout("x10") _, lateout("x11") _, lateout("x12") _,
                lateout("x13") _, lateout("x14") _, lateout("x15") _, lateout("x16") _, lateout("x17") _)
        };
        return result == 0;
    }
    // The firmware of a Raspberry Pi has a place for the address that each core waits for.
    unsafe { write_through(core::ptr::without_provenance_mut(0xd8 + 8 * core), entry) };
    true
}

#[no_mangle]
extern "C" fn core_main() -> ! {
    unsafe { crate::mmu::join() };
    CORES.serve(|| unsafe { asm!("wfe") });
    loop {
        unsafe { asm!("wfe") };
    }
}
