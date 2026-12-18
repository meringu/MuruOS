//! Line discipline for the console: echo, backspace, history, Ctrl-C / Ctrl-D.

use crate::host::Host;
use alloc::string::String;
use alloc::vec::Vec;

#[derive(Default)]
pub struct History {
    lines: Vec<String>,
}

impl History {
    pub fn push(&mut self, line: &str) {
        if !line.trim().is_empty() && self.lines.last().map(|l| l.as_str()) != Some(line) {
            self.lines.push(line.into());
        }
    }
}

fn read_byte(host: &mut dyn Host) -> u8 {
    let mut b = [0u8; 1];
    loop {
        if host.console_read(&mut b) == 1 {
            return b[0];
        }
    }
}

fn erase(host: &mut dyn Host, line: &[u8]) {
    for &b in line {
        if b & 0xC0 != 0x80 {
            host.console_write(b"\x08 \x08");
        }
    }
}

/// Read one line. `None` means end of input (Ctrl-D on an empty line).
/// A cancelled line (Ctrl-C) comes back empty.
pub fn read_line(host: &mut dyn Host, mut history: Option<&mut History>) -> Option<String> {
    let mut line: Vec<u8> = Vec::new();
    // Index into history while browsing; `lines.len()` means "the line being typed".
    let mut browse = history.as_ref().map_or(0, |h| h.lines.len());
    let mut typed: Vec<u8> = Vec::new();
    loop {
        match read_byte(host) {
            b'\r' | b'\n' => {
                host.console_write(b"\n");
                return Some(String::from_utf8_lossy(&line).into_owned());
            }
            0x7f | 0x08 => {
                while let Some(b) = line.pop() {
                    if b & 0xC0 != 0x80 {
                        host.console_write(b"\x08 \x08");
                        break;
                    }
                }
            }
            0x04 if line.is_empty() => return None,
            0x03 => {
                host.console_write(b"^C\n");
                return Some(String::new());
            }
            0x15 => {
                erase(host, &line);
                line.clear();
            }
            0x0c => host.console_write(b"\x1b[2J\x1b[H"),
            0x1b => {
                if read_byte(host) != b'[' {
                    continue;
                }
                let key = read_byte(host);
                if let (Some(h), b'A' | b'B') = (history.as_deref_mut(), key) {
                    if browse == h.lines.len() {
                        typed = line.clone();
                    }
                    if key == b'A' && browse > 0 {
                        browse -= 1;
                    } else if key == b'B' && browse < h.lines.len() {
                        browse += 1;
                    } else {
                        continue;
                    }
                    erase(host, &line);
                    line = if browse == h.lines.len() { typed.clone() } else { h.lines[browse].clone().into_bytes() };
                    host.console_write(&line);
                } else if key.is_ascii_digit() {
                    // Sequences like ESC [ 3 ~ (Delete): swallow up to the final byte.
                    while !(0x40..=0x7e).contains(&read_byte(host)) {}
                }
            }
            b if b >= 0x20 => {
                line.push(b);
                host.console_write(&[b]);
            }
            _ => {}
        }
    }
}
