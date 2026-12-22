//! What runs the instructions of programs. The rest of the kernel only knows the traits here, so a kernel can bring its own
//! engine: `Host::engine` gives it.

use alloc::boxed::Box;
use alloc::string::String;

pub trait Engine {
    /// Checks a program and makes it ready to run from `_start`. Every function that it imports has a number, which `number`
    /// gives for the names of the module and the function. Its memory can't grow over `most_memory` bytes.
    fn load(
        &self,
        wasm: &[u8],
        number: &dyn Fn(&str, &str) -> usize,
        most_memory: usize,
    ) -> Result<Box<dyn Instance>, String>;

    /// How many cores run programs
    fn cores(&self) -> usize {
        1
    }
}

/// One program that runs
pub trait Instance {
    /// Goes on until the program ends, has had its share of about so many instructions, or has called something whose
    /// result isn't there yet. `call` gets the number of a function, its arguments, and the memory. An argument of 32 bits
    /// is in the lower half.
    fn run(&mut self, share: u64, call: Calling) -> Ran;

    /// The result of the call that said `Later`. `run` has to be called after that.
    fn answer(&mut self, value: u64);

    /// The memory, which can be another place after the program ran
    fn memory(&mut self) -> &mut [u8];

    /// The size of the memory. The program can be running on another core.
    fn size(&mut self) -> usize {
        self.memory().len()
    }
}

/// Calls a function of the kernel: its number, the arguments and the memory
pub type Calling<'a> = &'a mut dyn FnMut(usize, &[u64], &mut [u8]) -> Called;

/// What a call of the kernel gives
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Called {
    /// The result. A function without one ignores it, and one with 32 bits takes the lower half.
    Value(u64),
    Later,
    /// The program ends with this status.
    Exit(i32),
}

/// Why a program isn't running any more
#[derive(Debug, Clone, PartialEq)]
pub enum Ran {
    /// It has had its share.
    Share,
    /// It waits for the result of a call.
    Later,
    /// It runs on another core. The next `run` tells whether it still does.
    Away,
    Ended(i32),
    /// It did something impossible, such as dividing by zero.
    Failed(String),
}

/// The most arguments that a function of the kernel has
pub const ARGUMENTS: usize = 12;
