//! The engine that compiles programs to machine code. What it doesn't support, the interpreter runs.

use crate::engine::{Called, Calling, Engine, Instance, Ran, ARGUMENTS};
use crate::interpreter::Interpreter;
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;
pub use muru_native::Code;
use muru_native::{Module, Problem, Program, Stop};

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

pub struct Native {
    place: Place,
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
        Native { place, kept: RefCell::default() }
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
}

impl Engine for Native {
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
        Ok(Box::new(Running { program, numbers, waiting: false }))
    }
}

impl Instance for Running {
    fn run(&mut self, share: u64, call: Calling) -> Ran {
        if self.waiting {
            return Ran::Later;
        }
        let mut share = share;
        loop {
            let function = match self.program.run(share) {
                Stop::Share => return Ran::Share,
                Stop::Done => return Ran::Ended(0),
                Stop::Failed(why) => return Ran::Failed(why.to_string()),
                Stop::Call(function) => function,
            };
            share = self.program.left();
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
}
