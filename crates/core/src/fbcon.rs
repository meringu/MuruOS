//! A screen of letters on the linear framebuffer that the boot loader hands over.

use crate::console::{Screen, Style, COLOURS};
use noto_sans_mono_bitmap::{get_raster, get_raster_width, FontWeight, RasterHeight};

const FONT: RasterHeight = RasterHeight::Size16;
const LINE_GAP: usize = 2;
const PAD: usize = 4;

/// Byte order of a pixel in the framebuffer
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PixelFormat {
    Rgb,
    Bgr,
    /// One byte per pixel.
    Gray,
}

pub struct Framebuffer {
    buf: &'static mut [u8],
    /// Bytes from one line of pixels to the next, and per pixel
    line: usize,
    pixel: usize,
    format: PixelFormat,
    /// The size of a letter in pixels
    letter: (usize, usize),
    size: (usize, usize),
    cursor: Option<(usize, usize)>,
}

impl Framebuffer {
    /// `stride` is in pixels; `bpp` is bytes per pixel.
    pub fn new(
        buf: &'static mut [u8],
        width: usize,
        height: usize,
        stride: usize,
        bpp: usize,
        format: PixelFormat,
    ) -> Self {
        debug_assert!(format != PixelFormat::Gray || bpp == 1);
        let letter = (get_raster_width(FontWeight::Regular, FONT), FONT.val() + LINE_GAP);
        let size = (width.saturating_sub(2 * PAD) / letter.0, height.saturating_sub(2 * PAD) / letter.1);
        buf.fill(0);
        Framebuffer { buf, line: stride * bpp, pixel: bpp, format, letter, size, cursor: None }
    }

    /// The bytes of a part of a letter: `x` and `y` are in pixels from its corner.
    fn part(&mut self, (col, row): (usize, usize), x: usize, y: usize, width: usize) -> &mut [u8] {
        let at = (PAD + row * self.letter.1 + y) * self.line + (PAD + col * self.letter.0 + x) * self.pixel;
        self.buf.get_mut(at..at + width * self.pixel).unwrap_or_default()
    }

    /// Draws the cursor, or removes it: a line below the letter.
    fn flip(&mut self, place: (usize, usize)) {
        for y in self.letter.1 - 2..self.letter.1 {
            self.part(place, 0, y, self.letter.0).iter_mut().for_each(|b| *b = !*b);
        }
    }

    fn hide_cursor(&mut self) {
        if let Some(place) = self.cursor.take() {
            self.flip(place);
        }
    }
}

impl Screen for Framebuffer {
    fn size(&self) -> (usize, usize) {
        self.size
    }

    fn draw(&mut self, col: usize, row: usize, c: char, style: Style) {
        self.hide_cursor();
        let format = self.format;
        let pixel = |colour: u8| {
            let [r, g, b] = COLOURS[colour as usize & 15];
            match format {
                PixelFormat::Rgb => [r, g, b, 0],
                PixelFormat::Bgr => [b, g, r, 0],
                PixelFormat::Gray => [((r as u32 * 3 + g as u32 * 6 + b as u32) / 10) as u8; 4],
            }
        };
        let (front, behind) = style.drawn();
        let (front, behind) = (pixel(front), pixel(behind));
        let size = self.pixel;
        for y in 0..self.letter.1 {
            for pixel in self.part((col, row), 0, y, self.letter.0).chunks_exact_mut(size) {
                for (to, from) in pixel.iter_mut().zip(behind) {
                    *to = from;
                }
            }
        }
        if c == ' ' {
            return;
        }
        let glyph = get_raster(c, FontWeight::Regular, FONT).or_else(|| get_raster('?', FontWeight::Regular, FONT));
        for (y, line) in glyph.iter().flat_map(|g| g.raster().iter().enumerate()) {
            for (x, &v) in line.iter().enumerate() {
                let v = v as u16;
                for (i, to) in self.part((col, row), x, y, 1).iter_mut().enumerate() {
                    *to = ((front[i] as u16 * v + behind[i] as u16 * (255 - v)) / 255) as u8;
                }
            }
        }
    }

    fn scroll(&mut self) {
        self.hide_cursor();
        let row = self.letter.1 * self.line;
        let top = PAD * self.line;
        let end = (top + self.size.1 * row).min(self.buf.len());
        if end > top + row {
            self.buf.copy_within(top + row..end, top);
            self.buf[end - row..end].fill(0);
        }
    }

    fn cursor(&mut self, col: usize, row: usize) {
        self.hide_cursor();
        self.flip((col, row));
        self.cursor = Some((col, row));
    }
}
