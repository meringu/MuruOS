#![no_std]
#![no_main]

extern crate alloc;

mod input;
mod io;
mod serial;
mod time;
mod vga;

use alloc::boxed::Box;
use core::arch::global_asm;
use core::fmt::{self, Write};
use linked_list_allocator::LockedHeap;
use muru_core::ata::{self, Ata};
use muru_core::console::Console;
use muru_core::disk::Disk;
use muru_core::host::Host;
use muru_core::ne2k;
use muru_core::net::Card;
use muru_core::process::Kernel;
use muru_core::vfs::Vfs;
use spin::Mutex;

#[global_allocator]
static ALLOCATOR: LockedHeap = LockedHeap::empty();

static INITRAMFS: &[u8] = include_bytes!("../../../target/initramfs.tar");

static SCREEN: Mutex<Option<Console<vga::Vga>>> = Mutex::new(None);

// Multiboot 1 header: magic, flags (page-align modules + memory info), checksum.
global_asm!(
    r#"
.section .multiboot, "a"
.align 4
.long 0x1BADB002
.long 0x00000003
.long -(0x1BADB002 + 0x00000003)

.section .text
.global _start
_start:
    cli
    lea   esp, [__stack_top]
    push  ebx          // multiboot info
    push  eax          // magic
    call  kmain
1:  hlt
    jmp   1b
"#
);

pub fn console_write(data: &[u8]) {
    serial::write(data);
    if let Some(v) = SCREEN.lock().as_mut() {
        v.write(data);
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

struct I686Host {
    input: input::Input,
    disk: Option<Ata>,
}

impl Host for I686Host {
    fn console_write(&mut self, data: &[u8]) {
        console_write(data);
    }
    fn console_poll(&mut self) -> Option<u8> {
        self.input.poll()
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
    fn disk(&mut self) -> Option<&mut dyn Disk> {
        self.disk.as_mut().map(|d| d as _)
    }
    fn card(&mut self) -> Option<Box<dyn Card>> {
        ne2k::find().map(|c| Box::new(c) as _)
    }
    fn shutdown(&mut self) -> ! {
        unsafe {
            io::outw(0x604, 0x2000);
            io::outw(0xB004, 0x2000);
            io::outw(0x4004, 0x3400);
        }
        console_write(b"\nIt is now safe to turn off the computer.\n");
        loop {
            unsafe { core::arch::asm!("hlt") };
        }
    }
}

#[no_mangle]
extern "C" fn kmain(magic: u32, mbi: *const u32) -> ! {
    serial::init();
    *SCREEN.lock() = Some(Console::new(vga::Vga::new()));

    unsafe extern "C" {
        static __kernel_end: u8;
    }
    let heap_start = (&raw const __kernel_end) as usize;
    // Multiboot info: flags at +0; mem_upper (KiB above 1 MiB) at +8 if bit 0; memory map at +44/+48 if bit 6.
    let flags = if magic == 0x2BADB002 { unsafe { *mbi } } else { 0 };
    let mut end_of_ram = (1usize << 20) + 64 * 1024 * 1024;
    if flags & 1 != 0 {
        end_of_ram = (1 << 20) + unsafe { *mbi.add(2) as usize } * 1024;
    }
    if flags & (1 << 6) != 0 {
        // The map entry that holds the kernel tells us where usable RAM ends.
        let (len, mut at) = unsafe { (*mbi.add(11) as usize, *mbi.add(12) as usize) };
        let end = at + len;
        while at < end {
            let (size, base, rlen, kind) = unsafe {
                (
                    (at as *const u32).read_unaligned() as usize,
                    ((at + 4) as *const u64).read_unaligned(),
                    ((at + 12) as *const u64).read_unaligned(),
                    ((at + 20) as *const u32).read_unaligned(),
                )
            };
            if kind == 1 && base <= heap_start as u64 && base + rlen > heap_start as u64 {
                end_of_ram = ((base + rlen).min(usize::MAX as u64)) as usize;
            }
            at += size + 4;
        }
    }
    let size = end_of_ram.saturating_sub(heap_start).min(256 << 20);
    unsafe { ALLOCATOR.lock().init(heap_start as *mut u8, size) };

    time::init();
    println!("MuruOS 0.3 on i686: {} MiB heap", size >> 20);

    let mut fs = Vfs::new();
    if let Err(e) = fs.load_tar(INITRAMFS) {
        println!("initramfs: {e:?}");
    }
    let host = Box::new(I686Host { input: input::Input::new(), disk: ata::find() });
    Kernel::new(fs, host).run_shell()
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    let _ = writeln!(Out, "\nKERNEL PANIC: {info}");
    loop {
        unsafe { core::arch::asm!("hlt") };
    }
}
