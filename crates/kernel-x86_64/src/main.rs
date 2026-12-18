#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]

extern crate alloc;

mod cpu;
mod input;
mod serial;
mod time;

use alloc::boxed::Box;
use bootloader_api::config::Mapping;
use bootloader_api::info::MemoryRegionKind;
use bootloader_api::{entry_point, BootInfo, BootloaderConfig};
use core::fmt::{self, Write};
use linked_list_allocator::LockedHeap;
use muru_core::host::Host;
use muru_core::shell::Shell;
use muru_core::vfs::Vfs;
use spin::Mutex;
use x86_64::instructions::port::Port;

#[global_allocator]
static ALLOCATOR: LockedHeap = LockedHeap::empty();

pub static BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut c = BootloaderConfig::new_default();
    // wasmi's interpreter and the shell recurse; give the kernel a roomy stack.
    c.kernel_stack_size = 8 * 1024 * 1024;
    c.mappings.physical_memory = Some(Mapping::Dynamic);
    c
};
entry_point!(kmain, config = &BOOTLOADER_CONFIG);

static INITRAMFS: &[u8] = include_bytes!("../../../target/initramfs.tar");

static FB: Mutex<Option<muru_core::fbcon::Console>> = Mutex::new(None);

/// Output to both the serial port and the screen.
pub fn console_write(data: &[u8]) {
    serial::write(data);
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

#[macro_export]
macro_rules! println {
    ($($arg:tt)*) => {{ let _ = core::fmt::Write::write_fmt(&mut $crate::Out, format_args!("{}\n", format_args!($($arg)*))); }};
}
struct X86Host {
    input: input::Input,
}

impl Host for X86Host {
    fn console_write(&mut self, data: &[u8]) {
        console_write(data);
    }
    fn console_read(&mut self, buf: &mut [u8]) -> usize {
        loop {
            if let Some(b) = self.input.poll() {
                buf[0] = b;
                return 1;
            }
            core::hint::spin_loop();
        }
    }
    fn monotonic_ns(&mut self) -> u64 {
        time::monotonic_ns()
    }
    fn realtime_ns(&mut self) -> u64 {
        time::realtime_ns()
    }
    fn random(&mut self, buf: &mut [u8]) {
        time::random(buf)
    }
    fn shutdown(&mut self) -> ! {
        unsafe {
            Port::<u16>::new(0x604).write(0x2000); // QEMU q35 / newer
            Port::<u16>::new(0xB004).write(0x2000); // QEMU older, Bochs
            Port::<u16>::new(0x4004).write(0x3400); // Cloud Hypervisor
        }
        console_write(b"\nIt is now safe to turn off the computer.\n");
        loop {
            x86_64::instructions::hlt();
        }
    }
}

fn kmain(boot_info: &'static mut BootInfo) -> ! {
    serial::init();
    cpu::init();
    if let Some(fb) = boot_info.framebuffer.as_mut() {
        // The console keeps the buffer for the rest of the kernel's life.
        use bootloader_api::info::PixelFormat as P;
        use muru_core::fbcon::{Console, PixelFormat};
        let fb: &'static mut bootloader_api::info::FrameBuffer = unsafe { &mut *(fb as *mut _) };
        let i = fb.info();
        let format = match i.pixel_format {
            P::Bgr => PixelFormat::Bgr,
            P::U8 => PixelFormat::Gray,
            _ => PixelFormat::Rgb,
        };
        *FB.lock() = Some(Console::new(fb.buffer_mut(), i.width, i.height, i.stride, i.bytes_per_pixel, format));
    }

    // Use the biggest usable region above 1 MiB as the heap, through the bootloader's physical mapping.
    let offset = boot_info.physical_memory_offset.into_option().expect("physical memory is not mapped");
    let region = boot_info
        .memory_regions
        .iter()
        .filter(|r| r.kind == MemoryRegionKind::Usable && r.start >= 0x10_0000)
        .max_by_key(|r| r.end - r.start)
        .expect("no usable memory");
    let size = ((region.end - region.start) as usize).min(2 << 30);
    unsafe { ALLOCATOR.lock().init((offset + region.start) as *mut u8, size) };

    time::init();

    println!("MuruOS 0.2 on x86_64: {} MiB heap, tsc ok", size >> 20);

    let mut fs = Vfs::new();
    if let Err(e) = fs.load_tar(INITRAMFS) {
        println!("initramfs: {e:?}");
    }
    let host = Box::new(X86Host { input: input::Input::new() });
    let mut sh = Shell::new(fs, host);
    sh.install_multicall();
    if let Ok(motd) = sh.fs().resolve(muru_core::vfs::ROOT, "/etc/motd").and_then(|n| sh.fs().read_all(n).map(|d| d.to_vec())) {
        console_write(&motd);
    }
    sh.run()
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    let _ = writeln!(Out, "\nKERNEL PANIC: {info}");
    loop {
        x86_64::instructions::hlt();
    }
}
