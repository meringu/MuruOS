# MuruOS design

The user space of MuruOS is WebAssembly. A program is a WASI preview 1 command, and a WASI import is the system call.
There is no ring 3, no page table per program and no ELF loader. Every memory access is checked, so a program can't read
or change the memory of another one or of the kernel. On PCs and on ARM the kernel compiles programs to machine code,
with these checks in it. The kernel for RISC-V contains an interpreter, [wasmi](https://github.com/wasmi-labs/wasmi). On the processor of [Circuits](https://github.com/meringu/circuits)
neither is needed: it runs WebAssembly itself, and makes the same checks.

## Layout

| Folder | |
|---|---|
| `crates/core` | `muru-core`, everything that is the same on every board, `no_std`: files (`files`), who may use them (`users`), the network (`net`), disks (`ata`, `ahci`, `nvme`), a network card (`ne2k`), virtio devices (`virtio`), what is on PCI (`pci`), programs and turns (`process`), pipes (`pipe`), system calls (`wasi`), the terminal (`tty`), the keyboard of a PC (`keys`), the screen and its escape sequences (`console`), letters on a framebuffer (`fbcon`). `cargo test` runs it on the host |
| `crates/fs` | `muru-fs`, the file system; [files.md](files.md) |
| `crates/crypto` | `muru-crypto`, random numbers and TLS |
| `crates/native` | `muru-native`, which compiles WebAssembly to machine code |
| `crates/kernel-x86_64` | PCs, started by BIOS or UEFI through the `bootloader` crate |
| `crates/kernel-i686` | 32-bit PCs with VGA text, started by Multiboot. The website runs it, because v86 emulates only 32-bit PCs |
| `crates/kernel-aarch64` | QEMU `virt`, Raspberry Pi 3 and 4 |
| `crates/kernel-riscv64` | QEMU `virt`; [hardware.md](hardware.md) lists what it needs |
| `userland` | the programs and the shell, in Murulang; `docs/programs.md` |
| `packages` | licences of programs from elsewhere; [packages.md](packages.md) |
| `crates/muru` | `muru`, the Murulang compiler: the one program in Rust |
| `crates/userland` | builds both, and says which programs are packages |
| `rootfs` | the other files that are there after starting |
| `web` | the page of muruos.henare.dev |
| `xtask` | `cargo xtask ...`: builds, images, QEMU, boot tests, the website |

A kernel crate implements the trait `Host` (console, clock, random numbers, disks, a network card, idling, power off),
and calls `Kernel::run_shell`. A new board is one more such crate.

## How programs run

- The kernel starts `/bin/mush -l`, and starts it again if it ends. Every other program is started by the shell.
- Every program has its own memory. It runs until it has to wait (for a key, a pipe, the time or another
  program) or until its share of about two million instructions is used up. Then the next one runs. When all of them wait,
  the processor sleeps until an interrupt.
- The programs of a pipeline run at the same time.
- Ctrl-C ends the programs that the shell waits for, but not the shell. Ctrl-Z stops them: they get no turns until `fg` or
  `bg`. Programs in the background don't get keys.
- A signal ends a program, unless it has asked for signals: then it reads them like a file, a byte for each. There are no
  handlers that interrupt what it does.
- A removed file stays readable for the programs that have it open.

## Users

`/etc/users` has a line `NAME:NUMBER:FOLDER` for each user. At the start there are `root`, who may do everything, and
`muru`, who has `/home`. `user add NAME` makes another one with a file system of its own at `/NAME`, so each can have
snapshots, a limit and a passphrase.

- **At the start** the kernel runs the commands in `/etc/start` as root, if there is such a file.
- **Logging in.** The kernel starts `mush -l` as root. It asks for a name if there are several users, and for the
  password if that user has one, and goes on as that user. `exit` leads back there.
- **Changing the user.** There are no programs that run as root for others. `su` calls `become` with a password, the
  kernel compares it with the hash in `/etc/passwords`, and from then on that program and those it starts are of the
  other user.
- **Without a password** nobody is asked for one, and that is how root and `muru` start. So everybody at the keyboard can
  become root until `su root passwd` gives root a password.
- **Files** have an owner and a mode, as on Unix. The kernel checks them for each folder of a path, and when a file is
  opened. Every user is a group of their own. In `/tmp` only the owner of a file can remove it.
- **To run a program** it is enough to be able to read it. WASI has no way to mark a file as a program, so a compiler
  couldn't.
- **Snapshots and encryption** of a file system are for whoever owns the folder at its top. Other commands of `fs` that
  change something are for root.
- **Signals** reach only programs of the same user, unless root sends them.

## Decisions

- **A compiler of our own.** `crates/native` translates each function in one pass, at about 30 MB/s, so `cat` starts after
  0.3 ms and the Murulang compiler after 25 ms. The kernel keeps up to 16 MB of what it compiled, and starts the same
  program again without compiling it. Calculating is about ten times as fast as with wasmi:
  `cargo run --release -p muru-core --example speed` compares them. The tests of WebAssembly itself check it. What it
  doesn't know, such as several memories, wasmi runs.
- **Software floating point** in the 64-bit kernels, so that the kernel never has to save those registers. Only compiled
  programs use them.
- **One file per program.** Those of the system take 750 KB together at most, which a test checks, so they don't need to
  share one binary.
- **A small system.** `/bin` has the shell, tools such as `cat`, `grep` and `sed`, and programs for files, users and the
  network. The compiler, the editor, the SSH server and the web server are [packages](packages.md).
- **The compiler is the one in Rust.** It is the same library that murulang.henare.dev uses, built for `wasm32-wasip1`,
  and has 820 KB. On the website, `muru run hello.muru` takes 2 seconds the first time, when the compiler itself is
  turned into machine code, and then less than 1. Compiling the editor takes 2 to 4 seconds.
- **Machine code** is made in one pass when a program is started, and kept for the next start. On 32-bit PCs, numbers of
  64 bits stay in memory, because the processor has only eight registers. Without SSE2, programs are interpreted there.
- **Several cores** run programs, up to 17 on a 64-bit PC and on ARM. The kernel stays on the first core with all its data,
  so only the memory allocator needs a lock. A program that has calculated for 50,000 instructions without a system call
  goes to a core that is free (`cores` in `crates/core`), and comes back when it makes a system call, or after 50 million
  instructions. In QEMU on four cores, three programs that only calculate take as long as one. Programs that mostly
  read and write take turns on the first core, as do all programs on 32-bit PCs, RISC-V and the website.
- **What runs the instructions** is behind the traits in `engine` of `crates/core`. `interpreter` has wasmi, which works
  on every processor. A kernel can bring another one with `Host::engine`, and leave wasmi out with `default-features =
  false`. The riscv64 kernel has both, and chooses when it starts. Its `programs` prepares each function for the
  processor of Circuits when it is first called, and keeps up to 4 MB of prepared programs for the next time they run.
- **The shell is an ordinary program.** It needs `spawn`, `wait`, `signal` and `pipe`, which WASI lacks, so those are in
  a module of our own, `muruos`.
- **The terminal belongs to the kernel** (showing keys, backspace, ctrl-C, ctrl-Z and ctrl-D), so that it is the same
  for every program and on every console. The shell asks for single keys and edits its line itself.
- **Memory.** On x86 the kernel uses the largest free region that the boot loader reports. On aarch64 it is always the
  256 MB after the kernel, and on riscv64 the first 256 MB of the machine.

## The disk

[The file system](files.md) has checksums, snapshots, mirrors and copies to other computers. All files are in it, and
`/bin` too. The image that the kernel starts with is unpacked onto the disk once for each version of MuruOS.

- **Devices.** `/dev` has `null`, `zero`, `random`, `urandom` and `tty`.
- **Memory.** A cache of 1/16 of the memory, at most 64 MB, has the blocks that were used last.
- **Drivers.** `ata` for the IDE ports of PCs, which QEMU and v86 have, `virtio` for virtual machines, `nvme`, and
  `ahci` for SATA. Each waits until the disk has done one request before it sends the next.
- **The website** gives v86 a disk of 1 GB and stores the parts of it that were written in the browser's IndexedDB. A
  second tab gets an empty disk that isn't stored.

## The network

`net` uses [smoltcp](https://github.com/smoltcp-rs/smoltcp) for IPv4, IPv6, TCP, UDP, DHCP and DNS. After the start it
asks for an address with DHCP, and again until it gets one, and IPv6 routers for theirs and for DNS servers. With
`address 10.0.0.2/24` in `/etc/network` it uses that instead, and lines with `router` and `names` have the addresses of
the router and of DNS servers. `/etc/hosts` has names for addresses, as on Unix. `localhost` is this computer, also
without a card. A program calls `dial` in the module `muruos` with a name and a port, and gets a descriptor to read from
and write to like a pipe. If the other computer can't be found or reached within 15 seconds, that is an error.
`lib/system.muru` has this as `connect!`, and `/bin/fetch` speaks HTTP over it.

- **Cards.** `ne2k` for NE2000 on PCI, which QEMU and v86 have, and `virtio`. The kernel looks for frames
  whenever it has been through all programs, so there are no interrupts.
- **The website.** A page can't open TCP connections. v86 answers on port 80 itself, and turns each HTTP request into a
  `fetch` of the browser, which works for servers that send `Access-Control-Allow-Origin`.
  `fetch` sends the whole address there for `https://`, so the browser makes the encrypted connection. The file
  `/etc/web-proxy`, which only the website has, says where.
- **Ports.** `listen` in the module `muruos` opens one, which only root can do below 1024, and `sock_accept` of WASI
  takes the connections. 16 can wait. While there is no room, requests for more are ignored, and the other computer asks
  again after about a second.
- **The web server** is a program in Murulang, `web`, which is a package. [Its settings](web.md)
- **Which address.** If both computers have IPv6, that is tried first. An address that doesn't answer for 2 seconds is
  given up for the next one.
- **Datagrams.** `datagrams` opens a UDP port. Each read gives one datagram, after a line with the address and port that
  it is from, and each write sends one that starts with such a line.
- **`ping`** asks another computer for an answer, and this computer answers others. `net` shows addresses, ports and
  connections.

### Encryption

`crates/crypto` has TLS 1.3 with [rustls](https://github.com/rustls/rustls) and the ciphers of
[RustCrypto](https://github.com/RustCrypto). It is in the kernel because the one for RISC-V interprets programs, which
would make the arithmetic slow there. A program calls `encrypt` for a connection that it has, and reads and writes as
before.

- **Keys** are agreed on with X25519MLKEM768, X25519 or P-256, and the data is encrypted with ChaCha20-Poly1305 or
  AES-GCM. Servers that only have TLS 1.2 are refused.
- **Certificates** are checked for the name, the time and the signatures, up to the authorities that Mozilla trusts. Files
  `/etc/certificates/*.pem` add others. Revoked certificates aren't noticed.
- **Random numbers** come from ChaCha20. Its key is mixed from the instruction of the processor for this (RDRAND, RNDR)
  or a virtio device, the clocks, the times at which keys are pressed, and `/etc/seed`, which each start replaces.

### Logging in from other computers

`ssh`, `scp`, `sftp` and `sshfs` of other computers can use this one while `sshd` runs, which `su root pkg install sshd` installs. The protocol is in
`crates/crypto` too, and `remote` in `crates/core` connects it with the network and the programs.

- **Who gets in.** The kernel compares passwords, and looks for public keys in `.ssh/authorized_keys` in the folder of
  the user, if nobody else can write to that file. Ed25519, ECDSA with P-256, and RSA keys work. A user without a password
  needs a key, and so does root. One password is compared every half second, and after five wrong ones the connection
  ends.
- **Encryption.** Keys are agreed on with mlkem768x25519-sha256 or curve25519-sha256, and the data is encrypted with
  chacha20-poly1305@openssh.com. Other methods aren't there. New keys are made after 1 GB, or when the client asks.
- **The key of this computer** is `/etc/sshkey`, which the first start of `sshd` makes. `sshd -k` shows the public part.
- **What runs there.** `sshd` starts a program for each connection, which goes on as the user and starts the shell or the
  command. Each connection with a terminal has its own ctrl-C, ctrl-Z and size. When the connection ends, its programs get
  the signal `HUP`, but not those in the background.
- **Files** go through `sftp`, a program in Murulang that comes with `sshd`. Ports aren't forwarded.

## Virtio

`virtio` in `crates/core` has disks, network cards and random numbers, as virtio 1.0 describes them. On ARM and RISC-V
their registers are at fixed addresses. On PCs `pci` finds them, also behind bridges, and the registers are reached
through the configuration of the device, because their memory can be far above 4 GB. The kernel tells the devices not to
interrupt it.

## Missing

1. **More disks.** SD cards on the Pi, and USB. FAT32, to exchange files with other systems.
2. **More of the network.** Drivers for the cards of real computers. The Pi 3 needs USB for it, the
   Pi 4 a driver of its own.
3. **USB keyboards.** PCs read PS/2, which many BIOS machines also imitate for USB. A Pi has only the serial port.
4. **Power off on real PCs** needs ACPI. Outside QEMU the screen says that it is safe to turn off.
5. **Raspberry Pi 5**, and asking a Pi how much memory it has.
6. **A Murulang compiler in Murulang.**
