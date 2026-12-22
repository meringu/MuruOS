//! The ports of a PC

use core::arch::asm;

pub fn read8(port: u16) -> u8 {
    let value;
    unsafe { asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack)) }
    value
}

pub fn write8(port: u16, value: u8) {
    unsafe { asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack)) }
}

pub fn read32(port: u16) -> u32 {
    let value;
    unsafe { asm!("in eax, dx", in("dx") port, out("eax") value, options(nomem, nostack)) }
    value
}

pub fn write32(port: u16, value: u32) {
    unsafe { asm!("out dx, eax", in("dx") port, in("eax") value, options(nomem, nostack)) }
}

/// Fills `data`, two bytes at a time. An odd one at the end is left out.
pub fn read_all(port: u16, data: &mut [u8]) {
    let n = data.len() / 2;
    unsafe {
        #[cfg(target_arch = "x86")]
        asm!("rep insw", in("dx") port, inout("edi") data.as_mut_ptr() => _, inout("ecx") n => _);
        #[cfg(target_arch = "x86_64")]
        asm!("rep insw", in("dx") port, inout("rdi") data.as_mut_ptr() => _, inout("rcx") n => _);
    }
}

/// Writes `data` in the same way.
pub fn write_all(port: u16, data: &[u8]) {
    let n = data.len() / 2;
    unsafe {
        // The compiler keeps `esi` for itself.
        #[cfg(target_arch = "x86")]
        asm!("xchg esi, {0}", "rep outsw", "xchg esi, {0}", inout(reg) data.as_ptr() => _, in("dx") port,
            inout("ecx") n => _);
        #[cfg(target_arch = "x86_64")]
        asm!("rep outsw", inout("rsi") data.as_ptr() => _, in("dx") port, inout("rcx") n => _);
    }
}
