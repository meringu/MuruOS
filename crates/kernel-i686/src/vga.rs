//! 80x25 VGA text mode.

use crate::io::outb;
use muru_core::console::Screen;

const COLUMNS: usize = 80;
const ROWS: usize = 25;
const BUF: *mut u16 = 0xB8000 as *mut u16;

pub struct Vga;

impl Screen for Vga {
    fn size(&self) -> (usize, usize) {
        (COLUMNS, ROWS)
    }

    fn draw(&mut self, col: usize, row: usize, c: char, inverse: bool) {
        let colours = if inverse { 0x7000 } else { 0x0700 };
        // Other letters aren't where Unicode has them.
        let letter = if c.is_ascii() { c as u16 } else { b'?' as u16 };
        unsafe { BUF.add(row * COLUMNS + col).write_volatile(colours | letter) }
    }

    fn scroll(&mut self) {
        for at in 0..(ROWS - 1) * COLUMNS {
            unsafe { BUF.add(at).write_volatile(BUF.add(at + COLUMNS).read_volatile()) }
        }
        (0..COLUMNS).for_each(|col| self.draw(col, ROWS - 1, ' ', false));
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
