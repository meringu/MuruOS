//! Keyboard (PS/2, polled) and serial input, merged into one byte stream.

use crate::io::inb;
use crate::serial;
use muru_core::keys::Keys;

pub struct Input(Keys);

impl Input {
    pub fn new() -> Self {
        // Drain anything the firmware left in the controller.
        for _ in 0..16 {
            if status() & 1 != 0 {
                unsafe { inb(0x60) };
            }
        }
        Input(Keys::default())
    }

    /// Poll the devices once; returns a byte if one is ready.
    pub fn poll(&mut self) -> Option<u8> {
        self.0.take().or_else(serial::try_read).or_else(|| {
            // Output buffer full, and the byte is from the keyboard, not the mouse.
            if status() & 0x21 == 0x01 {
                self.0.feed(unsafe { inb(0x60) });
            }
            self.0.take()
        })
    }
}

fn status() -> u8 {
    unsafe { inb(0x64) }
}
