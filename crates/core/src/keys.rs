//! The keyboard of a PC: turns what the keys send into the bytes that a terminal would send for them.

use alloc::collections::VecDeque;
use pc_keyboard::{layouts, DecodedKey, HandleControl, KeyCode, PS2Keyboard, ScancodeSet1};

pub struct Keys {
    keyboard: PS2Keyboard<layouts::Us104Key, ScancodeSet1>,
    ready: VecDeque<u8>,
}

impl Default for Keys {
    fn default() -> Self {
        let keyboard = PS2Keyboard::new(ScancodeSet1::new(), layouts::Us104Key, HandleControl::MapLettersToUnicode);
        Keys { keyboard, ready: VecDeque::new() }
    }
}

impl Keys {
    /// Takes a byte from the keyboard.
    pub fn feed(&mut self, code: u8) {
        let Ok(Some(event)) = self.keyboard.add_byte(code) else { return };
        let bytes: &[u8] = match self.keyboard.process_keyevent(event) {
            Some(DecodedKey::Unicode('\x7f')) => b"\x1b[3~",
            Some(DecodedKey::Unicode(c)) => {
                self.ready.extend(c.encode_utf8(&mut [0; 4]).as_bytes());
                return;
            }
            Some(DecodedKey::RawKey(key)) => match key {
                KeyCode::ArrowUp => b"\x1b[A",
                KeyCode::ArrowDown => b"\x1b[B",
                KeyCode::ArrowRight => b"\x1b[C",
                KeyCode::ArrowLeft => b"\x1b[D",
                KeyCode::Home => b"\x1b[H",
                KeyCode::End => b"\x1b[F",
                KeyCode::PageUp => b"\x1b[5~",
                KeyCode::PageDown => b"\x1b[6~",
                _ => return,
            },
            None => return,
        };
        self.ready.extend(bytes);
    }

    /// The next byte for the running program
    pub fn take(&mut self) -> Option<u8> {
        self.ready.pop_front()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    #[test]
    fn keys_become_bytes() {
        let mut keys = Keys::default();
        // a, delete, page down, ctrl with s, backspace
        for code in [0x1e, 0x9e, 0xe0, 0x53, 0xe0, 0xd3, 0xe0, 0x51, 0xe0, 0xd1, 0x1d, 0x1f, 0x9f, 0x9d, 0x0e, 0x8e] {
            keys.feed(code);
        }
        let got: Vec<u8> = std::iter::from_fn(|| keys.take()).collect();
        assert_eq!(got, b"a\x1b[3~\x1b[6~\x13\x08");
    }
}
