//! 64-bit RISC-V, on the machine `virt` of QEMU and others like it
//!
//! The kernel starts at 0x8000_0000 in machine mode, and stays in it. It needs no firmware, no floating-point registers and
//! no interrupt controller. These are the control registers that it uses: `mhartid`, `mtvec`, `mie`, and after an error
//! `mcause`, `mepc` and `mtval`.

#![no_std]
#![no_main]

extern crate alloc;

mod programs;
mod screen;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::arch::{asm, global_asm};
use core::fmt::{self, Write};
use core::ptr::{read_volatile, write_volatile};
use linked_list_allocator::LockedHeap;
use muru_core::engine::Engine;
use muru_core::files::Disk;
use muru_core::host::Host;
use muru_core::interpreter::Interpreter;
use muru_core::net::Card;
use muru_core::process::Kernel;
use muru_core::virtio::Bus;

/// Writing this number here turns the machine off.
const POWER: *mut u32 = 0x10_0000 as _;
const OFF: u32 = 0x5555;
/// The date, in nanoseconds since 1970. Reading the lower half keeps the upper one for the next read.
const DATE: *const u32 = 0x10_1000 as _;
const TIMER_AT: *mut u64 = 0x0200_4000 as _;
const TIME: *const u64 = 0x0200_bff8 as _;
/// Nanoseconds for each step of `TIME`
const STEP: u64 = 100;
const SERIAL: *mut u8 = 0x1000_0000 as _;
const VIRTIO: Bus = Bus::Memory { first: 0x1000_1000, step: 0x1000, places: 8 };

/// The kernel uses 256 MB, however much there is.
const END: usize = 0x9000_0000;

global_asm!(
    r#"
.section .text.start
.global _start
_start:
    csrr  t0, mhartid
    bnez  t0, 3f
    la    sp, __stack_top
    la    t0, trap
    csrw  mtvec, t0
    csrw  mie, zero
    la    t0, __bss_start
    la    t1, __bss_end
1:  bgeu  t0, t1, 2f
    sd    zero, 0(t0)
    addi  t0, t0, 8
    j     1b
2:  call  main
3:  csrw  mie, zero
4:  wfi
    j     4b

.balign 4
trap:
    csrr  a0, mcause
    csrr  a1, mepc
    csrr  a2, mtval
    la    sp, __stack_top
    call  trapped
"#
);

#[global_allocator]
static ALLOCATOR: LockedHeap = LockedHeap::empty();

static IMAGE: &[u8] = include_bytes!("../../../target/initramfs.tar");

/// The serial port, a 16550
struct Serial;

impl Serial {
    const INTERRUPTS: usize = 1;
    const QUEUES: usize = 2;
    const FORM: usize = 3;
    const STATE: usize = 5;

    fn start() {
        unsafe {
            write_volatile(SERIAL.add(Serial::INTERRUPTS), 0);
            // 8 bits, no parity, 1 stop bit
            write_volatile(SERIAL.add(Serial::FORM), 3);
            write_volatile(SERIAL.add(Serial::QUEUES), 1);
        }
    }

    fn read() -> Option<u8> {
        unsafe { (read_volatile(SERIAL.add(Serial::STATE)) & 1 != 0).then(|| read_volatile(SERIAL)) }
    }

    fn write(data: &[u8]) {
        let put = |byte| unsafe {
            while read_volatile(SERIAL.add(Serial::STATE)) & 1 << 5 == 0 {}
            write_volatile(SERIAL, byte);
        };
        for &byte in data {
            if byte == b'\n' {
                put(b'\r');
            }
            put(byte);
        }
    }
}

/// Output to both the serial port and the screen
fn console_write(data: &[u8]) {
    Serial::write(data);
    screen::write(data);
}

struct Out;

impl Write for Out {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        console_write(text.as_bytes());
        Ok(())
    }
}

fn time() -> u64 {
    unsafe { read_volatile(TIME) }
}

struct RiscvHost {
    /// Nanoseconds since 1970 when `TIME` was 0
    date: u64,
}

impl Host for RiscvHost {
    fn console_write(&mut self, data: &[u8]) {
        console_write(data);
    }
    fn console_poll(&mut self) -> Option<u8> {
        Serial::read()
    }
    fn size(&self) -> (usize, usize) {
        screen::size().unwrap_or((80, 25))
    }
    fn monotonic_ns(&mut self) -> u64 {
        time() * STEP
    }
    fn realtime_ns(&mut self) -> u64 {
        self.date + time() * STEP
    }
    fn ticks(&mut self) -> u64 {
        time()
    }
    fn random(&mut self, out: &mut [u8]) -> bool {
        VIRTIO.random(out)
    }
    /// Sleeps for a millisecond. The timer wakes the processor, but interrupts are off, so nothing else happens.
    fn idle(&mut self) {
        const TIMER: usize = 1 << 7;
        unsafe {
            write_volatile(TIMER_AT, time() + 1_000_000 / STEP);
            asm!("csrw mie, {}", "wfi", "csrw mie, zero", in(reg) TIMER);
        }
    }
    fn disks(&mut self) -> Vec<Box<dyn Disk>> {
        VIRTIO.disks()
    }
    fn memory(&self) -> usize {
        END - heap()
    }
    fn card(&mut self) -> Option<Box<dyn Card>> {
        VIRTIO.card()
    }
    fn engine(&mut self) -> Box<dyn Engine> {
        if programs::has_mode() { Box::new(programs::Processor::default()) } else { Box::new(Interpreter) }
    }
    fn shutdown(&mut self) -> ! {
        unsafe { write_volatile(POWER, OFF) };
        stop()
    }
}

/// Where the memory starts that the kernel can give out
fn heap() -> usize {
    unsafe extern "C" {
        static __kernel_end: u8;
    }
    &raw const __kernel_end as usize
}

#[unsafe(no_mangle)]
extern "C" fn main() -> ! {
    Serial::start();
    unsafe { ALLOCATOR.lock().init(heap() as *mut u8, END - heap()) };
    if programs::has_mode() {
        screen::start();
    }
    let _ = writeln!(Out, "MuruOS 0.3 on riscv64: {} MiB heap", (END - heap()) >> 20);
    let date = unsafe {
        let low = read_volatile(DATE) as u64;
        low | (read_volatile(DATE.add(1)) as u64) << 32
    };
    let host = RiscvHost { date: date.saturating_sub(time() * STEP) };
    Kernel::new(IMAGE, Box::new(host)).run_shell()
}

#[unsafe(no_mangle)]
extern "C" fn trapped(cause: usize, at: usize, value: usize) -> ! {
    let _ = writeln!(Out, "\nEXCEPTION mcause={cause:#x} mepc={at:#x} mtval={value:#x}");
    stop()
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    let _ = writeln!(Out, "\nKERNEL PANIC: {info}");
    stop()
}

fn stop() -> ! {
    loop {
        unsafe { asm!("csrw mie, zero", "wfi") };
    }
}
