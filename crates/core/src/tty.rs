//! Line discipline for the console: echo, backspace, Ctrl-C and Ctrl-D.
//!
//! Programs read whole lines, unless one asked for single keys (as the shell does, to edit lines itself).

use alloc::collections::VecDeque;
use alloc::vec::Vec;

/// Ctrl-D
const END: u8 = 4;

/// What a key does to the programs that run
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Press {
    /// Ctrl-C
    End,
    /// Ctrl-Z
    Stop,
}

#[derive(Default)]
pub struct Tty {
    /// The line being typed.
    line: Vec<u8>,
    /// What programs can read. In a line that was read as a whole, `END` is the end of the input.
    ready: VecDeque<u8>,
    single_keys: bool,
    /// Where an escape sequence is: 0 outside, 1 after ESC, 2 after `ESC [`.
    escape: u8,
}

impl Tty {
    /// Keys that were pressed before the change are treated as if they came after it. True for a Ctrl-C among them.
    pub fn set_single_keys(&mut self, on: bool, shown: &mut Vec<u8>) -> bool {
        if on == self.single_keys {
            return false;
        }
        self.single_keys = on;
        if on {
            let started = self.line.clone();
            while !self.line.is_empty() {
                self.erase(shown);
            }
            self.ready.extend(started);
            return false;
        }
        let early = core::mem::take(&mut self.ready);
        // The shell shows whole lines when it gets to them.
        let mut stop = false;
        for key in early {
            stop |= self.feed(key, &mut Vec::new()) == Some(Press::End);
        }
        if stop {
            shown.extend_from_slice(b"^C\n");
        }
        shown.extend_from_slice(&self.line);
        stop
    }

    pub fn single_keys(&self) -> bool {
        self.single_keys
    }

    /// Handles a key. What the terminal shows for it goes to `shown`.
    pub fn feed(&mut self, key: u8, shown: &mut Vec<u8>) -> Option<Press> {
        if self.single_keys {
            self.ready.push_back(key);
            return None;
        }
        match (self.escape, key) {
            (1, _) => {
                self.escape = if key == b'[' { 2 } else { 0 };
                return None;
            }
            (2, _) => {
                if (0x40..=0x7e).contains(&key) {
                    self.escape = 0;
                }
                return None;
            }
            _ => {}
        }
        match key {
            b'\r' | b'\n' => {
                shown.extend_from_slice(b"\n");
                self.ready.extend(self.line.drain(..));
                self.ready.push_back(b'\n');
            }
            0x7f | 0x08 => self.erase(shown),
            0x15 => {
                while !self.line.is_empty() {
                    self.erase(shown);
                }
            }
            END if self.line.is_empty() => self.ready.push_back(END),
            END => self.ready.extend(self.line.drain(..)),
            0x03 => {
                shown.extend_from_slice(b"^C\n");
                self.line.clear();
                self.ready.clear();
                return Some(Press::End);
            }
            0x1a => {
                shown.extend_from_slice(b"^Z\n");
                self.line.clear();
                return Some(Press::Stop);
            }
            0x1b => self.escape = 1,
            b'\t' | 0x20.. => {
                self.line.push(key);
                shown.extend_from_slice(&[key]);
            }
            _ => {}
        }
        None
    }

    /// Removes the last letter, which can be several bytes.
    fn erase(&mut self, shown: &mut Vec<u8>) {
        while let Some(b) = self.line.pop() {
            if b & 0xc0 != 0x80 {
                shown.extend_from_slice(b"\x08 \x08");
                break;
            }
        }
    }

    /// How much there is to read, or `None` if reading would have to wait
    pub fn ready(&self) -> Option<usize> {
        (!self.ready.is_empty()).then_some(self.ready.len())
    }

    /// Reads what is there: `Some(0)` is the end of the input, `None` means that nothing has been typed yet.
    pub fn read(&mut self, buf: &mut [u8]) -> Option<usize> {
        if self.single_keys {
            // One at a time: what comes after a command is for that command, and not for the shell.
            *buf.first_mut()? = self.ready.pop_front()?;
            return Some(1);
        }
        if *self.ready.front()? == END {
            self.ready.pop_front();
            return Some(0);
        }
        let n = self.ready.iter().position(|&b| b == END).unwrap_or(self.ready.len()).min(buf.len());
        for (to, from) in buf.iter_mut().zip(self.ready.drain(..n)) {
            *to = from;
        }
        Some(n)
    }
}
