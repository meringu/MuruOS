//! ARM generic timer.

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
