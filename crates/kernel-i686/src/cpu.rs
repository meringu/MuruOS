use core::arch::asm;
use core::arch::x86::__cpuid;

/// Turns on the instructions for floats. Only compiled programs use them. False if the processor is older than SSE2.
pub fn start_floats() -> bool {
    const FXSR: u32 = 1 << 24;
    const SSE2: u32 = 1 << 26;
    if __cpuid(1).edx & (FXSR | SSE2) != FXSR | SSE2 {
        return false;
    }
    unsafe {
        asm!(
            "mov {0}, cr0",
            // Not emulated, and no exception after a change of tasks
            "and {0}, ~(1 << 2 | 1 << 3)",
            "or {0}, 1 << 1",
            "mov cr0, {0}",
            "mov {0}, cr4",
            // OSFXSR and OSXMMEXCPT
            "or {0}, 3 << 9",
            "mov cr4, {0}",
            "fninit",
            out(reg) _
        );
    }
    true
}
