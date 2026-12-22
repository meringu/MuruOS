# Starting MuruOS on hardware

**It hasn't been tried on real hardware yet.** GitHub Actions starts it in QEMU as a BIOS PC, a UEFI PC, a 32-bit PC, ARM
and RISC-V `virt` machines and a Raspberry Pi 3 and 4. Have a serial cable ready for the first try.

## x86_64 PC

```sh
cargo xtask image          # target/images/muruos-x86_64-{uefi,bios}.img
sudo dd if=target/images/muruos-x86_64-uefi.img of=/dev/sdX bs=4M conv=fsync   # check /dev/sdX twice
```

- UEFI machine: use the `uefi` image (Secure Boot must be off; the image is not signed).
- Legacy/CSM machine: use the `bios` image.
- Output: the firmware framebuffer, mirrored to COM1 (115200 8N1) if the machine has one.
- Input: PS/2 keyboard, or the serial port. A USB keyboard works only where the firmware emulates PS/2 after boot.
- Cores: up to 17, as the ACPI tables list them. The first line on the screen has their number.
- Files are kept on an NVMe, SATA (AHCI), virtio or IDE disk, which has to be made for MuruOS: `cargo xtask disk home.img`,
  then `dd` as above. This erases that disk. USB disks have no driver yet. MuruOS writes only to disks that were made like
  this.
- Try it first in QEMU: `cargo xtask run` (or `--bios`); `cargo xtask test-boot` is the scripted check.

## Raspberry Pi 3 / Zero 2 W / 4 / 400 / CM4

```sh
cargo xtask pi-image --platform rpi3     # or rpi4
# target/images/rpi3-sdcard/{kernel8.img,config.txt}
```

Take a stock Raspberry Pi OS boot partition (it holds the GPU firmware: `start*.elf`, `fixup*.dat`, the
`.dtb` files), delete `kernel*.img`, and copy `kernel8.img` and `config.txt` over. Console: 3.3 V USB-serial on
GPIO 14 (TXD, pin 8) / 15 (RXD, pin 10) / GND, 115200 8N1. HDMI shows output too, but there is no USB keyboard
yet, so type on the serial console.

- Pi 3 is also emulated: `cargo xtask test-boot-aarch64 --platform rpi3` (QEMU `raspi3b`).
- Pi 4 as well, with `--platform rpi4` (QEMU `raspi4b`, from version 9 on).
- Pi 5 is not supported (different UART, RP1 chip).

## QEMU aarch64

`cargo xtask run-aarch64` (QEMU virt) or `--platform rpi3`.

## RISC-V

`cargo xtask kernel-riscv64` writes `target/images/muruos-riscv64.elf`, for QEMU's `virt` machine and others with the same
devices at the same addresses. `cargo xtask run-riscv64` starts it.

- The kernel is loaded at 0x80000000 and starts there in machine mode, without firmware. It uses the memory up to 0x90000000.
- It needs the instructions of RV64IMAC, and the control registers `mhartid`, `mtvec` and `mie`, and `mcause`, `mepc` and
  `mtval` after an error. It uses one processor, and turns interrupts off. The timer (CLINT) wakes it from `wfi`.
- Serial port: a 16550 at 0x10000000. Clock: goldfish RTC at 0x101000. Virtio 1.0 devices: 0x10001000 to 0x10008000.
  Writing 0x5555 to 0x100000 turns the machine off.
- If bit 23 of `misa` is set, the processor has the WebAssembly mode of [Circuits](https://github.com/meringu/circuits),
  and programs run in it. Otherwise wasmi runs them, as in QEMU.
- With that mode, the kernel also reads the size of the screen at 0x11000000. If it isn't 0, the console is shown there as well as
  on the serial port. The kernel writes the address of the picture to 0x11000008, 4 bytes for each pixel with blue first. To
  scroll, it writes the address of a row further down, in a buffer of four pictures.

## Tooling

`cargo xtask` uses a local `qemu-system-*` if there is one, otherwise an Ubuntu container (`muruos-qemu:4`) built
on first use. Images are copied into the container with `docker cp`, so it also works with a remote Docker daemon.
