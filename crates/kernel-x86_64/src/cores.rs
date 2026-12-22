//! Starts the other cores, which then run programs
//!
//! The ACPI tables say which cores there are. A core starts in the mode of the first PCs, at a page below 1 MB, so a copy
//! of `core_start` goes there. It switches to 64 bits with page tables that also have that page at its own address.

use crate::cpu;
use alloc::vec::Vec;
use bootloader_api::info::{MemoryRegion, MemoryRegionKind};
use core::arch::global_asm;
use core::ptr::{read_unaligned, read_volatile, write_volatile};
use core::sync::atomic::{AtomicU64, Ordering};
use muru_core::cores::{Cores, MOST};
use muru_core::pc::Clock;
use x86_64::instructions::interrupts;
use x86_64::registers::control::{Cr0, Cr3, Cr4};
use x86_64::registers::model_specific::{Efer, Msr};

/// The other cores. They are halted until an interrupt comes.
pub static CORES: Cores = Cores::new(wake);

/// The number of the interrupt that wakes them
pub const WAKE: u8 = 0x40;

const STACK: usize = 64 << 10;

/// The register that has the mode and the address of the local APIC
const MODE: u32 = 0x1b;

/// Where the registers of the local APIC are, or 0 if they are registers of the processor
static APIC: AtomicU64 = AtomicU64::new(0);

// Registers of the local APIC
const ID: u32 = 0x20;
const END: u32 = 0xb0;
const SPURIOUS: u32 = 0xf0;
const COMMAND: u32 = 0x300;
const TARGET: u32 = 0x310;

/// What to send to other cores
const INIT: u32 = 0x4500;
const START: u32 = 0x4600;
const ALL_OTHERS: u32 = 3 << 18 | 1 << 14;

global_asm!(
    r#"
.code16
.global core_start
core_start:
    cli
    cld
    mov   ax, cs
    mov   ds, ax
    // The assembler has no way to write these two addresses: lgdt [core_gdt], mov eax, [core_tables]
    .byte 0x0f, 0x01, 0x16
    .word core_gdt - core_start
    .byte 0x66, 0xa1
    .word core_tables - core_start
    mov   cr3, eax
    mov   eax, 0x20                 // Large entries of page tables
    mov   cr4, eax
    mov   ecx, 0xc0000080
    rdmsr
    or    eax, 0x900                // 64 bits, and pages without code
    wrmsr
    mov   eax, 0x80010001           // With page tables, protected
    mov   cr0, eax
    // A jump to 64-bit code. `start` fills in the address.
    .byte 0x66, 0xea
.global core_far
core_far:
    .long 0
    .word 8
.code64
.global core_long
core_long:
    xor   eax, eax
    mov   ds, ax
    mov   es, ax
    mov   ss, ax
    mov   rsp, [rip + core_stack]
    mov   rdi, [rip + core_real_tables]
    jmp   [rip + core_entry]
.balign 8
core_table:
    .quad 0
    .quad 0x00af9a000000ffff        // Code of 64 bits
.global core_gdt
core_gdt:
    .word 15
    .long 0
.balign 8
.global core_tables
core_tables:      .quad 0
.global core_stack
core_stack:       .quad 0
.global core_real_tables
core_real_tables: .quad 0
.global core_entry
core_entry:       .quad 0
.global core_end
core_end:
"#
);

extern "C" {
    static core_start: u8;
    static core_far: u8;
    static core_long: u8;
    static core_gdt: u8;
    static core_tables: u8;
    static core_stack: u8;
    static core_real_tables: u8;
    static core_entry: u8;
    static core_end: u8;
}

fn read(register: u32) -> u32 {
    match APIC.load(Ordering::Relaxed) {
        0 => unsafe { Msr::new(0x800 + register / 16).read() as u32 },
        base => unsafe { read_volatile((base + register as u64) as *const u32) },
    }
}

fn write(register: u32, value: u32) {
    match APIC.load(Ordering::Relaxed) {
        0 => unsafe { Msr::new(0x800 + register / 16).write(value as u64) },
        base => unsafe { write_volatile((base + register as u64) as *mut u32, value) },
    }
}

fn send(target: u32, command: u32) {
    if APIC.load(Ordering::Relaxed) == 0 {
        // What was written before has to be there for the other core.
        unsafe {
            core::arch::asm!("mfence", "lfence");
            Msr::new(0x800 + COMMAND / 16).write((target as u64) << 32 | command as u64);
        }
        return;
    }
    while read(COMMAND) & 1 << 12 != 0 {
        core::hint::spin_loop();
    }
    write(TARGET, target << 24);
    write(COMMAND, command);
}

fn wake() {
    send(0, ALL_OTHERS | WAKE as u32);
}

/// The interrupt that wakes a core is over.
pub fn end_of_interrupt() {
    write(END, 0);
}

/// Lets a core get interrupts.
fn use_apic() {
    write(SPURIOUS, 0x1ff);
}

/// The numbers of all cores in the ACPI tables. `at` gives where a physical address is.
unsafe fn find(rsdp: u64, at: impl Fn(u64) -> *const u8) -> Vec<u32> {
    let long = |a: *const u8| read_unaligned(a.cast::<u32>());
    let root = at(rsdp);
    let new = *root.add(15) >= 2;
    let (list, size) =
        if new { (read_unaligned(root.add(24).cast::<u64>()), 8) } else { (long(root.add(16)) as u64, 4) };
    let list = at(list);
    let mut found = Vec::new();
    for i in (36..long(list.add(4)) as usize).step_by(size) {
        let entry = list.add(i);
        let table = at(if new { read_unaligned(entry.cast::<u64>()) } else { long(entry) as u64 });
        if core::slice::from_raw_parts(table, 4) != b"APIC" {
            continue;
        }
        let (mut i, end) = (44, long(table.add(4)) as usize);
        while i + 2 <= end {
            let entry = table.add(i);
            let (kind, size) = (*entry, *entry.add(1) as usize);
            let (id, flags) = match kind {
                0 => (*entry.add(3) as u32, long(entry.add(4))),
                9 => (long(entry.add(4)), long(entry.add(8))),
                _ => (0, 0),
            };
            if flags & 1 != 0 && !found.contains(&id) {
                found.push(id);
            }
            i += size.max(2);
        }
    }
    found
}

/// Starts all cores. `offset` is where the bootloader has mapped the physical memory.
pub fn start(rsdp: Option<u64>, offset: u64, regions: &[MemoryRegion], clock: &mut Clock) {
    const PAGE: u64 = 0x1000;
    let Some(rsdp) = rsdp else { return };
    // One page for the code, and three for page tables
    let low = regions.iter().filter(|r| r.kind == MemoryRegionKind::Usable && r.end <= 0xa_0000);
    let Some(page) = low.filter(|r| r.end - r.start.max(0x8000) >= 5 * PAGE && r.end > 0xd000).map(|r| r.end).max()
    else {
        return;
    };
    let page = (page & !(PAGE - 1)) - 4 * PAGE;

    let base = unsafe { Msr::new(MODE).read() };
    if base & 1 << 11 == 0 {
        return;
    }
    let is_new = base & 1 << 10 != 0;
    APIC.store(if is_new { 0 } else { offset + (base & 0xf_ffff_f000) }, Ordering::Relaxed);
    use_apic();
    let own = if is_new { read(ID) } else { read(ID) >> 24 };
    let mut others = unsafe { find(rsdp, |a| (offset + a) as *const u8) };
    others.retain(|&id| id != own && (is_new || id < 0xff));

    let here = |address: u64| (offset + address) as *mut u64;
    let (tables, _) = Cr3::read();
    let tables = tables.start_address().as_u64();
    let first = &raw const core_start;
    let place = |symbol: *const u8| symbol as u64 - first as u64;
    // Safety: nobody else uses these four pages.
    let put = |symbol: *const u8, value: u64| unsafe {
        here(page + place(symbol)).write_unaligned(value);
    };
    unsafe {
        // The tables of the kernel, and the first 2 MB at their own addresses
        core::ptr::copy_nonoverlapping(here(tables), here(page + PAGE), 512);
        here(page + PAGE).write(page + 2 * PAGE | 3);
        core::ptr::write_bytes(here(page + 2 * PAGE), 0, 1024);
        here(page + 2 * PAGE).write(page + 3 * PAGE | 3);
        here(page + 3 * PAGE).write(0x83);
        core::ptr::copy_nonoverlapping(first, here(page).cast::<u8>(), place(&raw const core_end) as usize);
        let far = here(page + place(&raw const core_far)).cast::<u32>();
        far.write_unaligned((page + place(&raw const core_long)) as u32);
        let gdt = here(page + place(&raw const core_gdt)).cast::<u8>();
        // The table with two entries is in front of it.
        gdt.add(2).cast::<u32>().write_unaligned((page + place(&raw const core_gdt) - 16) as u32);
    }
    put(&raw const core_tables, page + PAGE);
    put(&raw const core_real_tables, tables);
    put(&raw const core_entry, core_main as *const () as u64);
    SETTINGS[0].store(Cr0::read_raw(), Ordering::Relaxed);
    SETTINGS[1].store(Cr4::read_raw(), Ordering::Relaxed);
    SETTINGS[2].store(Efer::read_raw(), Ordering::Relaxed);

    let wait = |microseconds: u64, until: &dyn Fn() -> bool| {
        let end = clock.monotonic_ns() + microseconds * 1000;
        while !until() && clock.monotonic_ns() < end {
            core::hint::spin_loop();
        }
        until()
    };
    for (i, &id) in others.iter().take(MOST).enumerate() {
        let stack = Vec::leak(alloc::vec![0u128; STACK / 16]).as_ptr_range().end as u64;
        // As after a call
        put(&raw const core_stack, stack - 8);
        let is_there = || CORES.count() > i;
        send(id, INIT);
        wait(10_000, &|| false);
        send(id, START | (page / PAGE) as u32);
        if !wait(1000, &is_there) {
            send(id, START | (page / PAGE) as u32);
            // The next one would use the same page, so this one has to be done with it.
            if !wait(200_000, &is_there) {
                return;
            }
        }
    }
}

/// The settings of the first core: CR0, CR4 and EFER
static SETTINGS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

extern "sysv64" fn core_main(tables: u64) -> ! {
    let [cr0, cr4, efer] = [0, 1, 2].map(|i| SETTINGS[i].load(Ordering::Relaxed));
    unsafe {
        Cr0::write_raw(cr0);
        Cr4::write_raw(cr4);
        // Whether it is in 64 bits can't be changed here.
        Efer::write_raw(efer);
        core::arch::asm!("mov cr3, {}", in(reg) tables);
    }
    cpu::init_other();
    if APIC.load(Ordering::Relaxed) == 0 {
        // The first core uses the registers of the processor, so this one has to as well.
        let mut mode = unsafe { Msr::new(MODE) };
        unsafe { mode.write(mode.read() | 1 << 10) };
    }
    use_apic();
    // Interrupts are only on while it is halted. One that comes before that wakes it at once.
    CORES.serve(|| {
        interrupts::enable_and_hlt();
        interrupts::disable();
    });
    loop {
        x86_64::instructions::hlt();
    }
}
