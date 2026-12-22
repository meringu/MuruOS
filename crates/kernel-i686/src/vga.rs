//! 80x25 VGA text mode.

use crate::io::outb;
use muru_core::console::{Screen, Style, COLOURS, PLAIN};

const COLUMNS: usize = 80;
const ROWS: usize = 25;
const BUF: *mut u16 = 0xB8000 as *mut u16;

pub struct Vga;

impl Vga {
    /// Gives the screen the colours that the framebuffer has.
    pub fn new() -> Vga {
        for (n, colour) in COLOURS.iter().enumerate() {
            let n = swapped(n as u8);
            // Where the BIOS left each colour in the palette
            let place = if n == 6 {
                0x14
            } else if n < 8 {
                n
            } else {
                n + 0x30
            };
            unsafe {
                outb(0x3C8, place);
                colour.iter().for_each(|part| outb(0x3C9, part >> 2));
            }
        }
        Vga
    }
}

/// Red and blue have each other's place in the number of a colour.
fn swapped(n: u8) -> u8 {
    n & 0b1010 | (n & 1) << 2 | (n >> 2) & 1
}

impl Screen for Vga {
    fn size(&self) -> (usize, usize) {
        (COLUMNS, ROWS)
    }

    fn draw(&mut self, col: usize, row: usize, c: char, style: Style) {
        let colour = swapped(style.colour) as u16;
        // A bright background would blink.
        let colours = if style.inverse { (colour & 7) << 12 } else { colour << 8 };
        // Other letters aren't where Unicode has them.
        let letter = if c.is_ascii() { c as u16 } else { b'?' as u16 };
        unsafe { BUF.add(row * COLUMNS + col).write_volatile(colours | letter) }
    }

    fn scroll(&mut self) {
        for at in 0..(ROWS - 1) * COLUMNS {
            unsafe { BUF.add(at).write_volatile(BUF.add(at + COLUMNS).read_volatile()) }
        }
        (0..COLUMNS).for_each(|col| self.draw(col, ROWS - 1, ' ', PLAIN));
    }

    fn cursor(&mut self, col: usize, row: usize) {
        let place = (row * COLUMNS + col) as u16;
        unsafe {
            outb(0x3D4, 0x0F);
            outb(0x3D5, place as u8);
            outb(0x3D4, 0x0E);
            outb(0x3D5, (place >> 8) as u8);
        }
    }
}
