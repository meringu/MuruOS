//! ARM generic timer, the date, and random numbers from the processor.

use crate::platform::p;

pub fn freq() -> u64 {
    let f: u64;
    unsafe { core::arch::asm!("mrs {}, cntfrq_el0", out(reg) f) };
    if f == 0 {
        62_500_000
    } else {
        f
    }
}

pub fn count() -> u64 {
    let c: u64;
    unsafe { core::arch::asm!("isb", "mrs {}, cntpct_el0", out(reg) c) };
    c
}

pub fn monotonic_ns() -> u64 {
    (count() as u128 * 1_000_000_000 / freq() as u128) as u64
}

/// Nanoseconds since 1970, or 0 if the board has no clock that runs while it is off
pub fn date() -> u64 {
    match p::DATE_BASE {
        0 => 0,
        base => unsafe { core::ptr::read_volatile(base as *const u32) as u64 * 1_000_000_000 },
    }
}

/// Fills `out` with numbers from the processor. False if it can't make any, as on both boards.
pub fn random(out: &mut [u8]) -> bool {
    let features: u64;
    unsafe { core::arch::asm!("mrs {}, id_aa64isar0_el1", out(reg) features) };
    if features >> 60 == 0 {
        return false;
    }
    out.chunks_mut(8).all(|part| {
        let (n, failed): (u64, u64);
        // RNDR, by its number, because older processors don't have it
        unsafe { core::arch::asm!("mrs {}, s3_3_c2_c4_0", "cset {}, eq", out(reg) n, out(reg) failed) };
        part.copy_from_slice(&n.to_le_bytes()[..part.len()]);
        failed == 0
    })
}
