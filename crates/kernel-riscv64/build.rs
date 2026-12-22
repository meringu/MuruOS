fn main() {
    let ld = r#"ENTRY(_start)
SECTIONS {
    . = 0x80000000;
    .text : { KEEP(*(.text.start)) *(.text .text.*) }
    .rodata : ALIGN(4096) { *(.srodata .srodata.*) *(.rodata .rodata.*) }
    .data : ALIGN(4096) { *(.sdata .sdata.*) *(.data .data.*) }
    .bss (NOLOAD) : ALIGN(4096) {
        __bss_start = .;
        *(.sbss .sbss.*) *(.bss .bss.*) *(COMMON)
        . = ALIGN(16);
        __bss_end = .;
    }
    .stack (NOLOAD) : ALIGN(4096) {
        . += 8M;
        __stack_top = .;
    }
    __kernel_end = .;
    /DISCARD/ : { *(.comment) *(.eh_frame*) }
}
"#;
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("link.ld");
    std::fs::write(&out, ld).unwrap();
    println!("cargo:rustc-link-arg=-T{}", out.display());
    println!("cargo:rerun-if-changed=build.rs");
}
