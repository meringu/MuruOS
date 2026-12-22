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
    /// The bytes of one picture, and where the one that is shown starts in `buf`
    picture: usize,
    from: usize,
    show: Option<Show>,
}

/// Tells the hardware to show the picture that starts so many bytes after the start of the buffer.
pub type Show = fn(usize);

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
        let line = stride * bpp;
        Framebuffer {
            buf,
            line,
            pixel: bpp,
            format,
            letter,
            size,
            cursor: None,
            picture: height * line,
            from: 0,
            show: None,
        }
    }

    /// For hardware that can show any part of the buffer, which is larger than one picture. Then nothing has to be copied to scroll,
    /// until the end of the buffer.
    pub fn with_show(mut self, show: Show) -> Self {
        show(0);
        self.show = Some(show);
        self
    }

    /// Moves the picture that is shown down by a row. False if the hardware can't do that.
    fn move_on(&mut self) -> bool {
        let Some(show) = self.show else { return false };
        let row = self.letter.1 * self.line;
        if self.buf.len() < self.picture + row {
            return false;
        }
        if self.from + self.picture + row > self.buf.len() {
            self.buf.copy_within(self.from..self.from + self.picture, 0);
            self.from = 0;
        }
        self.from += row;
        let end = self.from + self.picture;
        self.buf[end - row..end].fill(0);
        // What was the lower end of the first row
        self.buf[self.from..self.from + PAD * self.line].fill(0);
        show(self.from);
        true
    }

    /// The bytes of a part of a letter: `x` and `y` are in pixels from its corner.
    fn part(&mut self, (col, row): (usize, usize), x: usize, y: usize, width: usize) -> &mut [u8] {
        let at = self.from + (PAD + row * self.letter.1 + y) * self.line + (PAD + col * self.letter.0 + x) * self.pixel;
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
        if self.move_on() {
            return;
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::Console;
    use alloc::vec;
    use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    static SHOWN: AtomicUsize = AtomicUsize::new(usize::MAX);

    /// Scrolling by showing another part of the buffer looks the same as scrolling by copying.
    #[test]
    fn scrolls_without_copying() {
        const SIZE: usize = 320 * 100 * 4;
        // Neither a whole number of pictures nor of rows, and with something in it
        let long = vec![0xffu8; SIZE * 5 / 2 + 1280].leak();
        let short = vec![0xffu8; SIZE].leak();
        let (long_at, short_at) = (&raw const *long, &raw const *short);
        let one = Framebuffer::new(long, 320, 100, 320, 4, PixelFormat::Bgr).with_show(|at| SHOWN.store(at, Relaxed));
        let other = Framebuffer::new(short, 320, 100, 320, 4, PixelFormat::Bgr);
        let (mut one, mut other) = (Console::new(one), Console::new(other));
        assert_eq!(SHOWN.load(Relaxed), 0);
        for n in 0..60 {
            for part in ["gyp", " \x1b[7mjq\x1b[0m\r\n"] {
                let text = alloc::format!("{n} {part}");
                one.write(text.as_bytes());
                other.write(text.as_bytes());
                // SAFETY: nobody writes to the buffers while these are used.
                let (long, short) = unsafe { (&*long_at, &*short_at) };
                assert!(long[SHOWN.load(Relaxed)..][..SIZE] == *short, "after line {n}");
            }
        }
        assert!(SHOWN.load(Relaxed) > 0);
    }
}
