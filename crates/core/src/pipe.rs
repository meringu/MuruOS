//! Pipes between programs. Each end counts how many programs hold it, by being an `Rc`.

use alloc::collections::VecDeque;
use alloc::rc::Rc;
use core::cell::RefCell;

const CAPACITY: usize = 65536;

#[derive(Default)]
struct Pipe {
    data: VecDeque<u8>,
    no_reader: bool,
    no_writer: bool,
}

pub struct ReadEnd(Rc<RefCell<Pipe>>);
pub struct WriteEnd(Rc<RefCell<Pipe>>);

pub fn pipe() -> (Rc<ReadEnd>, Rc<WriteEnd>) {
    let p = Rc::new(RefCell::new(Pipe::default()));
    (Rc::new(ReadEnd(p.clone())), Rc::new(WriteEnd(p)))
}

impl ReadEnd {
    /// How much there is, or `None` if reading would have to wait
    pub fn ready(&self) -> Option<usize> {
        let p = self.0.borrow();
        (!p.data.is_empty() || p.no_writer).then_some(p.data.len())
    }

    /// `Some(0)` is the end, `None` means that there may be more later.
    pub fn read(&self, buf: &mut [u8]) -> Option<usize> {
        let mut p = self.0.borrow_mut();
        if p.data.is_empty() && !p.no_writer && !buf.is_empty() {
            return None;
        }
        let n = buf.len().min(p.data.len());
        for (to, from) in buf.iter_mut().zip(p.data.drain(..n)) {
            *to = from;
        }
        Some(n)
    }
}

#[derive(Debug, PartialEq)]
pub enum Written {
    Bytes(usize),
    /// Nothing fits until somebody reads.
    Full,
    /// Nobody will read it.
    Broken,
}

impl WriteEnd {
    /// How much fits, or `None` if writing would have to wait
    pub fn ready(&self) -> Option<usize> {
        let p = self.0.borrow();
        let room = CAPACITY - p.data.len();
        (room > 0 || p.no_reader).then_some(room)
    }

    pub fn write(&self, data: &[u8]) -> Written {
        let mut p = self.0.borrow_mut();
        let n = data.len().min(CAPACITY - p.data.len());
        if p.no_reader {
            Written::Broken
        } else if n == 0 && !data.is_empty() {
            Written::Full
        } else {
            p.data.extend(&data[..n]);
            Written::Bytes(n)
        }
    }
}

impl Drop for ReadEnd {
    fn drop(&mut self) {
        let mut p = self.0.borrow_mut();
        p.no_reader = true;
        p.data = VecDeque::new();
    }
}

impl Drop for WriteEnd {
    fn drop(&mut self) {
        self.0.borrow_mut().no_writer = true;
    }
}
