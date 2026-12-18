# MuruOS design

MuruOS is a small operating system whose user space is WebAssembly. A program is a WASI (preview 1)
command module; the kernel embeds an interpreter ([wasmi](https://github.com/wasmi-labs/wasmi)) and
implements the WASI system interface directly. There is no ring 3, no per-process page table and no
ELF loader: the sandbox is the WebAssembly VM, and a WASI import is the system call.

## Layout

```
crates/core/            muru-core (no_std + alloc): VFS, WASI host, shell, tty line discipline,
                        framebuffer text console. Tested on the host with `cargo test`.
crates/kernel-x86_64/   x86_64 kernel. bootloader 0.11 boots it from BIOS or UEFI.
crates/kernel-i686/     32-bit x86 Multiboot kernel (VGA text). Exists so the browser demo can run it: v86 emulates
                        32-bit x86 only, so it cannot run the x86_64 kernel. Also boots old PCs.
web/                    the website (muruos.henare.dev, GitHub Pages): page + `cargo xtask web` assembles it.
crates/kernel-aarch64/  aarch64 kernel: QEMU virt, Raspberry Pi 3, Raspberry Pi 4.
userland/box/           WASI multicall binary with the coreutils (a stopgap until murulang can do it).
rootfs/                 files that go into the initramfs (/etc/motd, /home, ...).
xtask/                  build, image, run and boot-test tooling (`cargo xtask ...`).
```

A kernel crate only supplies the `Host` trait (console in/out, clock, random, shutdown) and boots
`muru_core::shell::Shell`. Everything else is shared, so a new board is one new kernel crate.

## What runs where

- **Kernel** (Rust): hardware, heap, the `Host` implementation, and the interpreter that runs inside it.
- **WASI host** (`crates/core/src/wasi.rs`): preview 1 over an in-memory filesystem: `args_*`, `environ_*`,
  `clock_*`, `random_get`, `fd_*`, `path_*`, `poll_oneoff` (sleep only), `proc_exit`. Imports the host does not
  implement are stubbed to return `ENOSYS` so programs that merely mention sockets still load.
- **mush** (`crates/core/src/shell.rs`): quotes, `$VAR`, `*` and `?` globs, `|`, `<`, `>`, `>>`, `;`, `&&`, `||`,
  builtins (`cd`, `pwd`, `export`, `set`, `unset`, `source`, `clear`, `poweroff`, `help`, `true`, `false`).
  It is native Rust in the kernel for now; see "Open design questions".
- **Programs**: `/bin/<name>` is a file starting with `#!/bin/box`, which runs the multicall module with
  `argv[0]` set to the name. A real `.wasm` file in `/bin` runs directly.

## Decisions and their reasons

- **Interpreter, not a JIT.** wasmi is `no_std` and small. Wasmtime/Cranelift need `std` and an OS underneath.
  The cost is speed; revisit when something is actually too slow.
- **Soft float.** Both kernels build without SSE/NEON state handling. WebAssembly float ops run in software.
- **One address space, one task.** A program runs to completion while the shell waits. Pipelines run stage by
  stage with buffered output, so `yes | head` does not stream. Real concurrency needs wasmi's resumable calls
  (or one interpreter per task) plus a scheduler; that is the main thing missing for a "real" OS.
- **No working directory in WASI.** The shell sets `$PWD`; programs resolve relative paths against it and
  pass absolute paths. Only `/` is preopened. (wasi-libc resolves `"."` against a preopen literally, which was
  wrong for a `cd`-able shell.)
- **Terminals.** The line discipline (echo, backspace, history, Ctrl-C/D) lives in `tty.rs`, so it is the same on
  every console. `fd_fdstat_get` reports a character device for the console and a regular file for pipes and
  redirects, so `isatty()` works.
- **Memory.** x86_64 uses the largest usable region from the bootloader memory map. aarch64 uses a fixed 256 MiB
  after the kernel image; it does not read the device tree yet.

## Not done yet

1. **Persistent storage.** Everything is in RAM. Next: virtio-blk (QEMU) plus a simple on-disk filesystem
   (FAT32 first, because every machine can read it), then the SD card on a Pi (SDHCI/EMMC2) and NVMe/AHCI on PCs.
2. **Networking.** virtio-net with smoltcp for QEMU; the Pi 3 needs the LAN9514 behind USB, the Pi 4 a Genet
   driver. Expose it as WASI sockets (preview 1 only has `sock_accept`, `sock_recv`, `sock_send`, `sock_shutdown`
   on pre-opened sockets) or a custom import module.
3. **Keyboard on real hardware.** x86_64 reads PS/2 (also works through USB "legacy emulation" on many BIOS
   boots, not on most UEFI ones). USB HID (xHCI on PCs, DWC2/xHCI on a Pi) is not written. Serial works everywhere.
   Pi: serial and HDMI output only.
4. **Real power off on PCs** needs ACPI (FADT PM1a control block). Today: QEMU/Cloud Hypervisor ports, otherwise
   "safe to turn off". Pi: watchdog reset into the halt partition.
5. **Raspberry Pi 5** (RP1 southbridge: different UART/GPIO), and reading the device tree for RAM size.
6. **Processes**: concurrency, `spawn` for a shell written in WASM, signals/Ctrl-C into a running program.
7. **Self-hosting the toolchain.** See `murulang-requirements.md`.

## Open design questions (decide with the murulang work)

- Does mush stay in the kernel image, or become a WASM program? A WASM shell needs a spawn primitive.
  WASI preview 1 has none; the options are a custom import module (`muru:proc`) or the component model's
  `wasi:cli` plus a custom `spawn` interface.
- Preview 1 or preview 2/component model for the system interface? Preview 1 is what murulang emits today and
  what every toolchain supports; the component model is the better long-term story (typed interfaces, sockets,
  streams) but wasmi's component support is not there yet.
