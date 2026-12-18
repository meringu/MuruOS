fn main() {
    let base = if std::env::var("CARGO_FEATURE_VIRT").is_ok() { "0x40080000" } else { "0x80000" };
    let ld = format!(
        r#"ENTRY(_start)
SECTIONS {{
    . = {base};
    __kernel_start = .;
    .text : {{ KEEP(*(.text.boot)) *(.text .text.*) }}
    .rodata : ALIGN(4096) {{ *(.rodata .rodata.*) }}
    .data : ALIGN(4096) {{ *(.data .data.*) }}
    .bss (NOLOAD) : ALIGN(4096) {{
        __bss_start = .;
        *(.bss .bss.*) *(COMMON)
        . = ALIGN(16);
        __bss_end = .;
    }}
    .stack (NOLOAD) : ALIGN(4096) {{
        __stack_bottom = .;
        . += 8M;
        __stack_top = .;
    }}
    . = ALIGN(2M);
    __kernel_end = .;
    /DISCARD/ : {{ *(.comment) *(.eh_frame*) }}
}}
"#
    );
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("link.ld");
    std::fs::write(&out, ld).unwrap();
    println!("cargo:rustc-link-arg=-T{}", out.display());
    println!("cargo:rerun-if-changed=build.rs");
}
