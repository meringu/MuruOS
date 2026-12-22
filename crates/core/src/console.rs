//! Text on a screen: a cursor, scrolling, and the escape sequences that programs use. A `Screen` draws the letters.

/// How a letter looks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Style {
    /// Black, red, green, yellow, blue, magenta, cyan and white, and from 8 on the same but brighter
    pub colour: u8,
    /// Swaps the colours of the letter and the background.
    pub inverse: bool,
}

/// Red, green and blue of the colours in a `Style`
pub const COLOURS: [[u8; 3]; 16] = [
    [0, 0, 0],
    [205, 60, 60],
    [80, 180, 90],
    [205, 160, 60],
    [80, 130, 220],
    [190, 100, 200],
    [70, 180, 190],
    [225, 225, 225],
    [130, 135, 140],
    [255, 110, 100],
    [130, 220, 130],
    [250, 210, 110],
    [120, 170, 255],
    [225, 145, 235],
    [120, 220, 230],
    [255, 255, 255],
];

pub const PLAIN: Style = Style { colour: 7, inverse: false };

/// A grid of letters.
pub trait Screen {
    /// Columns and rows.
    fn size(&self) -> (usize, usize);
    /// Draws a letter over what was there.
    fn draw(&mut self, col: usize, row: usize, c: char, style: Style);
    /// Moves everything up by a row. The last row is empty after that.
    fn scroll(&mut self);
    /// The cursor is now here.
    fn cursor(&mut self, col: usize, row: usize);
}

enum State {
    Text,
    /// After ESC
    Escape,
    /// After `ESC [`
    Sequence,
}

pub struct Console<S> {
    screen: S,
    /// Equal to the number of columns after a letter in the last one. The next letter starts a new row.
    col: usize,
    row: usize,
    style: Style,
    state: State,
    args: [usize; 4],
    arg: usize,
    /// The bytes so far of a letter that has several, and how many are missing.
    letter: u32,
    missing: u8,
}

impl<S: Screen> Console<S> {
    pub fn new(screen: S) -> Self {
        let mut console = Console {
            screen,
            col: 0,
            row: 0,
            style: PLAIN,
            state: State::Text,
            args: [0; 4],
            arg: 0,
            letter: 0,
            missing: 0,
        };
        console.write(b"\x1b[2J");
        console
    }

    pub fn size(&self) -> (usize, usize) {
        self.screen.size()
    }

    pub fn write(&mut self, data: &[u8]) {
        let (cols, rows) = self.size();
        if cols == 0 || rows == 0 {
            return;
        }
        for &b in data {
            match self.state {
                State::Text => self.byte(b),
                State::Escape => {
                    self.state = if b == b'[' { State::Sequence } else { State::Text };
                    (self.args, self.arg) = ([0; 4], 0);
                }
                State::Sequence => self.sequence(b),
            }
        }
        self.screen.cursor(self.col.min(cols - 1), self.row);
    }

    fn sequence(&mut self, b: u8) {
        match b {
            b'0'..=b'9' => {
                if let Some(arg) = self.args.get_mut(self.arg) {
                    *arg = arg.saturating_mul(10).saturating_add((b - b'0') as usize);
                }
            }
            b';' => self.arg += 1,
            b'@'..=b'~' => {
                self.state = State::Text;
                self.command(b);
            }
            _ => {}
        }
    }

    fn command(&mut self, command: u8) {
        let (cols, rows) = self.size();
        match (command, self.args[0]) {
            (b'H', row) => {
                self.row = row.max(1).min(rows) - 1;
                self.col = self.args[1].max(1).min(cols) - 1;
            }
            (b'J', 0) => {
                self.erase(self.col, self.row);
                (self.row + 1..rows).for_each(|row| self.erase(0, row));
            }
            (b'J', 2) => {
                (0..rows).for_each(|row| self.erase(0, row));
                (self.col, self.row) = (0, 0);
            }
            (b'K', 0) => self.erase(self.col, self.row),
            (b'm', _) => {
                for n in 0..=self.arg.min(self.args.len() - 1) {
                    self.look(self.args[n]);
                }
            }
            // What else a terminal can do
            _ => {}
        }
    }

    fn look(&mut self, code: usize) {
        match code {
            0 => self.style = PLAIN,
            7 => self.style.inverse = true,
            27 => self.style.inverse = false,
            30..=37 => self.style.colour = code as u8 - 30,
            39 => self.style.colour = PLAIN.colour,
            90..=97 => self.style.colour = code as u8 - 90 + 8,
            _ => {}
        }
    }

    /// Clears the rest of a row.
    fn erase(&mut self, col: usize, row: usize) {
        for col in col..self.size().0 {
            self.screen.draw(col, row, ' ', PLAIN);
        }
    }

    fn byte(&mut self, b: u8) {
        match b {
            0x1b => self.state = State::Escape,
            b'\n' => self.next_row(),
            b'\r' => self.col = 0,
            0x08 => self.col = self.col.saturating_sub(1),
            b'\t' => {
                let next = (self.col / 8 + 1) * 8;
                while self.col < next.min(self.size().0) {
                    self.put(' ');
                }
            }
            0..0x20 | 0x7f => {}
            0x20..0x7f => self.put(b as char),
            0x80..0xc0 => {
                self.letter = self.letter << 6 | (b & 0x3f) as u32;
                self.missing = self.missing.saturating_sub(1);
                if self.missing == 0 {
                    self.put(char::from_u32(self.letter).unwrap_or('?'));
                    self.letter = 0;
                }
            }
            0xc0..0xe0 => (self.letter, self.missing) = ((b & 0x1f) as u32, 1),
            0xe0..0xf0 => (self.letter, self.missing) = ((b & 0x0f) as u32, 2),
            0xf0.. => (self.letter, self.missing) = ((b & 0x07) as u32, 3),
        }
    }

    fn put(&mut self, c: char) {
        if self.col >= self.size().0 {
            self.next_row();
        }
        self.screen.draw(self.col, self.row, c, self.style);
        self.col += 1;
    }

    fn next_row(&mut self) {
        self.col = 0;
        if self.row + 1 < self.size().1 {
            self.row += 1;
        } else {
            self.screen.scroll();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::String;
    use std::vec::Vec;

    /// Upper case for inverse, and `*` for red
    struct Grid(Vec<Vec<char>>, (usize, usize));

    impl Screen for Grid {
        fn size(&self) -> (usize, usize) {
            (6, 3)
        }
        fn draw(&mut self, col: usize, row: usize, c: char, style: Style) {
            let c = if style.colour == 1 { '*' } else { c };
            self.0[row][col] = if style.inverse { c.to_ascii_uppercase() } else { c };
        }
        fn scroll(&mut self) {
            self.0.remove(0);
            self.0.push([' '; 6].into());
        }
        fn cursor(&mut self, col: usize, row: usize) {
            self.1 = (col, row);
        }
    }

    fn shown(parts: &[&[u8]]) -> (String, (usize, usize)) {
        let mut console = Console::new(Grid([[' '; 6]; 3].map(Vec::from).into(), (0, 0)));
        parts.iter().for_each(|p| console.write(p));
        let rows: Vec<String> = console.screen.0.iter().map(|r| r.iter().collect::<String>()).collect();
        (rows.join("|"), console.screen.1)
    }

    #[test]
    fn text_wraps_and_scrolls() {
        assert_eq!(shown(&[b"abcdef"]), ("abcdef|      |      ".into(), (5, 0)));
        assert_eq!(shown(&[b"abcdefg\nh\ni"]), ("g     |h     |i     ".into(), (1, 2)));
        assert_eq!(shown(&[b"ab\x08c\td\re"]).0, "ac    |e     |      ");
    }

    #[test]
    fn letters_of_several_bytes() {
        let text = "kōwh€i".as_bytes();
        assert_eq!(shown(&[&text[..2], &text[2..6], &text[6..]]).0, "kōwh€i|      |      ");
        assert_eq!(shown(&[b"a\x80\xffb"]).0.chars().next(), Some('a'));
    }

    #[test]
    fn escape_sequences() {
        assert_eq!(shown(&[b"abc\nabc\nabc\x1b[2;2H\x1b[J"]), ("abc   |a     |      ".into(), (1, 1)));
        assert_eq!(shown(&[b"abc\x1b[Hx\x1b[", b"K"]), ("x     |      |      ".into(), (1, 0)));
        assert_eq!(shown(&[b"\x1b[1mab\x1b[7mcd\x1b[0me\x1b[99;99H!"]), ("abCDe |      |     !".into(), (5, 2)));
        assert_eq!(shown(&[b"\x1b[31ma\x1b[39mb\x1b[7;31mc\x1b[32md\x1b[me"]).0, "*b*De |      |      ");
        assert_eq!(shown(&[b"abc\x1b[2J"]), ("      |      |      ".into(), (0, 0)));
        assert_eq!(shown(&[b"\x1b[99999999999999999999;1;1;1Ha"]).0, "      |      |a     ");
    }
}
