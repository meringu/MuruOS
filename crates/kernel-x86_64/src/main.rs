#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]

extern crate alloc;

mod cores;
mod cpu;
mod input;
mod serial;

use alloc::boxed::Box;
use alloc::vec::Vec;
use bootloader_api::config::Mapping;
use bootloader_api::info::MemoryRegionKind;
use bootloader_api::{entry_point, BootInfo, BootloaderConfig};
use core::fmt::{self, Write};
use linked_list_allocator::LockedHeap;
use muru_core::ahci;
use muru_core::ata;
use muru_core::console::Console;
use muru_core::engine::Engine;
use muru_core::fbcon::{Framebuffer, PixelFormat};
use muru_core::files::Disk;
use muru_core::host::Host;
use muru_core::native::{self, Native};
use muru_core::ne2k;
use muru_core::net::Card;
use muru_core::nvme;
use muru_core::pc::{self, Clock};
use muru_core::process::Kernel;
use muru_core::virtio::Bus;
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

static FB: Mutex<Option<Console<Framebuffer>>> = Mutex::new(None);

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
    clock: Clock,
}

impl Host for X86Host {
    fn engine(&mut self) -> Box<dyn Engine> {
        Box::new(Native::new(native::in_place).with_cores(&cores::CORES))
    }
    fn console_write(&mut self, data: &[u8]) {
        console_write(data);
    }
    fn console_poll(&mut self) -> Option<u8> {
        self.input.poll()
    }
    fn size(&self) -> (usize, usize) {
        FB.lock().as_ref().map_or((80, 25), |c| c.size())
    }
    fn monotonic_ns(&mut self) -> u64 {
        self.clock.monotonic_ns()
    }
    fn realtime_ns(&mut self) -> u64 {
        self.clock.realtime_ns()
    }
    fn ticks(&mut self) -> u64 {
        pc::ticks()
    }
    fn random(&mut self, out: &mut [u8]) -> bool {
        pc::random(out) || Bus::Pci.random(out)
    }
    fn disks(&mut self) -> Vec<Box<dyn Disk>> {
        let mut disks = ata::find();
        disks.extend(ahci::find());
        disks.extend(nvme::find());
        disks.extend(Bus::Pci.disks());
        disks
    }
    fn memory(&self) -> usize {
        ALLOCATOR.lock().size()
    }
    fn card(&mut self) -> Option<Box<dyn Card>> {
        ne2k::find().map(|c| Box::new(c) as _).or_else(|| Bus::Pci.card())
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
    cpu::start_floats();
    if let Some(fb) = boot_info.framebuffer.as_mut() {
        // The console keeps the buffer for the rest of the kernel's life.
        use bootloader_api::info::PixelFormat as P;
        let fb: &'static mut bootloader_api::info::FrameBuffer = unsafe { &mut *(fb as *mut _) };
        let i = fb.info();
        let format = match i.pixel_format {
            P::Bgr => PixelFormat::Bgr,
            P::U8 => PixelFormat::Gray,
            _ => PixelFormat::Rgb,
        };
        let screen = Framebuffer::new(fb.buffer_mut(), i.width, i.height, i.stride, i.bytes_per_pixel, format);
        *FB.lock() = Some(Console::new(screen));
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
    let start = (offset + region.start) as usize;
    unsafe {
        cpu::allow_code(offset, start as u64, size as u64);
        ALLOCATOR.lock().init(start as *mut u8, size);
    }
    muru_core::memory::set(start, size, region.start as usize);

    let mut clock = Clock::start();
    cores::start(boot_info.rsdp_addr.into_option(), offset, &boot_info.memory_regions, &mut clock);
    println!("MuruOS 0.3 on x86_64: {}, {} MiB heap", cores::CORES.describe(), size >> 20);

    let host = Box::new(X86Host { input: input::Input::new(), clock });
    Kernel::new(INITRAMFS, host).run_shell()
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    let _ = writeln!(Out, "\nKERNEL PANIC: {info}");
    loop {
        x86_64::instructions::hlt();
    }
}
