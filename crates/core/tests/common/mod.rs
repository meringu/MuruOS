//! What runs the programs of the tests

use muru_core::cores::Cores;
use muru_core::engine::Engine;
use muru_core::interpreter::Interpreter;
use muru_core::native::{Code, Native};
use std::ffi::c_void;

unsafe extern "C" {
    fn mmap(at: *mut c_void, size: usize, access: i32, flags: i32, file: i32, offset: i64) -> *mut c_void;
    fn munmap(at: *mut c_void, size: usize) -> i32;
}

struct Pages(*mut c_void, usize);

impl Code for Pages {
    fn address(&self) -> usize {
        self.0 as usize
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        unsafe { munmap(self.0, self.1) };
    }
}

#[allow(dead_code)]
pub fn place(code: Vec<u8>) -> Box<dyn Code> {
    // A module without functions has no code.
    let size = code.len().max(1);
    const READ_WRITE_RUN: i32 = 7;
    const PRIVATE_WITHOUT_FILE: i32 = 0x22;
    let at = unsafe { mmap(std::ptr::null_mut(), size, READ_WRITE_RUN, PRIVATE_WITHOUT_FILE, -1, 0) };
    assert!(at as isize != -1);
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), at.cast(), code.len()) };
    Box::new(Pages(at, size))
}

/// Threads that do what the other cores of a computer do
#[allow(dead_code)]
pub fn cores(count: usize) -> &'static Cores {
    let cores: &'static Cores = Box::leak(Box::new(Cores::new(|| {})));
    for _ in 0..count {
        std::thread::spawn(|| cores.serve(|| std::thread::sleep(std::time::Duration::from_micros(50))));
    }
    while cores.count() < count {
        std::thread::yield_now();
    }
    cores
}

/// Compiles programs, or interprets them if `MURU_ENGINE` is `interpreter`.
#[allow(dead_code)]
pub fn engine() -> Box<dyn Engine> {
    engine_with(2)
}

/// The same with so many other cores
#[allow(dead_code)]
pub fn engine_with(count: usize) -> Box<dyn Engine> {
    if std::env::var("MURU_ENGINE").is_ok_and(|e| e == "interpreter") {
        return Box::new(Interpreter);
    }
    Box::new(Native::new(place).with_cores(cores(count)))
}
