# Starting MuruOS on hardware

**It hasn't been tried on real hardware yet.** GitHub Actions starts it in QEMU as a BIOS PC, a UEFI PC, a 32-bit PC, an ARM
`virt` machine and a Raspberry Pi 3. Have a serial cable ready for the first try.

## x86_64 PC

```sh
cargo xtask image          # target/images/muruos-x86_64-{uefi,bios}.img
sudo dd if=target/images/muruos-x86_64-uefi.img of=/dev/sdX bs=4M conv=fsync   # check /dev/sdX twice
```

- UEFI machine: use the `uefi` image (Secure Boot must be off; the image is not signed).
- Legacy/CSM machine: use the `bios` image.
- Output: the firmware framebuffer, mirrored to COM1 (115200 8N1) if the machine has one.
- Input: PS/2 keyboard, or the serial port. A USB keyboard works only where the firmware emulates PS/2 after boot.
- Files in `/home` are kept only on a disk at the old IDE ports, which has to be made for MuruOS: `cargo xtask disk
  home.img`, then `dd` as above. This erases that disk. SATA, NVMe and USB disks have no driver yet.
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
- Pi 4 builds but QEMU 7.2 has no `raspi4b`; it needs QEMU 9+, so it is untested even in emulation.
- Pi 5 is not supported (different UART, RP1 chip).

## QEMU aarch64

`cargo xtask run-aarch64` (QEMU virt) or `--platform rpi3`.

## Tooling

`cargo xtask` uses a local `qemu-system-*` if there is one, otherwise a Debian container (`muruos-qemu:1`) built
on first use. Images are copied into the container with `docker cp`, so it also works with a remote Docker daemon.
