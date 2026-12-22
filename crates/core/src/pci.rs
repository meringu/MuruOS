//! What is on the PCI buses of a PC

use crate::port::{read32, write32};
use alloc::vec;
use alloc::vec::Vec;

/// A device, or one of the up to eight that one card can have
#[derive(Clone, Copy)]
pub struct Function(u32);

impl Function {
    /// Four bytes of its configuration
    pub fn get(&self, at: u32) -> u32 {
        write32(0xcf8, self.0 | at);
        read32(0xcfc)
    }

    pub fn set(&self, at: u32, value: u32) {
        write32(0xcf8, self.0 | at);
        write32(0xcfc, value)
    }

    /// Lets it answer on its ports and in its memory, and use the memory of the computer, without interrupts.
    pub fn enable(&self) {
        // Ones in the upper half would clear the errors there.
        self.set(4, self.get(4) & 0xffff | 0x407);
    }

    /// Where part `n` of its memory is, as the firmware has decided. `None` if there is none, or if it has ports instead.
    pub fn memory(&self, n: u32) -> Option<u64> {
        let low = self.get(0x10 + n * 4);
        let high = if low & 6 == 4 { self.get(0x14 + n * 4) } else { 0 };
        let address = (low & !15) as u64 | (high as u64) << 32;
        (low & 1 == 0 && address != 0).then_some(address)
    }

    /// Where the capabilities of one kind are in the configuration
    pub fn capabilities(&self, kind: u32) -> Vec<u32> {
        let mut found = Vec::new();
        if self.get(4) >> 20 & 1 == 0 {
            return found;
        }
        let mut at = self.get(0x34) & 0xfc;
        // There is room for 48.
        for _ in 0..48 {
            if at == 0 {
                break;
            }
            let head = self.get(at);
            if head & 0xff == kind {
                found.push(at);
            }
            at = head >> 8 & 0xfc;
        }
        found
    }
}

/// All of one kind: its class, subclass and how to use it, a byte each
pub fn of_class(class: u32) -> Vec<Function> {
    all().into_iter().filter(|f| f.get(8) >> 8 == class).collect()
}

/// Everything on the first bus, and on those behind it
pub fn all() -> Vec<Function> {
    let mut found = Vec::new();
    let mut buses = vec![0];
    let mut next = 0;
    while let Some(&bus) = buses.get(next) {
        next += 1;
        for slot in 0..32 {
            for n in 0..8 {
                let function = Function(0x8000_0000 | bus << 16 | slot << 11 | n << 8);
                if function.get(0) & 0xffff == 0xffff {
                    if n == 0 {
                        break;
                    }
                    continue;
                }
                let form = function.get(0xc) >> 16;
                // A bridge to another bus
                if form & 0x7f == 1 {
                    let behind = function.get(0x18) >> 8 & 0xff;
                    if behind != 0 && !buses.contains(&behind) {
                        buses.push(behind);
                    }
                }
                found.push(function);
                if n == 0 && form & 0x80 == 0 {
                    break;
                }
            }
        }
    }
    found
}
