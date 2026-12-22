# MuruOS design

The user space of MuruOS is WebAssembly. A program is a WASI preview 1 command. The kernel contains an interpreter,
[wasmi](https://github.com/wasmi-labs/wasmi), and a WASI import is the system call. There is no ring 3, no page table per
program and no ELF loader. The interpreter checks every memory access, so a program can't read or change the memory of
another one or of the kernel.

## Layout

| Folder | |
|---|---|
| `crates/core` | `muru-core`, everything that is the same on every board, `no_std`: files (`vfs`), `/home` on a disk (`disk`), IDE disks (`ata`), the network (`net`) and a card for it (`ne2k`), programs and turns (`process`), pipes (`pipe`), system calls (`wasi`), the terminal (`tty`), the keyboard of a PC (`keys`), the screen and its escape sequences (`console`), letters on a framebuffer (`fbcon`). `cargo test` runs it on the host |
| `crates/kernel-x86_64` | PCs, started by BIOS or UEFI through the `bootloader` crate |
| `crates/kernel-i686` | 32-bit PCs with VGA text, started by Multiboot. The website runs it, because v86 emulates only 32-bit PCs |
| `crates/kernel-aarch64` | QEMU `virt`, Raspberry Pi 3 and 4 |
| `userland` | the programs and the shell, in Murulang; `docs/programs.md` |
| `crates/muru` | `/bin/muru`, the Murulang compiler: the one program in Rust |
| `crates/userland` | builds both |
| `rootfs` | the other files that are there after starting |
| `web` | the page of muruos.henare.dev |
| `xtask` | `cargo xtask ...`: builds, images, QEMU, boot tests, the website |

A kernel crate implements the trait `Host` (console, clock, random numbers, a disk, a network card, idling, power off), unpacks the files and calls
`Kernel::run_shell`. A new board is one more such crate.

## How programs run

- The kernel starts `/bin/mush -l`, and starts it again if it ends. Every other program is started by the shell.
- Every program has its own interpreter and memory. It runs until it has to wait (for a key, a pipe, the time or another
  program) or until its share of about two million instructions is used up. Then the next one runs. When all of them wait,
  the processor sleeps until an interrupt.
- The programs of a pipeline run at the same time.
- Ctrl-C ends the programs that the shell waits for, but not the shell.
- A removed file stays readable for the programs that have it open.

## Decisions

- **An interpreter.** wasmi is small and needs no operating system below it; Wasmtime does. Programs are slower for it.
- **Software floating point** in the 64-bit kernels, so that the kernel never has to save those registers.
- **One file per program.** Those in Murulang take 450 KB together at most, which a test checks, so they don't need to
  share one binary.
- **The compiler is the one in Rust.** It is the same library that murulang.henare.dev uses, built for `wasm32-wasip1`,
  and has 820 KB. On the 32-bit kernel in v86, `muru run hello.muru` takes 2 to 4 seconds, and compiling the editor about 15.
- **The shell is an ordinary program.** It needs `spawn`, `wait` and `pipe`, which WASI lacks, so those are in a module of
  our own, `muruos`.
- **The terminal belongs to the kernel** (showing keys, backspace, ctrl-C and ctrl-D), so that it is the same for every
  program and on every console. The shell asks for single keys and edits its line itself.
- **Memory.** On x86 the kernel uses the largest free region that the boot loader reports. On aarch64 it is always the
  256 MB after the kernel.

## The disk

All files are in memory. If there is a disk for MuruOS, the kernel fills `/home` from it when it starts. After a change in
`/home`, it writes what changed as soon as all programs wait, every two seconds while one runs without a pause, and before it
powers off. Everything outside `/home` is as in the image again after a restart.

- **Which disk.** The first sector has to start with `MURUOS DISK` and a byte 2; `cargo xtask disk FILE` makes such an
  image. The kernel doesn't write to any other disk.
- **Format.** A tree of blocks of 1 KB. A folder lists its files with their first blocks, and whatever points to a block has
  its checksum. Blocks in use aren't overwritten: a change of one byte in a small file writes a new block for the file, new
  lists for the folders above it, and then one sector that says where `/home` is now. There are two of those sectors,
  written in turns. If the power fails during a write, the state before it is still complete.
- **At the start**, all files are read into memory and compared with their checksums. If a block is wrong, the state
  before the last write is used if it is complete. Otherwise the kernel says that it can't read the disk, and doesn't write to it.
- **Drivers.** `ata` in `crates/core` for the IDE ports of PCs, which QEMU and v86 have, and `virtio` in the aarch64 kernel
  for QEMU `virt`.
- **The website** gives v86 a disk of 8 MB and stores it in the browser's IndexedDB after each write. A second tab gets an
  empty disk that isn't stored.

## The network

`net` uses [smoltcp](https://github.com/smoltcp-rs/smoltcp) for IPv4, TCP, DHCP and DNS. After the start it asks for an
address with DHCP, and again until it gets one. A program calls `dial` in the module `muruos` with a name and a port, and
gets a descriptor to read from and write to like a pipe. If the other computer can't be found or reached within 15 seconds,
that is an error. `lib/system.muru` has this as `connect!`, and `/bin/fetch` speaks HTTP over it.

- **Cards.** `ne2k` for NE2000 on PCI, which QEMU and v86 have. On QEMU `virt`, virtio. The kernel looks for frames
  whenever it has been through all programs, so there are no interrupts.
- **The website.** A page can't open TCP connections. v86 answers on port 80 itself, and turns each HTTP request into a
  `fetch` of the browser, which works for servers that send `Access-Control-Allow-Origin`.
- **Not there yet:** TLS, waiting for connections from others, IPv6.

## Missing

1. **More disks.** SD cards on the Pi, NVMe and AHCI on PCs. FAT32, to exchange files with other systems.
2. **More of the network.** TLS for `https://`, and drivers for the cards of real computers. The Pi 3 needs USB for it, the
   Pi 4 a driver of its own.
3. **USB keyboards.** PCs read PS/2, which many BIOS machines also imitate for USB. A Pi has only the serial port.
4. **Power off on real PCs** needs ACPI. Outside QEMU the screen says that it is safe to turn off.
5. **Raspberry Pi 5**, and asking a Pi how much memory it has.
6. **Jobs in the background** (`&`) in the shell.
7. **A Murulang compiler in Murulang.**
