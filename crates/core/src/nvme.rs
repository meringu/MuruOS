//! NVMe disks on PCI. One request at a time, and the kernel asks whether it is done.

use crate::blocks::{BlockDisk, Blocks, AT_ONCE};
use crate::files::{Disk, DiskError};
use crate::memory::{finish_writes, registers, Registers, Shared, PAGE};
use crate::pci::{self, Function};
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;

const ABLE: usize = 0x00;
const NO_INTERRUPTS: usize = 0x0c;
const SETTINGS: usize = 0x14;
const STATE: usize = 0x1c;
const QUEUE_SIZES: usize = 0x24;
const REQUESTS: usize = 0x28;
const ANSWERS: usize = 0x30;
const BELLS: usize = 0x1000;

/// How many requests a queue has room for
const SIZE: usize = 16;

/// What to do, as the first four bytes of a request say it
mod command {
    // Of the disk, in the first queue
    pub const NEW_REQUESTS: u32 = 1;
    pub const NEW_ANSWERS: u32 = 5;
    pub const DESCRIBE: u32 = 6;
    // With the data, in the second
    pub const FLUSH: u32 = 0;
    pub const WRITE: u32 = 1;
    pub const READ: u32 = 2;
}

pub fn find() -> Vec<Box<dyn Disk>> {
    // Mass storage, NVMe, with the standard registers
    pci::of_class(0x01_08_02).into_iter().filter_map(open).flatten().collect()
}

struct Queue {
    number: u32,
    requests: Shared,
    answers: Shared,
    next: usize,
    /// Changes each time the answers start again at the first place. It tells a new one from an old one.
    turn: u16,
}

impl Queue {
    fn new(number: u32) -> Queue {
        Queue { number, requests: Shared::new(1), answers: Shared::new(1), next: 0, turn: 1 }
    }
}

struct Controller {
    registers: Registers,
    /// How far the bells are apart
    step: usize,
    data: Shared,
    /// The addresses of the pages of `data` after the first
    pages: Shared,
}

impl Controller {
    /// `rest` is what is special to the command. `len` is how much of `data` it uses.
    fn ask(&self, queue: &mut Queue, what: u32, disk: u32, len: usize, rest: [u32; 3]) -> Result<(), DiskError> {
        let at = queue.next * 64;
        for i in 0..16 {
            queue.requests.set(at + i * 4, 0u32);
        }
        queue.requests.set(at, what | (queue.next as u32) << 16);
        queue.requests.set(at + 4, disk);
        if len > 0 {
            queue.requests.set(at + 24, self.data.address(0));
        }
        if len > 2 * PAGE {
            queue.requests.set(at + 32, self.pages.address(0));
        } else if len > PAGE {
            queue.requests.set(at + 32, self.data.address(PAGE));
        }
        self.send(queue, at, rest)
    }

    fn send(&self, queue: &mut Queue, at: usize, rest: [u32; 3]) -> Result<(), DiskError> {
        for (i, value) in rest.into_iter().enumerate() {
            queue.requests.set(at + 40 + i * 4, value);
        }
        let answer = queue.next * 16 + 14;
        queue.next = (queue.next + 1) % SIZE;
        finish_writes();
        let bell = BELLS + queue.number as usize * 2 * self.step;
        self.registers.set(bell, queue.next as u32);
        let state = (0..1_000_000_000u64).find_map(|_| {
            core::hint::spin_loop();
            let state: u16 = queue.answers.get(answer);
            (state & 1 == queue.turn).then_some(state >> 1)
        });
        // After too long a wait, the answer could still come, and be taken for that of a later request.
        let state = state.ok_or(DiskError)?;
        if queue.next == 0 {
            queue.turn ^= 1;
        }
        self.registers.set(bell + self.step, queue.next as u32);
        if state == 0 {
            Ok(())
        } else {
            Err(DiskError)
        }
    }
}

fn open(function: Function) -> Option<Vec<Box<dyn Disk>>> {
    function.enable();
    let registers = registers(function.memory(0)?, 0x2000)?;
    let able = (registers.get(ABLE), registers.get(ABLE + 4));
    // It has to take pages of 4 KB, and queues as long as ours.
    if able.1 >> 16 & 15 != 0 || (able.0 & 0xffff) < SIZE as u32 - 1 {
        return None;
    }
    let step = 4 << (able.1 & 15);
    registers.set(SETTINGS, 0);
    if !registers.wait(STATE, 1, 0) {
        return None;
    }
    let mut first = Queue::new(0);
    registers.set(QUEUE_SIZES, (SIZE as u32 - 1) << 16 | (SIZE as u32 - 1));
    registers.set_long(REQUESTS, first.requests.address(0));
    registers.set_long(ANSWERS, first.answers.address(0));
    // On, with requests of 2^6 bytes and answers of 2^4
    registers.set(SETTINGS, 4 << 20 | 6 << 16 | 1);
    if !registers.wait(STATE, 1, 1) {
        return None;
    }
    registers.set(NO_INTERRUPTS, u32::MAX);

    let data = Shared::new(AT_ONCE / PAGE);
    let pages = Shared::new(1);
    for n in 1..AT_ONCE / PAGE {
        pages.set((n - 1) * 8, data.address(n * PAGE));
    }
    let controller = Controller { registers, step, data, pages };

    // The disk as a whole
    controller.ask(&mut first, command::DESCRIBE, 0, PAGE, [1, 0, 0]).ok()?;
    let at_once = match data.get::<u8>(77) {
        0 => AT_ONCE,
        n => AT_ONCE.min(PAGE.checked_shl(n as u32).unwrap_or(AT_ONCE)),
    };
    let remembers = data.get::<u8>(525) & 1 != 0;

    // A queue for the data: first the one for answers, because the other one names it
    let second = Queue::new(1);
    let size = (SIZE as u32 - 1) << 16 | 1;
    for (what, memory, how) in
        [(command::NEW_ANSWERS, second.answers, 1), (command::NEW_REQUESTS, second.requests, 1 << 16 | 1)]
    {
        let at = first.next * 64;
        for i in 0..16 {
            first.requests.set(at + i * 4, 0u32);
        }
        first.requests.set(at, what | (first.next as u32) << 16);
        first.requests.set(at + 24, memory.address(0));
        controller.send(&mut first, at, [size, how, 0]).ok()?;
    }

    // It can be divided into several, and this lists their numbers.
    controller.ask(&mut first, command::DESCRIBE, 0, PAGE, [2, 0, 0]).ok()?;
    let numbers: Vec<u32> = (0..PAGE / 4).map(|i| data.get(i * 4)).take_while(|&n| n != 0).collect();
    let mut found = Vec::new();
    for number in numbers {
        if controller.ask(&mut first, command::DESCRIBE, number, PAGE, [0, 0, 0]).is_err() {
            continue;
        }
        let form: u32 = data.get(128 + (data.get::<u8>(26) & 15) as usize * 4);
        // Blocks with something else beside the data aren't supported.
        if form & 0xffff == 0 && (9..=12).contains(&(form >> 16 & 0xff)) {
            found.push((number, data.get::<u64>(0), 1 << (form >> 16 & 0xff)));
        }
    }
    let shared = Rc::new(RefCell::new((controller, second)));
    let disk = |(number, count, size)| {
        let shared = shared.clone();
        Box::new(BlockDisk(Nvme { shared, number, count, size, at_once, remembers })) as Box<dyn Disk>
    };
    Some(found.into_iter().map(disk).collect())
}

struct Nvme {
    shared: Rc<RefCell<(Controller, Queue)>>,
    number: u32,
    count: u64,
    size: usize,
    at_once: usize,
    /// It has a cache that a power failure empties.
    remembers: bool,
}

impl Nvme {
    fn ask(&self, what: u32, first: u64, count: usize) -> Result<(), DiskError> {
        let (controller, queue) = &mut *self.shared.borrow_mut();
        let rest = [first as u32, (first >> 32) as u32, (count as u32).saturating_sub(1)];
        controller.ask(queue, what, self.number, count * self.size, rest)
    }
}

impl Blocks for Nvme {
    fn size(&self) -> usize {
        self.size
    }

    fn count(&self) -> u64 {
        self.count
    }

    fn at_once(&self) -> usize {
        self.at_once
    }

    fn memory(&self) -> Shared {
        self.shared.borrow().0.data
    }

    fn load(&mut self, first: u64, count: usize) -> Result<(), DiskError> {
        self.ask(command::READ, first, count)
    }

    fn store(&mut self, first: u64, count: usize) -> Result<(), DiskError> {
        self.ask(command::WRITE, first, count)
    }

    fn flush(&mut self) -> Result<(), DiskError> {
        if self.remembers {
            self.ask(command::FLUSH, 0, 0)?;
        }
        Ok(())
    }
}
