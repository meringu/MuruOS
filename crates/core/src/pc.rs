//! The clocks of a PC, and the random numbers that its processor makes

use crate::port::{read8, write8};
#[cfg(target_arch = "x86")]
use core::arch::x86 as arch;
#[cfg(target_arch = "x86_64")]
use core::arch::x86_64 as arch;

/// Counts what the processor counts, from the start of the machine. The date is from the battery clock.
pub struct Clock {
    /// What the processor counts in a second, and what it had counted when this was made
    rate: u64,
    start: u64,
    /// Nanoseconds since 1970 at that moment
    date: u64,
}

const SECOND: u64 = 1_000_000_000;

pub fn ticks() -> u64 {
    unsafe { arch::_rdtsc() }
}

impl Clock {
    pub fn start() -> Clock {
        // The old timer of the PC runs at a known rate. It counts to a 50th of a second, which shows how fast the processor counts.
        const RATE: u32 = 1_193_182;
        let count = (RATE / 50) as u16;
        write8(0x61, read8(0x61) & !2 | 1);
        write8(0x43, 0xb0);
        write8(0x42, count as u8);
        write8(0x42, (count >> 8) as u8);
        // It starts when this bit goes up.
        let gate = read8(0x61) & !1;
        write8(0x61, gate);
        write8(0x61, gate | 1);
        let before = ticks();
        for _ in 0..50_000_000 {
            if read8(0x61) & 0x20 != 0 {
                break;
            }
        }
        let rate = (ticks() - before) * 50;
        // Less than 100 MHz can't be right.
        let rate = if rate < 100_000_000 { 2_000_000_000 } else { rate };
        Clock { rate, start: ticks(), date: battery_clock() * SECOND }
    }

    pub fn monotonic_ns(&self) -> u64 {
        let ticks = ticks().saturating_sub(self.start);
        let (seconds, rest) = (ticks / self.rate, ticks % self.rate);
        seconds * SECOND + rest * SECOND / self.rate
    }

    pub fn realtime_ns(&self) -> u64 {
        self.date + self.monotonic_ns()
    }
}

/// Fills `out` with numbers from the processor. False if it can't make any.
pub fn random(out: &mut [u8]) -> bool {
    #[target_feature(enable = "rdrand")]
    fn number() -> Option<u32> {
        let mut n = 0;
        // The manual says that ten times is enough.
        (0..10).any(|_| arch::_rdrand32_step(&mut n) == 1).then_some(n)
    }
    if arch::__cpuid(1).ecx >> 30 & 1 == 0 {
        return false;
    }
    out.chunks_mut(4).all(|part| match unsafe { number() } {
        Some(n) => {
            part.copy_from_slice(&n.to_le_bytes()[..part.len()]);
            true
        }
        None => false,
    })
}

/// Seconds since 1970
fn battery_clock() -> u64 {
    fn get(at: u8) -> u8 {
        write8(0x70, at);
        read8(0x71)
    }
    let all = || [0, 2, 4, 7, 8, 9].map(get);
    // While it changes, it gives nonsense. Two answers that are the same are right.
    let mut last = all();
    for _ in 0..1000 {
        let next = all();
        if next == last {
            break;
        }
        last = next;
    }
    let [second, minute, hour, day, month, year] = last;
    let form = get(0x0b);
    let number = |n: u8| if form & 4 == 0 { (n & 15) + (n >> 4) * 10 } else { n } as u64;
    let mut hours = number(hour & 0x7f);
    if form & 2 == 0 {
        hours = hours % 12 + if hour & 0x80 != 0 { 12 } else { 0 };
    }
    let days = days(2000 + number(year), number(month), number(day));
    days * 86400 + hours * 3600 + number(minute) * 60 + number(second)
}

/// Days from 1970 to a date
fn days(year: u64, month: u64, day: u64) -> u64 {
    // The year starts in March, so that February with its changing length is at the end.
    let (year, month) = if month <= 2 { (year - 1, month + 9) } else { (year, month - 3) };
    year * 365 + year / 4 - year / 100 + year / 400 + (153 * month + 2) / 5 + day - 719469
}

#[cfg(test)]
mod tests {
    #[test]
    fn dates() {
        assert_eq!(super::days(1970, 1, 1), 0);
        assert_eq!(super::days(2000, 2, 29), 11016);
        assert_eq!(super::days(2026, 12, 22), 20809);
    }
}
