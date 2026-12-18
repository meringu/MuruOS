//! Keyboard (PS/2, polled) and serial input, merged into one byte stream.

use crate::serial;
use pc_keyboard::{layouts, DecodedKey, HandleControl, KeyCode, Keyboard, ScancodeSet1};
use x86_64::instructions::port::Port;

pub struct Input {
    kb: Keyboard<layouts::Us104Key, ScancodeSet1>,
    queue: [u8; 16],
    head: usize,
    len: usize,
}

impl Input {
    pub fn new() -> Self {
        // Drain anything the firmware left in the controller.
        for _ in 0..16 {
            if status() & 1 != 0 {
                unsafe { Port::<u8>::new(0x60).read() };
            }
        }
        Input {
            kb: Keyboard::new(ScancodeSet1::new(), layouts::Us104Key, HandleControl::MapLettersToUnicode),
            queue: [0; 16],
            head: 0,
            len: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.len < self.queue.len() {
                self.queue[(self.head + self.len) % self.queue.len()] = b;
                self.len += 1;
            }
        }
    }

    /// Poll the devices once; returns a byte if one is ready.
    pub fn poll(&mut self) -> Option<u8> {
        if self.len == 0 {
            if let Some(b) = serial::try_read() {
                // Terminals send CR for Enter; DEL for backspace is handled by the line editor.
                self.push(&[b]);
            } else if status() & 0x21 == 0x01 {
                // Output buffer full, and the byte is from the keyboard, not the mouse.
                let sc = unsafe { Port::<u8>::new(0x60).read() };
                if let Ok(Some(ev)) = self.kb.add_byte(sc) {
                    if let Some(key) = self.kb.process_keyevent(ev) {
                        match key {
                            DecodedKey::Unicode(c) => {
                                let mut b = [0u8; 4];
                                self.push(c.encode_utf8(&mut b).as_bytes());
                            }
                            DecodedKey::RawKey(k) => match k {
                                KeyCode::ArrowUp => self.push(b"\x1b[A"),
                                KeyCode::ArrowDown => self.push(b"\x1b[B"),
                                KeyCode::ArrowRight => self.push(b"\x1b[C"),
                                KeyCode::ArrowLeft => self.push(b"\x1b[D"),
                                _ => {}
                            },
                        }
                    }
                }
            }
        }
        if self.len > 0 {
            let b = self.queue[self.head];
            self.head = (self.head + 1) % self.queue.len();
            self.len -= 1;
            return Some(b);
        }
        None
    }
}

fn status() -> u8 {
    unsafe { Port::<u8>::new(0x64).read() }
}
