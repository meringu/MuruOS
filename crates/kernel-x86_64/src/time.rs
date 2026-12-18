//! TSC-based monotonic clock (calibrated against the PIT) and the CMOS real-time clock.

use core::arch::x86_64::{__cpuid, _rdtsc};
use x86_64::instructions::port::Port;

static mut TSC_PER_US: u64 = 2000;
static mut BOOT_TSC: u64 = 0;
static mut BOOT_UNIX_NS: u64 = 0;
static mut RNG: u64 = 0x9E37_79B9_7F4A_7C15;
static mut HAS_RDRAND: bool = false;

pub fn init() {
    unsafe {
        // PIT channel 2, one-shot, 10 ms.
        let mut gate = Port::<u8>::new(0x61);
        let mut cmd = Port::<u8>::new(0x43);
        let mut ch2 = Port::<u8>::new(0x42);
        let g = gate.read();
        gate.write((g & !0x02) | 0x01);
        cmd.write(0xB0);
        let count: u16 = 11932;
        ch2.write((count & 0xFF) as u8);
        ch2.write((count >> 8) as u8);
        // Pulse the gate to start counting.
        let g = gate.read() & !0x01;
        gate.write(g);
        gate.write(g | 0x01);
        let t0 = _rdtsc();
        let mut spins = 0u32;
        while gate.read() & 0x20 == 0 && spins < 50_000_000 {
            spins += 1;
        }
        let t1 = _rdtsc();
        let per_us = (t1 - t0) / 10_000;
        if per_us > 100 {
            TSC_PER_US = per_us;
        }
        BOOT_TSC = _rdtsc();
        BOOT_UNIX_NS = rtc_unix_secs() * 1_000_000_000;
        HAS_RDRAND = (__cpuid(1).ecx >> 30) & 1 == 1;
        RNG ^= _rdtsc();
    }
}

pub fn monotonic_ns() -> u64 {
    unsafe { (_rdtsc() - BOOT_TSC) / TSC_PER_US * 1000 }
}

pub fn realtime_ns() -> u64 {
    unsafe { BOOT_UNIX_NS + monotonic_ns() }
}

pub fn random(buf: &mut [u8]) {
    for chunk in buf.chunks_mut(8) {
        let v = unsafe {
            let mut r: u64 = 0;
            if HAS_RDRAND && core::arch::x86_64::_rdrand64_step(&mut r) == 1 {
                r
            } else {
                // xorshift64*, mixed with the cycle counter.
                RNG ^= RNG >> 12;
                RNG ^= RNG << 25;
                RNG ^= RNG >> 27;
                RNG ^= _rdtsc();
                RNG.wrapping_mul(0x2545_F491_4F6C_DD1D)
            }
        };
        chunk.copy_from_slice(&v.to_le_bytes()[..chunk.len()]);
    }
}

fn cmos(reg: u8) -> u8 {
    unsafe {
        Port::<u8>::new(0x70).write(reg);
        Port::<u8>::new(0x71).read()
    }
}

fn rtc_unix_secs() -> u64 {
    let mut guard = 0;
    while cmos(0x0A) & 0x80 != 0 && guard < 1_000_000 {
        guard += 1;
    }
    let (mut s, mut m, mut h, mut d, mut mo, mut y) = (cmos(0), cmos(2), cmos(4), cmos(7), cmos(8), cmos(9));
    let b = cmos(0x0B);
    if b & 4 == 0 {
        let bcd = |v: u8| (v & 0x0F) + (v >> 4) * 10;
        let pm = h & 0x80;
        s = bcd(s);
        m = bcd(m);
        h = bcd(h & 0x7F) | pm;
        d = bcd(d);
        mo = bcd(mo);
        y = bcd(y);
    }
    if b & 2 == 0 && h & 0x80 != 0 {
        h = ((h & 0x7F) + 12) % 24;
    }
    let year = 2000 + y as i64;
    // Days from civil (Howard Hinnant).
    let (yy, mm) = if mo <= 2 { (year - 1, mo as i64 + 9) } else { (year, mo as i64 - 3) };
    let era = yy.div_euclid(400);
    let yoe = yy.rem_euclid(400);
    let doy = (153 * mm + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    (days * 86400 + h as i64 * 3600 + m as i64 * 60 + s as i64).max(0) as u64
}
