#![no_std]
#![no_main]

extern crate alloc;

mod boot;
mod cores;
#[cfg(any(feature = "rpi3", feature = "rpi4"))]
mod mailbox;
mod mmu;
mod platform;
mod time;
mod uart;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::fmt::{self, Write};
use linked_list_allocator::LockedHeap;
use muru_core::console::Console;
use muru_core::engine::Engine;
use muru_core::fbcon::{Framebuffer, PixelFormat};
use muru_core::files::Disk;
use muru_core::host::Host;
use muru_core::native::{self, Native};
use muru_core::process::Kernel;
use platform::p;
use spin::Mutex;

#[global_allocator]
static ALLOCATOR: LockedHeap = LockedHeap::empty();

static INITRAMFS: &[u8] = include_bytes!("../../../target/initramfs.tar");

static FB: Mutex<Option<Console<Framebuffer>>> = Mutex::new(None);

const HEAP_SIZE: usize = 256 << 20;

pub fn console_write(data: &[u8]) {
    uart::write(data);
    if let Some(c) = FB.lock().as_mut() {
        c.write(data);
    }
}

pub struct Out;
impl Write for Out {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        console_write(s.as_bytes());
        Ok(())
    }
}
macro_rules! println {
    ($($arg:tt)*) => {{ let _ = core::fmt::Write::write_fmt(&mut $crate::Out, format_args!("{}\n", format_args!($($arg)*))); }};
}

struct Aarch64Host {
    /// Nanoseconds since 1970 at the start
    date: u64,
}

#[cfg(feature = "virt")]
const VIRTIO: muru_core::virtio::Bus = muru_core::virtio::Bus::Memory { first: 0x0a00_0000, step: 0x200, places: 32 };

impl Host for Aarch64Host {
    fn engine(&mut self) -> Box<dyn Engine> {
        Box::new(Native::new(native::in_place).with_cores(&cores::CORES))
    }
    fn console_write(&mut self, data: &[u8]) {
        console_write(data);
    }
    fn console_poll(&mut self) -> Option<u8> {
        uart::try_read()
    }
    fn size(&self) -> (usize, usize) {
        FB.lock().as_ref().map_or((80, 25), |c| c.size())
    }
    fn monotonic_ns(&mut self) -> u64 {
        time::monotonic_ns()
    }
    fn realtime_ns(&mut self) -> u64 {
        self.date + time::monotonic_ns()
    }
    fn ticks(&mut self) -> u64 {
        time::count()
    }
    fn random(&mut self, out: &mut [u8]) -> bool {
        #[cfg(feature = "virt")]
        return time::random(out) || VIRTIO.random(out);
        #[cfg(not(feature = "virt"))]
        time::random(out)
    }
    fn disks(&mut self) -> Vec<Box<dyn Disk>> {
        #[cfg(feature = "virt")]
        return VIRTIO.disks();
        #[cfg(not(feature = "virt"))]
        Vec::new()
    }
    fn memory(&self) -> usize {
        HEAP_SIZE
    }
    #[cfg(feature = "virt")]
    fn card(&mut self) -> Option<Box<dyn muru_core::net::Card>> {
        VIRTIO.card()
    }
    fn shutdown(&mut self) -> ! {
        console_write(b"\nPowering off.\n");
        if p::PSCI {
            // PSCI SYSTEM_OFF over HVC (QEMU virt) or SMC.
            unsafe {
                core::arch::asm!("ldr w0, =0x84000008", "hvc #0", out("x0") _);
                core::arch::asm!("ldr w0, =0x84000008", "smc #0", out("x0") _);
            }
        } else if p::PM_BASE != 0 {
            // Raspberry Pi: ask the watchdog for a reset into the "halt" partition.
            unsafe {
                let pm = p::PM_BASE as *mut u32;
                core::ptr::write_volatile(pm.add(0x1c / 4), 0x5A00_0000 | 0x555); // RSTS
                core::ptr::write_volatile(pm.add(0x24 / 4), 0x5A00_0000 | 10); // WDOG
                core::ptr::write_volatile(pm.add(0x20 / 4), 0x5A00_0000 | 0x20);
                // RSTC: full reset
            }
        }
        loop {
            unsafe { core::arch::asm!("wfe") };
        }
    }
}

#[no_mangle]
extern "C" fn kmain(_dtb: usize) -> ! {
    // Before the MMU is on: board setup that must not be cached.
    #[allow(unused_mut)]
    let mut clock = None;
    #[allow(unused_mut)]
    let mut fb_info: Option<(usize, usize, usize, usize, usize, bool)> = None;
    #[cfg(any(feature = "rpi3", feature = "rpi4"))]
    {
        // The firmware's UART clock is not guaranteed; pin it so the divisor is known.
        if mailbox::set_uart_clock(4_000_000) {
            clock = Some(4_000_000);
        }
        configure_gpio_uart();
        if let Some(f) = mailbox::framebuffer(1280, 720)
            .or_else(|| mailbox::framebuffer(1024, 768))
            .or_else(|| mailbox::framebuffer(640, 480))
        {
            fb_info = Some((f.addr, f.size, f.width, f.height, f.pitch, f.rgb));
        }
    }
    uart::init(clock);
    unsafe { mmu::enable(fb_info.map(|f| (f.0, f.0 + f.1))) };

    unsafe extern "C" {
        static __kernel_end: u8;
    }
    let heap_start = (&raw const __kernel_end) as usize;
    unsafe { ALLOCATOR.lock().init(heap_start as *mut u8, HEAP_SIZE) };

    if let Some((addr, size, w, h, pitch, rgb)) = fb_info {
        let buf = unsafe { core::slice::from_raw_parts_mut(addr as *mut u8, size) };
        let format = if rgb { PixelFormat::Rgb } else { PixelFormat::Bgr };
        *FB.lock() = Some(Console::new(Framebuffer::new(buf, w, h, pitch / 4, 4, format)));
    }

    cores::start();
    let cores = cores::CORES.describe();
    println!("MuruOS 0.3 on aarch64 ({}): {cores}, {} MiB heap at {heap_start:#x}", p::NAME, HEAP_SIZE >> 20);

    let host = Box::new(Aarch64Host { date: time::date() });
    Kernel::new(INITRAMFS, host).run_shell()
}

/// Route PL011 to GPIO 14/15 (alt function 0) and turn pulls off.
#[cfg(any(feature = "rpi3", feature = "rpi4"))]
fn configure_gpio_uart() {
    use core::ptr::{read_volatile, write_volatile};
    unsafe {
        let gpio = p::GPIO_BASE as *mut u32;
        let mut sel = read_volatile(gpio.add(1)); // GPFSEL1: pins 10-19
        sel &= !((7 << 12) | (7 << 15));
        sel |= (4 << 12) | (4 << 15); // ALT0
        write_volatile(gpio.add(1), sel);
        #[cfg(feature = "rpi4")]
        {
            // GPIO_PUP_PDN_CNTRL_REG0 at 0xE4: pins 14, 15 -> no pull.
            let r = gpio.add(0xE4 / 4);
            let v = read_volatile(r) & !((3 << 28) | (3 << 30));
            write_volatile(r, v);
        }
        #[cfg(feature = "rpi3")]
        {
            write_volatile(gpio.add(0x94 / 4), 0); // GPPUD: off
            for _ in 0..150 {
                core::arch::asm!("nop")
            }
            write_volatile(gpio.add(0x98 / 4), (1 << 14) | (1 << 15));
            for _ in 0..150 {
                core::arch::asm!("nop")
            }
            write_volatile(gpio.add(0x98 / 4), 0);
        }
    }
}

#[no_mangle]
extern "C" fn exception(kind: u64, esr: u64, elr: u64, far: u64) {
    let _ = writeln!(Out, "\nEXCEPTION kind={kind} ESR={esr:#x} ELR={elr:#x} FAR={far:#x}");
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    let _ = writeln!(Out, "\nKERNEL PANIC: {info}");
    loop {
        unsafe { core::arch::asm!("wfe") };
    }
}
