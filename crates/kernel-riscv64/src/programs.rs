//! Programs on a processor that runs WebAssembly itself, such as the one of Circuits (github.com/meringu/circuits), whose
//! `docs/design.md` describes the instructions and registers here.
//!
//! The kernel enters a program with one instruction, and gets it back when the program calls it, makes an error, or has had
//! its share of time.

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::arch::asm;
use core::cell::RefCell;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
use muru_core::engine::{Called, Calling, Engine, Instance, Ran};
use prepare::steps::{cause, help, message, register};
use prepare::{Module, PAGE, float};

const TIMER_AT: *mut u64 = 0x0200_4000 as _;
const TIME: *const u64 = 0x0200_bff8 as _;
/// The interrupt of the timer, in `mie`
const TIMER: usize = 1 << 7;

/// The processor holds so many items of the stack, and needs this much room after the last one.
const HELD: usize = 1024;
/// How many items a stack has at first, and at most
const FIRST: usize = 4096;
const MOST: usize = 1 << 20;

/// Whether the processor has the mode for programs
pub fn has_mode() -> bool {
    let misa: usize;
    unsafe { asm!("csrr {}, misa", out(reg) misa) };
    misa >> 23 & 1 == 1
}

macro_rules! write {
    ($register:expr, $value:expr) => {
        unsafe { asm!("csrw {}, {}", const $register, in(reg) $value) }
    };
}

macro_rules! read {
    ($register:expr) => {{
        let value: u64;
        unsafe { asm!("csrr {}, {}", out(reg) value, const $register) };
        value
    }};
}

/// The modules of the programs that were started last, with the code that is prepared so far. Programs that run the same
/// module share it, and starting one again takes about a tenth of the time.
#[derive(Default)]
pub struct Processor {
    known: RefCell<Vec<Rc<RefCell<Shared>>>>,
}

/// So many bytes of modules are kept.
const KEPT: usize = 4 << 20;

struct Shared {
    /// Never 0
    id: u64,
    module: Module,
    /// The code that calls `_start`
    entry: u32,
}

struct Program {
    shared: Rc<RefCell<Shared>>,
    globals: Vec<u64>,
    memory: Vec<u64>,
    most_memory: usize,
    stack: Vec<u64>,
    /// The parts of the data that `data.drop` was called for
    dropped: Vec<u64>,
    /// The place in the code, the first local and the size of the stack, while it doesn't run
    places: [u64; 3],
    /// A result that isn't on the stack yet
    value: Option<u64>,
    /// The number of the import whose result is missing
    waits: Option<u16>,
}

/// The module whose code is in the processor's cache, and how much of it was prepared then
static CACHED: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

impl Processor {
    fn module(&self, wasm: &[u8], number: &dyn Fn(&str, &str) -> usize) -> Result<Rc<RefCell<Shared>>, String> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let mut known = self.known.borrow_mut();
        let same = known.iter().position(|k| k.borrow().module.wasm() == wasm);
        let shared = match same {
            Some(i) => known.remove(i),
            None => {
                let mut module = Module::new(wasm.to_vec(), &|module, name| Some(number(module, name)))?;
                if module.start.is_some() {
                    return Err("it has a start function, which isn't supported here".into());
                }
                let start = module.export("_start").filter(|f| module.shape(*f) == (0, 0));
                let entry = module.entry(start.ok_or("it has no `_start`")?);
                Rc::new(RefCell::new(Shared { id: NEXT.fetch_add(1, Relaxed), module, entry }))
            }
        };
        known.push(shared.clone());
        let size = |all: &[Rc<RefCell<Shared>>]| all.iter().map(|k| k.borrow().module.wasm().len()).sum::<usize>();
        while size(&known) > KEPT {
            known.remove(0);
        }
        Ok(shared)
    }
}

impl Engine for Processor {
    fn load(
        &self,
        wasm: &[u8],
        number: &dyn Fn(&str, &str) -> usize,
        most_memory: usize,
    ) -> Result<Box<dyn Instance>, String> {
        let shared = self.module(wasm, number)?;
        let module = &shared.borrow().module;
        let mut memory = Vec::new();
        if module.memory.first * PAGE > most_memory || !resize(&mut memory, module.memory.first) {
            return Err("it needs too much memory".into());
        }
        module.fill(bytes(&mut memory))?;
        Ok(Box::new(Program {
            shared: shared.clone(),
            globals: module.globals.clone(),
            memory,
            most_memory,
            stack: alloc::vec![0; FIRST + HELD],
            dropped: Vec::new(),
            places: [shared.borrow().entry as u64, 0, 0],
            value: None,
            waits: None,
        }))
    }
}

fn bytes(memory: &mut [u64]) -> &mut [u8] {
    unsafe { core::slice::from_raw_parts_mut(memory.as_mut_ptr().cast(), memory.len() * 8) }
}

/// Makes a memory so many pages large. False if there isn't enough.
fn resize(memory: &mut Vec<u64>, pages: usize) -> bool {
    let items = pages * PAGE / 8;
    let more = items - memory.len();
    // Room for some more, so that a program that grows it page by page doesn't copy it each time
    if memory.capacity() < items
        && memory.try_reserve_exact(more + items / 2).is_err()
        && memory.try_reserve_exact(more).is_err()
    {
        return false;
    }
    memory.resize(items, 0);
    true
}

/// The values of a call of the kernel
fn arguments() -> [u64; 16] {
    const AT: u16 = register::ARGUMENTS;
    [
        read!(AT),
        read!(AT + 1),
        read!(AT + 2),
        read!(AT + 3),
        read!(AT + 4),
        read!(AT + 5),
        read!(AT + 6),
        read!(AT + 7),
        read!(AT + 8),
        read!(AT + 9),
        read!(AT + 10),
        read!(AT + 11),
        read!(AT + 12),
        read!(AT + 13),
        read!(AT + 14),
        read!(AT + 15),
    ]
}

/// Goes on with the program until it needs the kernel.
fn enter() -> u64 {
    let why: u64;
    unsafe {
        asm!("csrw mie, {}", ".insn r 0x0b, 0, 0, {}, x0, x0", "csrw mie, zero", in(reg) TIMER, lateout(reg) why);
    }
    why
}

impl Program {
    /// Tells the processor where everything is.
    fn show(&mut self) {
        let shared = &*self.shared.borrow();
        let code = [shared.id, shared.module.size() as u64];
        // Writing this empties the cache.
        if code != [0, 1].map(|i| CACHED[i].load(Relaxed)) {
            write!(register::CODE, shared.module.code().as_ptr());
            CACHED.iter().zip(code).for_each(|(to, n)| to.store(n, Relaxed));
        }
        write!(register::MEMORY, self.memory.as_ptr());
        write!(register::SIZE, self.memory.len() * 8);
        write!(register::STACK, self.stack.as_ptr());
        write!(register::MOST, self.stack.len() - HELD);
        write!(register::GLOBALS, self.globals.as_ptr());
        write!(register::TABLE, shared.module.table.as_ptr());
        write!(register::ENTRIES, shared.module.table.len());
    }

    fn put_in(&mut self) {
        self.show();
        write!(register::PC, self.places[0]);
        write!(register::FP, self.places[1]);
        write!(register::SP, self.places[2]);
    }

    /// Leaves the processor to others. The first instruction writes the stack to memory.
    fn take_out(&mut self) {
        unsafe { asm!(".insn r 0x0b, 1, 0, x0, x0, x0") };
        self.places = [read!(register::PC), read!(register::FP), read!(register::SP)];
    }

    /// Runs the program, which is in the processor.
    fn go(&mut self, call: Calling) -> Ran {
        loop {
            if let Some(value) = self.value.take() {
                write!(register::PUSH, value);
            }
            let why = enter();
            let number = (why >> 8) as u16;
            match why & 0xff {
                cause::INTERRUPT => return Ran::Share,
                cause::HOST => {}
                cause::STACK if self.stack.len() < MOST => {
                    self.take_out();
                    let more = self.stack.len();
                    if self.stack.try_reserve_exact(more).is_err() {
                        return Ran::Failed(message(why).into());
                    }
                    self.stack.resize(more * 2, 0);
                    self.put_in();
                    continue;
                }
                _ => return Ran::Failed(message(why).into()),
            }
            if number < help::FLOAT {
                let import = self.shared.borrow().module.import(number);
                let Some(import) = import else { return Ran::Failed("a call of nothing".into()) };
                match call(import.number, &arguments()[..import.params], bytes(&mut self.memory)) {
                    Called::Value(value) => self.value = import.result(value),
                    Called::Later => {
                        self.waits = Some(number);
                        return Ran::Later;
                    }
                    Called::Exit(status) => return Ran::Ended(status),
                }
                continue;
            }
            match number {
                help::END => return Ran::Ended(0),
                help::PREPARE => {
                    let pc = read!(register::PC);
                    let prepare = |module: &mut Module| module.prepare(module.asked(pc as u32));
                    if let Err(why) = prepare(&mut self.shared.borrow_mut().module) {
                        return Ran::Failed(why);
                    }
                    write!(register::PC, pc - 2);
                    self.show();
                }
                help::GROW => {
                    self.value = Some(self.grow(arguments()[0] as usize));
                    self.show();
                }
                help::INIT => {
                    let [to, from, size, part, ..] = arguments();
                    let module = &self.shared.borrow().module;
                    if !module.init([to, from, size, part], self.dropped.contains(&part), bytes(&mut self.memory)) {
                        return Ran::Failed(message(cause::MEMORY).into());
                    }
                }
                help::DROP => self.dropped.push(arguments()[0]),
                _ => match float::work(number - help::FLOAT, &arguments()) {
                    Ok(value) => self.value = Some(value),
                    Err(why) => return Ran::Failed(message(why).into()),
                },
            }
        }
    }

    /// What `memory.grow` gives: the pages before, or -1
    fn grow(&mut self, by: usize) -> u64 {
        let before = self.memory.len() * 8 / PAGE;
        let most = self.shared.borrow().module.memory.most.unwrap_or(usize::MAX).min(self.most_memory / PAGE);
        if by > most.saturating_sub(before) || !resize(&mut self.memory, before + by) {
            return u32::MAX as u64;
        }
        before as u64
    }
}

impl Instance for Program {
    fn run(&mut self, share: u64, call: Calling) -> Ran {
        if self.waits.is_some() {
            return Ran::Later;
        }
        // One step takes about one unit of the clock.
        unsafe { write_volatile(TIMER_AT, read_volatile(TIME) + share) };
        self.put_in();
        let ran = self.go(call);
        if matches!(ran, Ran::Share | Ran::Later) {
            self.take_out();
        }
        ran
    }

    fn answer(&mut self, value: u64) {
        if let Some(import) = self.waits.take().and_then(|n| self.shared.borrow().module.import(n)) {
            self.value = import.result(value);
        }
    }

    fn memory(&mut self) -> &mut [u8] {
        bytes(&mut self.memory)
    }
}
