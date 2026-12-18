//! 80x25 VGA text mode console with a little ANSI (clear, home, erase-line).

const W: usize = 80;
const H: usize = 25;
const BUF: *mut u16 = 0xB8000 as *mut u16;
const ATTR: u16 = 0x0700;

pub struct Vga {
    col: usize,
    row: usize,
    esc: u8, // 0 none, 1 saw ESC, 2 in CSI
    arg: u32,
}

impl Vga {
    pub fn new() -> Self {
        let mut v = Vga { col: 0, row: 0, esc: 0, arg: 0 };
        v.clear();
        v
    }
    fn cell(&mut self, col: usize, row: usize, ch: u8) {
        unsafe { BUF.add(row * W + col).write_volatile(ATTR | ch as u16) }
    }
    fn clear(&mut self) {
        for r in 0..H {
            for c in 0..W {
                self.cell(c, r, b' ');
            }
        }
        self.col = 0;
        self.row = 0;
        self.cursor();
    }
    fn scroll(&mut self) {
        for r in 1..H {
            for c in 0..W {
                unsafe {
                    let v = BUF.add(r * W + c).read_volatile();
                    BUF.add((r - 1) * W + c).write_volatile(v);
                }
            }
        }
        for c in 0..W {
            self.cell(c, H - 1, b' ');
        }
        self.row = H - 1;
    }
    fn newline(&mut self) {
        self.col = 0;
        self.row += 1;
        if self.row >= H {
            self.scroll();
        }
    }
    fn cursor(&self) {
        let pos = (self.row * W + self.col) as u16;
        unsafe {
            crate::io::outb(0x3D4, 0x0F);
            crate::io::outb(0x3D5, (pos & 0xFF) as u8);
            crate::io::outb(0x3D4, 0x0E);
            crate::io::outb(0x3D5, (pos >> 8) as u8);
        }
    }
    pub fn write(&mut self, data: &[u8]) {
        for &b in data {
            self.put(b);
        }
        self.cursor();
    }
    fn put(&mut self, b: u8) {
        match self.esc {
            1 => {
                self.esc = if b == b'[' { 2 } else { 0 };
                self.arg = 0;
                return;
            }
            2 => {
                if b.is_ascii_digit() {
                    self.arg = self.arg * 10 + (b - b'0') as u32;
                } else if b != b';' {
                    match b {
                        b'J' if self.arg == 2 => self.clear(),
                        b'H' => {
                            self.col = 0;
                            self.row = 0;
                        }
                        b'K' => {
                            for c in self.col..W {
                                self.cell(c, self.row, b' ');
                            }
                        }
                        _ => {}
                    }
                    self.esc = 0;
                }
                return;
            }
            _ => {}
        }
        match b {
            0x1b => self.esc = 1,
            b'\n' => self.newline(),
            b'\r' => self.col = 0,
            0x08 => self.col = self.col.saturating_sub(1),
            b'\t' => {
                let next = ((self.col / 8 + 1) * 8).min(W - 1);
                while self.col < next {
                    self.cell(self.col, self.row, b' ');
                    self.col += 1;
                }
            }
            b if b < 0x20 => {}
            b => {
                if self.col >= W {
                    self.newline();
                }
                self.cell(self.col, self.row, if b < 0x7f { b } else { b'?' });
                self.col += 1;
            }
        }
    }
}
