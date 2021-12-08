#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]
#![feature(alloc_error_handler)]

extern crate alloc;

use bootloader::{entry_point, BootInfo};
use core::panic::PanicInfo;
use lazy_static::lazy_static;
use x86_64::VirtAddr;

mod allocator;
mod cpu;
mod fs;
mod memory;
mod program;
mod task;
mod vga_buffer;

entry_point!(kernel_main);

fn kernel_main(boot_info: &'static BootInfo) -> ! {
    println!("Starting MuruOS...");

    cpu::init();

    let phys_mem_offset = VirtAddr::new(boot_info.physical_memory_offset);
    let mut mapper = unsafe { memory::init(phys_mem_offset) };
    let mut frame_allocator =
        unsafe { memory::BootInfoFrameAllocator::init(&boot_info.memory_map) };

    allocator::init_heap(&mut mapper, &mut frame_allocator).expect("heap initialization failed");

    lazy_static! {
        pub static ref TTY_IN: spin::Mutex<fs::stream::Stream> =
            spin::Mutex::new(fs::stream::Stream::new());
        pub static ref TTY_OUT: spin::Mutex<fs::stream::Stream> =
            spin::Mutex::new(fs::stream::Stream::new());
    }

    let mut executor = task::executor::Executor::new();

    executor.spawn(task::Task::new(task::keyboard::print_keypresses(&TTY_IN)));
    executor.spawn(task::Task::new(task::console::print_tty(&TTY_OUT)));
    executor.spawn(task::Task::new(task::mush::run(&TTY_IN, &TTY_OUT)));

    println!("Welcome to...");

    println!(
        r#" __  __                   ____   _____
|  \/  |                 / __ \ / ____|
| \  / |_   _ _ __ _   _| |  | | (___ 
| |\/| | | | | '__| | | | |  | |\___ \
| |  | | |_| | |  | |_| | |__| |____) |
|_|  |_|\__,_|_|   \__,_|\____/|_____/
"#
    );

    executor.run();
}

/// This function is called on panic.
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    println!("{}", info);
    loop {
        x86_64::instructions::hlt();
    }
}

/// This function is called on an allocation error.
#[alloc_error_handler]
fn alloc_error_handler(layout: alloc::alloc::Layout) -> ! {
    panic!("allocation error: {:?}", layout)
}
