//! The screen of the computer of Circuits (github.com/meringu/circuits), if there is one. It shows pixels from any place in the
//! memory.

use alloc::vec;
use core::cell::Cell;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use muru_core::console::Console;
use muru_core::fbcon::{Framebuffer, PixelFormat};

/// The width and the height, or 0 without a screen
const SIZE: *const u32 = 0x1100_0000 as _;
/// Where the picture is, from the next one on
const PICTURE: *mut u64 = 0x1100_0008 as _;

/// Scrolling needs to copy the picture only when it is at the end of the buffer, which has room for so many.
const PICTURES: usize = 4;

struct Shown(Cell<Option<Console<Framebuffer>>>);

// SAFETY: there is one processor, and interrupts never run anything of the kernel.
unsafe impl Sync for Shown {}

static SCREEN: Shown = Shown(Cell::new(None));
static BUFFER: AtomicUsize = AtomicUsize::new(0);

/// Only a processor with the mode for programs can be asked for a screen. Others have nothing at these addresses.
pub fn start() {
    let (width, height) = unsafe { (read_volatile(SIZE) as usize, read_volatile(SIZE.add(1)) as usize) };
    if width == 0 {
        return;
    }
    let buffer = vec![0u64; width * height * 4 * PICTURES / 8].leak();
    BUFFER.store(buffer.as_ptr() as usize, Relaxed);
    // SAFETY: it is the same memory, and nobody else has it.
    let bytes = unsafe { core::slice::from_raw_parts_mut(buffer.as_mut_ptr().cast::<u8>(), buffer.len() * 8) };
    let show = |at| unsafe { write_volatile(PICTURE, (BUFFER.load(Relaxed) + at) as u64) };
    let screen = Framebuffer::new(bytes, width, height, width, 4, PixelFormat::Bgr).with_show(show);
    SCREEN.0.set(Some(Console::new(screen)));
}

/// An error while it writes leaves the screen as it is, and the message goes only to the serial port.
pub fn write(data: &[u8]) {
    if let Some(mut console) = SCREEN.0.take() {
        console.write(data);
        SCREEN.0.set(Some(console));
    }
}

/// Columns and rows
pub fn size() -> Option<(usize, usize)> {
    let console = SCREEN.0.take()?;
    let size = console.size();
    SCREEN.0.set(Some(console));
    Some(size)
}
