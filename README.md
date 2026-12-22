# MuruOS

A small operating system whose programs are WebAssembly. The kernel is Rust, and the shell and the programs are written in
[Murulang](https://murulang.henare.dev). It has the shell and small tools, and `pkg` installs more, such as a compiler, an
editor and a web server. It starts on 64-bit PCs (BIOS and UEFI), 32-bit PCs, 64-bit ARM (QEMU, and Raspberry Pi 3 and 4)
and 64-bit RISC-V (QEMU).

**Try it in your browser: https://muruos.henare.dev**

```
muru:~$ seq 1 1000000 | grep 77 | head -n 3
77
177
277
muru:~$ echo one two three | tr ' ' '\n' | sort
one
three
two
```

- **Shell:** `mush` has pipes, redirects, variables, `$(...)`, `*` and `?`, `;`, `&&` and `||`, `if`, `case`,
  `for` and `while`, functions, arithmetic, jobs in the background, scripts, history, and completion with tab.
- **Programs:** `cat cp cut date diff du find grep head less ls mkdir mv printf ps rm sed sort split tail tee test timeout
  tr uniq wc xargs xxd` and more, one small `.wasm` file each.
- **Network:** IPv4 and IPv6, TCP and UDP. `fetch` gets files from web servers, encrypted with TLS 1.3 for `https://`.
  Programs can also wait for connections, in Murulang or in Rust.
- **Packages:** `pkg install` gets programs from a web server that has them as files. It checks the signature of the
  list and the checksum of each package. [What there is, and how to offer some](docs/packages.md)
- **Users:** files have owners and modes that the kernel checks, passwords are kept as Argon2id hashes, and each user that
  `user add` makes has a file system of their own.
- **Kernel:** runs several programs at the same time, with pipes between them, and offers WASI preview 1, so commands
  compiled from other languages for `wasm32-wasip1` run too, such as `rg` (ripgrep) and `jaq` without a change to their
  source. On 64-bit PCs and ARM they use up to 17 cores.
- **Files:** the file system keeps snapshots, checks each block against a checksum, repairs it from a second disk,
  encrypts what you choose with a passphrase, and sends what changed to another computer. If the power fails, files are
  as they were at the last `sync`, which happens whenever all programs wait. [How it works](docs/files.md)

These are packages:

- **Writing programs:** `edit` is a text editor, and `muru` the Murulang compiler, the one program in Rust. It comes with the
  sources of the others.
- **Web server:** `web` gives out files, passes requests on to several other servers and checks which of them are up,
  keeps answers, and reads new settings without ending a connection. [Its settings](docs/web.md)
- **Logging in from other computers:** `sshd` lets users in with a password or a key, and `scp` copies files.

Disks and network cards can be virtio, which virtual machines have, and on PCs also NVMe, SATA and IDE disks and an
NE2000 card. There is no driver yet for USB or SD cards, USB keyboards or other network cards. It hasn't been tried on
real hardware yet, only in emulators.

## Build and run

`rustup` installs the toolchain in `rust-toolchain.toml`. The kernels need three more targets:

```sh
rustup target add x86_64-unknown-none aarch64-unknown-none-softfloat riscv64imac-unknown-none-elf
```

```sh
cargo test                               # the file system, encryption, the kernel's core and the programs, on this computer
cargo xtask run                          # a PC in a QEMU window
cargo xtask test-boot                    # start a UEFI PC in QEMU and type commands; --bios for BIOS
cargo xtask test-boot-i686               # the same for the 32-bit kernel
cargo xtask test-boot-aarch64            # the same for ARM; --platform rpi3 for a Raspberry Pi 3
cargo xtask test-boot-riscv64            # the same for RISC-V
cargo xtask image                        # disk images for a USB stick
cargo xtask pi-image --platform rpi3     # files for the SD card of a Raspberry Pi
cargo xtask disk home.img                # an empty disk for MuruOS
cargo xtask web                          # the website, in target/web
```

Without QEMU on this computer, it runs in a container.

## More

- [Writing a program](docs/programs.md)
- [Packages](docs/packages.md)
- [The file system](docs/files.md)
- [Design, and what is missing](docs/design.md)
- [Starting it on real hardware](docs/hardware.md)

It began in 2021 with Philipp Oppermann's [Writing an OS in Rust](https://os.phil-opp.com/).
