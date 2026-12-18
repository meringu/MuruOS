//! 16550 UART on COM1.
use crate::io::{inb, outb};
const BASE: u16 = 0x3F8;

pub fn init() {
    unsafe {
        outb(BASE + 1, 0x00);
        outb(BASE + 3, 0x80);
        outb(BASE, 0x01);
        outb(BASE + 1, 0x00);
        outb(BASE + 3, 0x03);
        outb(BASE + 2, 0xC7);
        outb(BASE + 4, 0x0B);
    }
}
fn lsr() -> u8 {
    unsafe { inb(BASE + 5) }
}
pub fn write_byte(b: u8) {
    for _ in 0..100_000 {
        let s = lsr();
        if s == 0xFF || s & 0x20 != 0 {
            break;
        }
    }
    unsafe { outb(BASE, b) }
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
    let s = lsr();
    if s != 0xFF && s & 1 != 0 {
        Some(unsafe { inb(BASE) })
    } else {
        None
    }
}
