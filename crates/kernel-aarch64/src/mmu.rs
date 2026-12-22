//! Identity-mapped MMU setup. With the MMU off every access is device memory, which makes atomics
//! (and so spin locks) and unaligned accesses fault; we need it on before doing real work.

use crate::platform::p;

const GIB: usize = 1 << 30;
const MIB2: usize = 2 << 20;

#[repr(C, align(4096))]
struct Table([u64; 512]);

static mut L1: Table = Table([0; 512]);
static mut L2: [Table; 4] = [const { Table([0; 512]) }; 4];

const ATTR_DEVICE: u64 = 0;
const ATTR_NORMAL: u64 = 1;
const ATTR_NC: u64 = 2;

fn block(addr: usize, attr: u64) -> u64 {
    let sh = if attr == ATTR_DEVICE { 2 } else { 3 }; // outer / inner shareable
    let xn = if attr == ATTR_DEVICE { (1 << 53) | (1 << 54) } else { 0 };
    addr as u64 | 0b01 | (attr << 2) | (sh << 8) | (1 << 10) | xn
}

/// `nc` is an optional [start, end) range that must be mapped non-cacheable (a GPU framebuffer).
pub unsafe fn enable(nc: Option<(usize, usize)>) {
    let l1 = &raw mut L1;
    let l2 = &raw mut L2;
    for g in 0..4 {
        let t = &mut (*l2)[g];
        for (i, entry) in t.0.iter_mut().enumerate() {
            let addr = g * GIB + i * MIB2;
            let attr = if p::is_device(addr) {
                ATTR_DEVICE
            } else if nc.is_some_and(|(s, e)| addr + MIB2 > s && addr < e) {
                ATTR_NC
            } else {
                ATTR_NORMAL
            };
            *entry = block(addr, attr);
        }
        (*l1).0[g] = t as *const Table as u64 | 0b11;
    }
    join();
}

/// Turns on the MMU of a core with the tables that `enable` made.
pub unsafe fn join() {
    // Anything above 4 GiB stays unmapped; the kernel does not use it.
    let mair: u64 = (0xFF << 8) | (0x44 << 16);
    let tcr: u64 = 25 // T0SZ: 39-bit VA
        | (1 << 8) | (1 << 10) | (3 << 12) // WB cacheable, inner shareable walks
        | (2 << 32) // 40-bit PA
        | (1 << 23); // no TTBR1 walks
    core::arch::asm!(
        "msr mair_el1, {mair}",
        "msr tcr_el1, {tcr}",
        "msr ttbr0_el1, {ttbr}",
        "isb",
        "tlbi vmalle1",
        "dsb nsh",
        "isb",
        "mrs {t}, sctlr_el1",
        "orr {t}, {t}, #(1 << 0)",   // M
        "orr {t}, {t}, #(1 << 2)",   // C
        "orr {t}, {t}, #(1 << 12)",  // I
        "bic {t}, {t}, #(1 << 1)",   // A off
        "msr sctlr_el1, {t}",
        "isb",
        mair = in(reg) mair,
        tcr = in(reg) tcr,
        ttbr = in(reg) &raw const L1 as u64,
        t = out(reg) _,
    );
}
