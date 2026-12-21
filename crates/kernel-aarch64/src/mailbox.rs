//! VideoCore mailbox (property channel): UART clock and the HDMI framebuffer. Raspberry Pi only.
//! Runs with the MMU off, so the message buffer is never cached.

use crate::platform::p;
use core::ptr::{read_volatile, write_volatile};

#[repr(C, align(16))]
struct Msg([u32; 36]);
static mut MSG: Msg = Msg([0; 36]);

fn reg(off: usize) -> *mut u32 {
    (p::MAILBOX_BASE + off) as *mut u32
}

/// Send the prepared message on the property channel and wait for the reply.
unsafe fn call() -> bool {
    let msg = &raw mut MSG;
    let addr = msg as usize as u32;
    while read_volatile(reg(0x18)) & 0x8000_0000 != 0 {}
    write_volatile(reg(0x20), (addr & !0xF) | 8);
    loop {
        while read_volatile(reg(0x18)) & 0x4000_0000 != 0 {}
        if read_volatile(reg(0x00)) == ((addr & !0xF) | 8) {
            return (*msg).0[1] == 0x8000_0000;
        }
    }
}

pub fn set_uart_clock(hz: u32) -> bool {
    unsafe {
        let m = &mut (*(&raw mut MSG)).0;
        m[..9].copy_from_slice(&[9 * 4, 0, 0x0003_8002, 12, 8, 2, hz, 0, 0]);
        call()
    }
}

pub struct Fb {
    pub addr: usize,
    pub size: usize,
    pub width: usize,
    pub height: usize,
    pub pitch: usize,
    pub rgb: bool,
}

pub fn framebuffer(w: u32, h: u32) -> Option<Fb> {
    unsafe {
        let m = &mut (*(&raw mut MSG)).0;
        let msg: [u32; 30] = [
            30 * 4,
            0,
            0x0004_8003,
            8,
            8,
            w,
            h, // physical size
            0x0004_8004,
            8,
            8,
            w,
            h, // virtual size
            0x0004_8005,
            4,
            4,
            32, // depth
            0x0004_8006,
            4,
            4,
            1, // pixel order: RGB
            0x0004_0001,
            8,
            8,
            4096,
            0, // allocate (reply: address, size)
            0x0004_0008,
            4,
            4,
            0, // pitch
            0,
        ];
        m[..30].copy_from_slice(&msg);
        if !call() {
            return None;
        }
        let addr = (m[23] & 0x3FFF_FFFF) as usize;
        if addr == 0 {
            return None;
        }
        Some(Fb {
            addr,
            size: m[24] as usize,
            width: m[5] as usize,
            height: m[6] as usize,
            pitch: m[28] as usize,
            rgb: m[19] == 1,
        })
    }
}
