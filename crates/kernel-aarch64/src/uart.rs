//! PL011 UART.

use crate::platform::p;
use core::ptr::{read_volatile, write_volatile};

const DR: usize = 0x00;
const FR: usize = 0x18;
const IBRD: usize = 0x24;
const FBRD: usize = 0x28;
const LCRH: usize = 0x2C;
const CR: usize = 0x30;
const IMSC: usize = 0x38;
const ICR: usize = 0x44;

fn r(off: usize) -> u32 {
    unsafe { read_volatile((p::UART_BASE + off) as *const u32) }
}
fn w(off: usize, v: u32) {
    unsafe { write_volatile((p::UART_BASE + off) as *mut u32, v) }
}

/// `clock_hz` is the UART reference clock (only the Pi needs a programmed divisor).
pub fn init(clock_hz: Option<u32>) {
    if let Some(clk) = clock_hz {
        w(CR, 0);
        w(ICR, 0x7FF);
        // 115200 baud: divisor = clk / (16 * baud) in 16.6 fixed point.
        let div = ((clk as u64 * 4 + 57_600) / 115_200) as u32;
        w(IBRD, div >> 6);
        w(FBRD, div & 0x3F);
        w(LCRH, 0b11 << 5 | 1 << 4); // 8N1, FIFOs
        w(IMSC, 0);
        w(CR, (1 << 0) | (1 << 8) | (1 << 9)); // enable, TX, RX
    }
}

pub fn write_byte(b: u8) {
    while r(FR) & (1 << 5) != 0 {}
    w(DR, b as u32);
}

pub fn write(data: &[u8]) {
    for &b in data {
        if b == b'\n' {
            write_byte(b'\r');
        }
        write_byte(b);
    }
}

pub fn try_read() -> Option<u8> {
    if r(FR) & (1 << 4) == 0 {
        Some(r(DR) as u8)
    } else {
        None
    }
}
