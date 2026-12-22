//! The engine that compiles programs to machine code. What it doesn't support, the interpreter runs.

use crate::cores::Cores;
use crate::engine::{Called, Calling, Engine, Instance, Ran, ARGUMENTS};
use crate::interpreter::Interpreter;
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;
pub use muru_native::Code;
use muru_native::{Job, Module, Problem, Program, Stop};

/// Memory of the kernel
struct Bytes(Vec<u8>);

impl Code for Bytes {
    fn address(&self) -> usize {
        self.0.as_ptr() as usize
    }
}

/// Leaves code where it is. The kernel has to have made all of its memory one where code can run.
pub fn in_place(code: Vec<u8>) -> Box<dyn Code> {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        muru_native::flush(code.as_ptr() as usize, code.len())
    };
    Box::new(Bytes(code))
}

/// Puts code into memory where it can run.
type Place = fn(Vec<u8>) -> Box<dyn Code>;

/// How many instructions a program has to run without a call before another core goes on with it. Most don't: they read a
/// little, write a little, and giving them away would take longer.
const HERE: u64 = 50_000;
/// How many it can run there
const THERE: u64 = 50_000_000;

pub struct Native {
    place: Place,
    cores: Option<&'static Cores>,
    kept: RefCell<Vec<Kept>>,
}

/// A program that was compiled, for when it is started again
struct Kept {
    wasm: Vec<u8>,
    most_memory: usize,
    module: Rc<Module>,
    /// What `number` gave for its imports, which is always the same
    numbers: Rc<[usize]>,
}

impl Kept {
    fn size(&self) -> usize {
        self.wasm.len() + self.module.size()
    }
}

/// How many bytes of programs are kept, those that were used last
const MOST_KEPT: usize = 16 << 20;

impl Native {
    pub fn new(place: Place) -> Native {
        Native { place, cores: None, kept: RefCell::default() }
    }

    /// Lets other cores run programs that calculate for longer.
    pub fn with_cores(self, cores: &'static Cores) -> Native {
        Native { cores: Job::CAN_LEAVE.then_some(cores), ..self }
    }

    fn find(&self, wasm: &[u8], most_memory: usize) -> Option<(Rc<Module>, Rc<[usize]>)> {
        let mut kept = self.kept.borrow_mut();
        let i = kept.iter().position(|k| k.most_memory == most_memory && k.wasm == wasm)?;
        let found = kept.remove(i);
        let result = (found.module.clone(), found.numbers.clone());
        kept.push(found);
        Some(result)
    }

    fn keep(&self, new: Kept) {
        let mut kept = self.kept.borrow_mut();
        kept.push(new);
        let mut size: usize = kept.iter().map(Kept::size).sum();
        while size > MOST_KEPT {
            size -= kept.remove(0).size();
        }
    }
}

struct Running {
    program: Program,
    /// The numbers of the functions that it imports
    numbers: Rc<[usize]>,
    /// For the result of a call
    waiting: bool,
    cores: Option<&'static Cores>,
    /// The core that it runs on, if that isn't the first one
    away: Option<usize>,
    /// The size of its memory when it went there
    size: usize,
}

impl Running {
    /// Runs the program until it stops, or gives it to another core. Takes what it used from the share.
    fn go_on(&mut self, share: &mut u64) -> Option<Stop> {
        let here = if self.cores.is_some() { HERE.min(*share) } else { *share };
        let stop = self.program.run(here);
        *share -= here - self.program.left().min(here);
        if stop != Stop::Share || *share == 0 {
            return Some(stop);
        }
        if let Some((cores, core)) = self.cores.and_then(|c| Some((c, c.find()?))) {
            self.size = self.program.size();
            cores.give(core, self.program.job(THERE));
            self.away = Some(core);
            return None;
        }
        let stop = self.program.run(*share);
        *share = self.program.left().min(*share);
        Some(stop)
    }

    /// Why it stopped on another core, once it did
    fn come_back(&mut self, cores: &Cores, core: usize) -> Option<Stop> {
        if !cores.is_done(core) {
            return None;
        }
        cores.free(core);
        self.away = None;
        self.program.last()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let (Some(cores), Some(core)) = (self.cores, self.away) {
            while !cores.is_done(core) {
                self.program.hurry();
                core::hint::spin_loop();
            }
            cores.free(core);
        }
    }
}

impl Engine for Native {
    fn cores(&self) -> usize {
        1 + self.cores.map_or(0, Cores::count)
    }

    fn load(
        &self,
        wasm: &[u8],
        number: &dyn Fn(&str, &str) -> usize,
        most_memory: usize,
    ) -> Result<Box<dyn Instance>, String> {
        let (module, numbers) = match self.find(wasm, most_memory) {
            Some(found) => found,
            None => {
                let mut numbers = Vec::new();
                let mut import = |module: &str, name: &str| numbers.push(number(module, name));
                let module = match Module::load(wasm, &mut import, most_memory, &self.place) {
                    Ok(module) => Rc::new(module),
                    Err(Problem::Unsupported(_)) => return Interpreter.load(wasm, number, most_memory),
                    Err(Problem::Wrong(why)) => return Err(why),
                };
                let numbers: Rc<[usize]> = numbers.into();
                self.keep(Kept { wasm: wasm.to_vec(), most_memory, module: module.clone(), numbers: numbers.clone() });
                (module, numbers)
            }
        };
        let mut program = Program::new(module).ok_or("there isn't enough memory")?;
        program.start("_start", &[]).ok_or("it has no `_start`")?;
        Ok(Box::new(Running { program, numbers, waiting: false, cores: self.cores, away: None, size: 0 }))
    }
}

impl Instance for Running {
    fn run(&mut self, share: u64, call: Calling) -> Ran {
        if self.waiting {
            return Ran::Later;
        }
        let mut share = share;
        loop {
            let stop = match (self.cores, self.away) {
                (Some(cores), Some(core)) => self.come_back(cores, core),
                _ => self.go_on(&mut share),
            };
            let Some(stop) = stop else { return Ran::Away };
            let function = match stop {
                Stop::Share => return Ran::Share,
                Stop::Done => return Ran::Ended(0),
                Stop::Failed(why) => return Ran::Failed(why.to_string()),
                Stop::Call(function) => function,
            };
            let mut arguments = [0; ARGUMENTS];
            let given = self.program.arguments(function);
            let count = given.len().min(ARGUMENTS);
            arguments[..count].copy_from_slice(&given[..count]);
            match call(self.numbers[function as usize], &arguments[..count], self.program.memory()) {
                Called::Value(value) => self.program.answer(value),
                Called::Later => {
                    self.waiting = true;
                    return Ran::Later;
                }
                Called::Exit(status) => return Ran::Ended(status),
            }
        }
    }

    fn answer(&mut self, value: u64) {
        self.program.answer(value);
        self.waiting = false;
    }

    fn memory(&mut self) -> &mut [u8] {
        self.program.memory()
    }

    fn size(&mut self) -> usize {
        if self.away.is_some() {
            self.size
        } else {
            self.program.size()
        }
    }
}
