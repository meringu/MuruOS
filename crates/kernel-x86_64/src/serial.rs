//! 16550 UART on COM1.

use x86_64::instructions::port::Port;

const BASE: u16 = 0x3F8;

pub fn init() {
    unsafe {
        let mut p = |off: u16| Port::<u8>::new(BASE + off);
        p(1).write(0x00); // no interrupts
        p(3).write(0x80); // DLAB
        p(0).write(0x01); // 115200 baud
        p(1).write(0x00);
        p(3).write(0x03); // 8N1
        p(2).write(0xC7); // FIFO
        p(4).write(0x0B);
    }
}

fn lsr() -> u8 {
    unsafe { Port::<u8>::new(BASE + 5).read() }
}

pub fn write_byte(b: u8) {
    // A missing UART reads 0xFF; do not spin forever on it.
    for _ in 0..100_000 {
        let s = lsr();
        if s == 0xFF || s & 0x20 != 0 {
            break;
        }
    }
    unsafe { Port::<u8>::new(BASE).write(b) }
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
        Some(unsafe { Port::<u8>::new(BASE).read() })
    } else {
        None
    }
}
