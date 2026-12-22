//! The network card NE2000 on PCI, which QEMU and v86 have. The kernel asks it for what has arrived.

use crate::net::Card;
use crate::port::{read32, read8, read_all, write32, write8, write_all};
use alloc::vec::Vec;

const COMMAND: u16 = 0;
const FIRST_PAGE: u16 = 1;
const LAST_PAGE: u16 = 2;
/// The page before the next one to read
const READ_PAGE: u16 = 3;
const SEND_PAGE: u16 = 4;
const SEND_SIZE: u16 = 5;
const EVENTS: u16 = 7;
const PLACE: u16 = 8;
const SIZE: u16 = 10;
const RECEIVE: u16 = 12;
const TRANSMIT: u16 = 13;
const WIDTH: u16 = 14;
const INTERRUPTS: u16 = 15;
const DATA: u16 = 16;
const RESET: u16 = 31;

// The second set of registers
const OWN_ADDRESS: u16 = 1;
/// The page that the card writes next
const WRITE_PAGE: u16 = 7;
const GROUPS: u16 = 8;

/// The memory of the card in pages of 256 bytes: six for the frame to send, and the rest for those that arrive
const SEND: u8 = 0x40;
const START: u8 = 0x46;
const END: u8 = 0x80;

pub struct Ne2k {
    port: u16,
    address: [u8; 6],
}

/// The first card on the PCI bus
pub fn find() -> Option<Ne2k> {
    for slot in 0..32u32 {
        let place = |at: u32| 0x8000_0000 | slot << 11 | at;
        let read = |at| {
            write32(0xcf8, place(at));
            read32(0xcfc)
        };
        if read(0) != 0x8029_10ec {
            continue;
        }
        let port = (read(0x10) & 0xfffc) as u16;
        if port == 0 {
            continue;
        }
        // Let it answer on its ports.
        let command = read(4) | 1;
        write32(0xcf8, place(4));
        write32(0xcfc, command);
        return Some(Ne2k::start(port));
    }
    None
}

impl Ne2k {
    fn start(port: u16) -> Ne2k {
        let mut card = Ne2k { port, address: [0; 6] };
        card.set(RESET, card.get(RESET));
        card.wait(0x80);
        card.set(EVENTS, 0xff);
        // Stop, 16 bits at a time, and nothing in or out yet
        card.set(COMMAND, 0x21);
        card.set(WIDTH, 0x49);
        card.set(RECEIVE, 0x20);
        card.set(TRANSMIT, 0x02);
        card.set(INTERRUPTS, 0);
        // Its address comes first, each byte twice.
        let mut about = [0; 12];
        card.load(0, &mut about);
        for (i, byte) in card.address.iter_mut().enumerate() {
            *byte = about[i * 2];
        }
        card.set(FIRST_PAGE, START);
        card.set(LAST_PAGE, END);
        card.set(READ_PAGE, START);
        card.set(SEND_PAGE, SEND);
        card.set(COMMAND, 0x61);
        for i in 0..6 {
            card.set(OWN_ADDRESS + i, card.address[i as usize]);
        }
        for i in 0..8 {
            card.set(GROUPS + i, 0xff);
        }
        card.set(WRITE_PAGE, START + 1);
        // Go: frames for this address and for everybody
        card.set(COMMAND, 0x22);
        card.set(TRANSMIT, 0);
        card.set(RECEIVE, 0x04);
        card
    }

    fn get(&self, at: u16) -> u8 {
        read8(self.port + at)
    }

    fn set(&self, at: u16, value: u8) {
        write8(self.port + at, value)
    }

    fn wait(&self, event: u8) {
        for _ in 0..100_000 {
            if self.get(EVENTS) & event != 0 {
                break;
            }
        }
        self.set(EVENTS, event);
    }

    /// Prepares a copy between the memory of the card and the computer.
    fn copy(&self, at: u16, len: usize, command: u8) {
        self.set(EVENTS, 0x40);
        for i in 0..2 {
            self.set(SIZE + i, (len >> (8 * i)) as u8);
            self.set(PLACE + i, (at >> (8 * i)) as u8);
        }
        self.set(COMMAND, command);
    }

    /// `data` has an even length.
    fn load(&self, at: u16, data: &mut [u8]) {
        self.copy(at, data.len(), 0x0a);
        read_all(self.port + DATA, data);
        self.wait(0x40);
    }
}

impl Card for Ne2k {
    fn address(&self) -> [u8; 6] {
        self.address
    }

    fn receive(&mut self, frame: &mut Vec<u8>) -> bool {
        self.set(COMMAND, 0x62);
        let end = self.get(WRITE_PAGE);
        self.set(COMMAND, 0x22);
        let page = match self.get(READ_PAGE) + 1 {
            END.. => START,
            page => page,
        };
        if page == end {
            return false;
        }
        let at = (page as u16) << 8;
        let mut about = [0; 4];
        self.load(at, &mut about);
        let [_, next, low, high] = about;
        let len = (u16::from_le_bytes([low, high]) as usize).saturating_sub(4);
        if !(START..END).contains(&next) || len > 1518 {
            // Nothing here makes sense, so begin again after what there is.
            self.set(READ_PAGE, if end == START { END - 1 } else { end - 1 });
            return false;
        }
        frame.resize(len.next_multiple_of(2), 0);
        // After the last page comes the first one.
        let before = (((END as usize) << 8) - at as usize - 4).min(frame.len());
        let (first, rest) = frame.split_at_mut(before);
        self.load(at + 4, first);
        if !rest.is_empty() {
            self.load((START as u16) << 8, rest);
        }
        frame.truncate(len);
        self.set(READ_PAGE, if next == START { END - 1 } else { next - 1 });
        true
    }

    fn send(&mut self, frame: &[u8]) {
        let mut data = frame.to_vec();
        // The shortest frame that is allowed
        data.resize(data.len().max(60).next_multiple_of(2), 0);
        // The one before may still be on its way.
        for _ in 0..100_000 {
            if self.get(COMMAND) & 4 == 0 {
                break;
            }
        }
        self.copy((SEND as u16) << 8, data.len(), 0x12);
        write_all(self.port + DATA, &data);
        self.wait(0x40);
        self.set(SEND_PAGE, SEND);
        self.set(SEND_SIZE, data.len() as u8);
        self.set(SEND_SIZE + 1, (data.len() >> 8) as u8);
        self.set(COMMAND, 0x26);
    }
}
