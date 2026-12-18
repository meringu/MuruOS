# MuruOS

A small operating system whose programs are WebAssembly. The kernel (Rust, `no_std`) embeds the
[wasmi](https://github.com/wasmi-labs/wasmi) interpreter and implements WASI preview 1, so any
`wasm32-wasip1` command runs unmodified. It boots on x86_64 (BIOS and UEFI), 32-bit x86 (Multiboot) and aarch64 (QEMU, Raspberry Pi 3/4).

```
 __  __                   ___  ____
|  \/  |_   _ _ __ _   _ / _ \/ ___|
| |\/| | | | | '__| | | | | | \___ \
| |  | | |_| | |  | |_| | |_| |___) |
|_|  |_|\__,_|_|   \__,_|\___/|____/
muru:~$ echo one two three | tr ' ' '\n' | wc -l
      3
```

**Try it in your browser: https://muruos.henare.dev** (the 32-bit x86 kernel running in the v86 PC emulator).

What works: framebuffer and serial console, a shell (mush) with pipes, redirects, globs and variables, an in-memory
filesystem loaded from an initramfs, ~40 coreutils (`ls cat cp mv rm mkdir grep sort uniq head tail wc tr cut find
du xxd date ...`), WASI clocks, random and files.

What does not: persistent storage, networking, USB keyboards, concurrency. See `docs/design.md`.

## Use

Install the nightly toolchain pinned in `rust-toolchain.toml` (`rustup` reads it) and the targets:

```sh
rustup target add wasm32-wasip1 x86_64-unknown-none aarch64-unknown-none-softfloat
```

```sh
cargo test -p muru-core                  # shell + WASI + coreutils on the host
cargo xtask test-boot                    # boot x86_64 UEFI in QEMU, type commands on the serial port
cargo xtask test-boot --bios             # same, BIOS
cargo xtask test-boot-i686               # the 32-bit kernel the website runs
cargo xtask web                          # build the website into target/web
cargo xtask test-boot-aarch64            # QEMU virt; add --platform rpi3 for raspi3b
cargo xtask run                          # interactive QEMU window (x86_64)
cargo xtask image                        # disk images for a USB stick
cargo xtask pi-image --platform rpi3     # SD card files for a Raspberry Pi
```

QEMU is taken from the host if installed, otherwise from a Debian container. Real hardware: `docs/hardware.md`.

## Layout and design

`docs/design.md`. What MuruOS needs from the murulang compiler: `docs/murulang-requirements.md`.

Based on Philipp Oppermann's [Writing an OS in Rust](https://os.phil-opp.com/) for the first iteration (2021).
