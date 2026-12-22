//! Entry point, exception vectors.

use core::arch::global_asm;

global_asm!(
    r#"
.section .text.boot
.global _start
_start:
    // x0 holds the device tree pointer; keep it.
    mrs   x1, mpidr_el1
    and   x1, x1, #0xFF
    cbnz  x1, 9f
    mrs   x2, CurrentEL
    lsr   x2, x2, #2
    cmp   x2, #3
    b.ne  4f
    // EL3 -> EL2, as the firmware of a Raspberry Pi does. QEMU's starts here.
    // Not secure, aarch64 below, HVC allowed
    mov   x3, #0x531
    msr   scr_el3, x3
    msr   cptr_el3, xzr
    mov   x3, #0x3c9
    msr   spsr_el3, x3
    adr   x3, 5f
    msr   elr_el3, x3
    eret
4:  cmp   x2, #2
    b.ne  1f
    // EL2 -> EL1 (aarch64), interrupts masked.
5:
    mov   x3, #(1 << 31)
    msr   hcr_el2, x3
    mov   x3, #0x3c5
    msr   spsr_el2, x3
    adr   x3, 1f
    msr   elr_el2, x3
    mov   x3, #3
    msr   cnthctl_el2, x3
    msr   cntvoff_el2, xzr
    // Instructions for floats don't lead to EL2.
    mov   x3, #0x33ff
    msr   cptr_el2, x3
    eret
1:
    mov   x3, #(3 << 20)
    msr   cpacr_el1, x3
    isb
    ldr   x3, =__stack_top
    mov   sp, x3
    ldr   x3, =__bss_start
    ldr   x4, =__bss_end
2:  cmp   x3, x4
    b.hs  3f
    str   xzr, [x3], #8
    b     2b
3:  ldr   x3, =vectors
    msr   vbar_el1, x3
    isb
    bl    kmain
9:  wfe
    b     9b

.balign 2048
.global vectors
vectors:
.macro entry n
    .balign 128
    mov   x0, #\n
    b     exc_common
.endm
    entry 0
    entry 1
    entry 2
    entry 3
    entry 4
    entry 5
    entry 6
    entry 7
    entry 8
    entry 9
    entry 10
    entry 11
    entry 12
    entry 13
    entry 14
    entry 15
exc_common:
    mrs   x1, esr_el1
    mrs   x2, elr_el1
    mrs   x3, far_el1
    bl    exception
10: wfe
    b     10b
"#
);
