//! What the architecture-specific kernel provides to the portable core.

use crate::engine::Engine;
use crate::files::Disk;
use crate::net::Card;
use alloc::boxed::Box;
use alloc::vec::Vec;

/// Hardware services.
pub trait Host {
    /// Write bytes to the console (screen and/or serial).
    fn console_write(&mut self, data: &[u8]);
    /// The next byte from the keyboard or serial port, if there is one. Never waits.
    fn console_poll(&mut self) -> Option<u8>;
    /// The columns and rows of the console.
    fn size(&self) -> (usize, usize) {
        (80, 25)
    }
    /// Monotonic nanoseconds since boot.
    fn monotonic_ns(&mut self) -> u64;
    /// Nanoseconds since the Unix epoch (the RTC, or monotonic time if there is none).
    fn realtime_ns(&mut self) -> u64 {
        self.monotonic_ns()
    }
    /// Called again and again while every program waits for something.
    fn idle(&mut self) {
        core::hint::spin_loop();
    }
    /// A number that grows as fast as possible, a few times in each microsecond at least
    fn ticks(&mut self) -> u64 {
        self.monotonic_ns()
    }
    /// Fills `out` with random numbers that the hardware makes. False if it can't. They are mixed with others.
    fn random(&mut self, _out: &mut [u8]) -> bool {
        false
    }
    /// All disks. Only those with the mark of MuruOS are used. Asked for once.
    fn disks(&mut self) -> Vec<Box<dyn Disk>> {
        Vec::new()
    }
    /// How many bytes of memory there are for everything
    fn memory(&self) -> usize {
        256 << 20
    }
    /// The network card, if there is one. Asked for once.
    fn card(&mut self) -> Option<Box<dyn Card>> {
        None
    }
    /// What runs the instructions of programs. Asked for once.
    #[cfg(feature = "interpreter")]
    fn engine(&mut self) -> Box<dyn Engine> {
        Box::new(crate::interpreter::Interpreter)
    }
    #[cfg(not(feature = "interpreter"))]
    fn engine(&mut self) -> Box<dyn Engine>;
    /// Power off or halt. Never returns.
    fn shutdown(&mut self) -> !;
}

/// Stands in for the hardware in a program that isn't the one running.
pub struct NoHost;

impl Host for NoHost {
    #[cfg(not(feature = "interpreter"))]
    fn engine(&mut self) -> Box<dyn Engine> {
        unreachable!("the kernel asks the hardware for it")
    }
    fn console_write(&mut self, _: &[u8]) {}
    fn console_poll(&mut self) -> Option<u8> {
        None
    }
    fn monotonic_ns(&mut self) -> u64 {
        0
    }
    fn shutdown(&mut self) -> ! {
        unreachable!("only the running program can turn the machine off")
    }
}
