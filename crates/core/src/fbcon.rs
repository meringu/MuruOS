//! Text console on the linear framebuffer the bootloader hands over.

use noto_sans_mono_bitmap::{get_raster, get_raster_width, FontWeight, RasterHeight};

const HEIGHT: RasterHeight = RasterHeight::Size16;
const LINE_GAP: usize = 2;
const PAD: usize = 4;

/// Byte order of a pixel in the framebuffer. All of them are drawn as grey text on black.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PixelFormat {
    Rgb,
    Bgr,
    /// One byte per pixel.
    Gray,
}

pub struct Console {
    buf: &'static mut [u8],
    #[allow(dead_code)]
    width: usize,
    height: usize,
    stride: usize,
    bpp: usize,
    format: PixelFormat,
    cw: usize,
    ch: usize,
    col: usize,
    row: usize,
    cols: usize,
    rows: usize,
    esc: Esc,
    esc_buf: [u8; 8],
    esc_len: usize,
}

#[derive(PartialEq)]
enum Esc {
    None,
    Escape,
    Csi,
}

impl Console {
    /// `stride` is in pixels; `bpp` is bytes per pixel.
    pub fn new(
        buf: &'static mut [u8],
        width: usize,
        height: usize,
        stride: usize,
        bpp: usize,
        format: PixelFormat,
    ) -> Self {
        let cw = get_raster_width(FontWeight::Regular, HEIGHT);
        let ch = HEIGHT.val() + LINE_GAP;
        let mut c = Console {
            width,
            height,
            stride,
            bpp,
            format,
            buf,
            cw,
            ch,
            col: 0,
            row: 0,
            cols: (width.saturating_sub(2 * PAD)) / cw,
            rows: (height.saturating_sub(2 * PAD)) / ch,
            esc: Esc::None,
            esc_buf: [0; 8],
            esc_len: 0,
        };
        c.clear();
        c
    }

    pub fn clear(&mut self) {
        self.buf.fill(0);
        self.col = 0;
        self.row = 0;
    }

    fn put_pixel(&mut self, x: usize, y: usize, v: u8) {
        let off = (y * self.stride + x) * self.bpp;
        let Some(px) = self.buf.get_mut(off..off + self.bpp) else { return };
        match self.format {
            PixelFormat::Gray => px[0] = v,
            _ => px.fill(v),
        }
    }

    fn draw(&mut self, c: char) {
        let glyph = get_raster(c, FontWeight::Regular, HEIGHT).or_else(|| get_raster('?', FontWeight::Regular, HEIGHT));
        let Some(g) = glyph else { return };
        let (x0, y0) = (PAD + self.col * self.cw, PAD + self.row * self.ch);
        for (dy, line) in g.raster().iter().enumerate() {
            for (dx, &v) in line.iter().enumerate() {
                self.put_pixel(x0 + dx, y0 + dy, v);
            }
        }
    }

    fn erase_cell(&mut self, col: usize, row: usize) {
        let (x0, y0) = (PAD + col * self.cw, PAD + row * self.ch);
        for dy in 0..self.ch {
            for dx in 0..self.cw {
                self.put_pixel(x0 + dx, y0 + dy, 0);
            }
        }
    }

    fn scroll(&mut self) {
        let line_bytes = self.ch * self.stride * self.bpp;
        let total = self.height * self.stride * self.bpp;
        let top = PAD * self.stride * self.bpp;
        let used = (PAD + self.rows * self.ch).min(self.height) * self.stride * self.bpp;
        if used > top + line_bytes && used <= total {
            self.buf.copy_within(top + line_bytes..used, top);
            self.buf[used - line_bytes..used].fill(0);
        }
        self.row = self.rows - 1;
    }

    fn newline(&mut self) {
        self.col = 0;
        self.row += 1;
        if self.row >= self.rows {
            self.scroll();
        }
    }

    pub fn write(&mut self, data: &[u8]) {
        let text = core::str::from_utf8(data);
        match text {
            Ok(s) => s.chars().for_each(|c| self.put(c)),
            Err(_) => data.iter().for_each(|&b| self.put(b as char)),
        }
    }

    fn put(&mut self, c: char) {
        if self.rows == 0 || self.cols == 0 {
            return;
        }
        match self.esc {
            Esc::Escape => {
                self.esc = if c == '[' { Esc::Csi } else { Esc::None };
                self.esc_len = 0;
                return;
            }
            Esc::Csi => {
                if ('@'..='~').contains(&c) {
                    self.csi(c as u8);
                    self.esc = Esc::None;
                } else if self.esc_len < self.esc_buf.len() {
                    self.esc_buf[self.esc_len] = c as u8;
                    self.esc_len += 1;
                }
                return;
            }
            Esc::None => {}
        }
        match c {
            '\x1b' => self.esc = Esc::Escape,
            '\n' => self.newline(),
            '\r' => self.col = 0,
            '\x08' => self.col = self.col.saturating_sub(1),
            '\t' => {
                let next = (self.col / 8 + 1) * 8;
                while self.col < next.min(self.cols) {
                    self.erase_cell(self.col, self.row);
                    self.col += 1;
                }
            }
            c if (c as u32) < 0x20 => {}
            c => {
                if self.col >= self.cols {
                    self.newline();
                }
                self.erase_cell(self.col, self.row);
                self.draw(c);
                self.col += 1;
            }
        }
    }

    pub fn columns(&self) -> usize {
        self.cols
    }

    fn csi(&mut self, fin: u8) {
        let arg = core::str::from_utf8(&self.esc_buf[..self.esc_len]).ok().and_then(|s| s.parse::<u32>().ok());
        match fin {
            b'J' if arg == Some(2) => self.clear(),
            b'H' => {
                self.col = 0;
                self.row = 0;
            }
            b'K' => {
                for c in self.col..self.cols {
                    self.erase_cell(c, self.row);
                }
            }
            _ => {} // colours and styles are ignored for now
        }
    }
}
