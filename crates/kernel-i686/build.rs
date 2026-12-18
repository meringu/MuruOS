fn main() {
    let ld = r#"ENTRY(_start)
SECTIONS {
    . = 1M;
    .multiboot : { KEEP(*(.multiboot)) }
    .text : { *(.text .text.*) }
    .rodata : ALIGN(4096) { *(.rodata .rodata.*) }
    .data : ALIGN(4096) { *(.data .data.*) }
    .bss : ALIGN(4096) {
        *(.bss .bss.*) *(COMMON)
        . = ALIGN(4096);
        __stack_bottom = .;
        . += 8M;
        __stack_top = .;
    }
    . = ALIGN(4096);
    __kernel_end = .;
    /DISCARD/ : { *(.comment) *(.eh_frame*) }
}
"#;
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("link.ld");
    std::fs::write(&out, ld).unwrap();
    println!("cargo:rustc-link-arg=-T{}", out.display());
    println!("cargo:rerun-if-changed=build.rs");
}
