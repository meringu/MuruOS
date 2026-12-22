//! Build and run tooling: `cargo xtask <command>`.
//!
//!   userland            compile the Murulang programs in userland/ to target/userland
//!   initramfs           pack rootfs/, the programs and their sources into target/initramfs.tar
//!   kernel              build the x86_64 kernel
//!   image               build UEFI and BIOS disk images in target/images/
//!   run [--bios]        boot in QEMU (window + serial on the terminal)
//!   test-boot [--bios]  boot headless, type commands on the serial port, check the replies
//!   test-boot-i686      boot the 32-bit kernel (the one the website runs) in QEMU
//!   disk FILE            make a disk image that MuruOS keeps /home on
//!   web                 build the static site in target/web (page + i686 kernel + v86)
//!   kernel-aarch64 [--platform virt|rpi3|rpi4]       build the aarch64 kernel
//!   pi-image --platform rpi3|rpi4                    kernel8.img + config.txt for an SD card
//!   run-aarch64 / test-boot-aarch64 [--platform ..]  QEMU (virt, or raspi3b for rpi3)

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

fn run(cmd: &mut Command) {
    let status = cmd.status().unwrap_or_else(|e| panic!("cannot run {cmd:?}: {e}"));
    if !status.success() {
        eprintln!("command failed: {cmd:?}");
        std::process::exit(status.code().unwrap_or(1));
    }
}

/// Compiles the programs into target/userland, one file each.
fn userland() -> PathBuf {
    let dir = root().join("target/userland");
    let programs = userland::programs().unwrap_or_else(|e| {
        eprint!("{e}");
        std::process::exit(1);
    });
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    for (name, wasm) in programs {
        fs::write(dir.join(name), wasm).unwrap();
    }
    dir
}

// --- ustar writer ---

fn tar_entry(out: &mut Vec<u8>, path: &str, data: &[u8], dir: bool) {
    let mut h = [0u8; 512];
    let name = if dir { format!("{path}/") } else { path.to_string() };
    assert!(name.len() < 100, "path too long for the simple tar writer: {name}");
    h[..name.len()].copy_from_slice(name.as_bytes());
    let mode = if dir { "0000755" } else { "0000644" };
    h[100..107].copy_from_slice(mode.as_bytes());
    h[108..115].copy_from_slice(b"0000000");
    h[116..123].copy_from_slice(b"0000000");
    let size = if dir { 0 } else { data.len() };
    h[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
    h[136..147].copy_from_slice(b"00000000000");
    h[148..156].fill(b' ');
    h[156] = if dir { b'5' } else { b'0' };
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    let sum: u32 = h.iter().map(|&b| b as u32).sum();
    h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
    h[155] = b' ';
    out.extend_from_slice(&h);
    if !dir {
        out.extend_from_slice(data);
        out.resize(out.len().div_ceil(512) * 512, 0);
    }
}

/// Adds what is in a folder, under another path.
fn pack(out: &mut Vec<u8>, folder: &Path, rel: &str) {
    let mut entries: Vec<_> = fs::read_dir(folder).unwrap().flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let path = if rel.is_empty() { name } else { format!("{rel}/{name}") };
        if e.file_type().unwrap().is_dir() {
            tar_entry(out, &path, &[], true);
            pack(out, &e.path(), &path);
        } else {
            tar_entry(out, &path, &fs::read(e.path()).unwrap(), false);
        }
    }
}

fn initramfs() -> PathBuf {
    let programs = userland();
    let mut tar = Vec::new();
    pack(&mut tar, &root().join("rootfs"), "");
    tar_entry(&mut tar, "bin", &[], true);
    pack(&mut tar, &programs, "bin");
    // `muru` can compile them there.
    tar_entry(&mut tar, "usr/src", &[], true);
    pack(&mut tar, &root().join("userland"), "usr/src");
    tar.extend_from_slice(&[0u8; 1024]);
    let out = root().join("target/initramfs.tar");
    fs::create_dir_all(out.parent().unwrap()).unwrap();
    fs::write(&out, tar).unwrap();
    out
}

fn kernel() -> PathBuf {
    initramfs();
    let dir = root().join("crates/kernel-x86_64");
    run(Command::new("cargo").current_dir(&dir).args(["build", "--release", "--target", "x86_64-unknown-none"]));
    dir.join("target/x86_64-unknown-none/release/muruos-x86_64")
}

fn images() -> (PathBuf, PathBuf) {
    let k = kernel();
    let dir = root().join("target/images");
    fs::create_dir_all(&dir).unwrap();
    let (uefi, bios) = (dir.join("muruos-x86_64-uefi.img"), dir.join("muruos-x86_64-bios.img"));
    let b = bootloader::DiskImageBuilder::new(k);
    b.create_uefi_image(&uefi).expect("UEFI image");
    b.create_bios_image(&bios).expect("BIOS image");
    (uefi, bios)
}

// --- QEMU: use a local one if there is one, otherwise a container ---

const QEMU_IMAGE: &str = "muruos-qemu:1";

fn have(cmd: &str) -> bool {
    Command::new(cmd).arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok()
}

fn ovmf() -> Option<PathBuf> {
    [
        "/usr/share/OVMF/OVMF_CODE_4M.fd",
        "/usr/share/OVMF/OVMF_CODE.fd",
        "/usr/share/ovmf/OVMF.fd",
        "/usr/share/qemu/OVMF.fd",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|p| p.exists())
}

thread_local! {
    static CONTAINER: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// A disk that MuruOS takes for `/home`. It writes only to one that starts like this.
fn new_disk(path: &Path) {
    let mut data = vec![0; 16 << 20];
    data[..muru_core::disk::MARK.len()].copy_from_slice(muru_core::disk::MARK);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

/// The disk for `run`, which stays, or a new one for a test
fn home_disk(test: bool) -> PathBuf {
    let path = root().join(if test { "target/test-home.img" } else { "target/home.img" });
    if test || !path.exists() {
        new_disk(&path);
    }
    path
}

/// Gets the disk back from the container, if QEMU ran in one.
fn keep_disk(path: &Path) {
    CONTAINER.with(|c| {
        if let Some(name) = c.borrow().as_ref() {
            run(Command::new("docker").arg("cp").arg(format!("{name}:/home.img")).arg(path));
        }
    });
}

/// A network card. Port 80 of 10.0.2.100 answers with a page, for the tests.
fn network(card: &str) -> [String; 4] {
    let page = "HTTP/1.1 200 OK\\r\\nTransfer-Encoding: chunked\\r\\n\\r\\n6\\r\\nfrom a\\r\\nA\\r\\n web page\\n\\r\\n0\\r\\n\\r\\n";
    // It reads the request first. If it ended before that, QEMU would drop the answer.
    let request = "while read -r l; do [ ${#l} -lt 2 ] && break; done";
    let server = format!("guestfwd=tcp:10.0.2.100:80-cmd:sh -c \"{request}; printf '{page}'\"");
    ["-netdev".into(), format!("user,id=net,{server}"), "-device".into(), format!("{card},netdev=net")]
}

fn qemu_args(bios: bool, display: bool, serial: &str, fw: &str, img: &str, home: &str) -> Vec<String> {
    let mut args: Vec<String> = vec!["-m".into(), "512M".into(), "-serial".into(), serial.into(), "-no-reboot".into()];
    if !display {
        args.extend(["-display".into(), "none".into()]);
    }
    if !bios {
        args.extend(["-drive".into(), format!("if=pflash,format=raw,readonly=on,file={fw}")]);
    }
    args.extend(network("ne2k_pci"));
    for disk in [img, home] {
        args.extend(["-drive".into(), format!("format=raw,file={disk}")]);
    }
    args
}

/// Run `program args` in the QEMU helper container, with `files` copied in first. The Docker daemon may be
/// remote (docker-in-docker), so nothing is bind-mounted.
fn container_command(program: &str, args: &[String], files: &[(&Path, &str)]) -> Command {
    let name = format!("muruos-qemu-{}", std::process::id());
    let has = Command::new("docker")
        .args(["image", "inspect", QEMU_IMAGE])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !has {
        let mut b = Command::new("docker")
            .args(["build", "-t", QEMU_IMAGE, "-"])
            .stdin(Stdio::piped())
            .spawn()
            .expect("docker build");
        b.stdin.take().unwrap().write_all(b"FROM debian:bookworm-slim\nRUN apt-get update && apt-get install -y --no-install-recommends qemu-system-x86 qemu-system-arm ovmf && rm -rf /var/lib/apt/lists/*\n").unwrap();
        assert!(b.wait().unwrap().success(), "docker build failed");
    }
    let _ = Command::new("docker").args(["rm", "-f", &name]).stdout(Stdio::null()).stderr(Stdio::null()).status();
    let mut create = Command::new("docker");
    create.args(["create", "-i", "--name", &name, QEMU_IMAGE, program]).args(args);
    run(&mut create);
    CONTAINER.with(|c| *c.borrow_mut() = Some(name.clone()));
    for (host, inside) in files {
        run(Command::new("docker").arg("cp").arg(host).arg(format!("{name}:{inside}")));
    }
    let mut c = Command::new("docker");
    c.args(["start", "-ai", &name]);
    c
}

fn cleanup() {
    CONTAINER.with(|c| {
        if let Some(n) = c.borrow_mut().take() {
            let _ = Command::new("docker").args(["rm", "-f", &n]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
    });
}

fn qemu_command(img: &Path, home: &Path, bios: bool, display: bool, serial: &str) -> Command {
    if have("qemu-system-x86_64") && (bios || ovmf().is_some()) {
        let fw = ovmf().map(|p| p.display().to_string()).unwrap_or_default();
        let mut c = Command::new("qemu-system-x86_64");
        c.args(qemu_args(bios, display, serial, &fw, &img.display().to_string(), &home.display().to_string()));
        return c;
    }
    let args = qemu_args(bios, display, serial, "/usr/share/OVMF/OVMF_CODE_4M.fd", "/disk.img", "/home.img");
    container_command("qemu-system-x86_64", &args, &[(img, "/disk.img"), (home, "/home.img")])
}

/// QEMU for the aarch64 kernels. `platform` is virt, rpi3 or rpi4 (rpi4 needs QEMU 9+).
fn qemu_aarch64(elf: &Path, home: &Path, platform: &str, serial: &str) -> Command {
    let machine: &[&str] = match platform {
        "virt" => &["-M", "virt", "-cpu", "cortex-a72", "-m", "1G"],
        "rpi3" => &["-M", "raspi3b"],
        "rpi4" => &["-M", "raspi4b"],
        p => panic!("unknown platform {p}"),
    };
    let mut args: Vec<String> = machine.iter().map(|s| s.to_string()).collect();
    args.extend(["-display".into(), "none".into(), "-serial".into(), serial.into(), "-no-reboot".into()]);
    let disk = |path: &str| -> Vec<String> {
        if platform != "virt" {
            return Vec::new();
        }
        let drive = format!("if=none,id=home,format=raw,file={path}");
        let mut all = Vec::from(network("virtio-net-device"));
        all.extend(
            ["-global", "virtio-mmio.force-legacy=false", "-drive", &drive, "-device", "virtio-blk-device,drive=home"]
                .map(String::from),
        );
        all
    };
    if have("qemu-system-aarch64") {
        args.extend(disk(&home.display().to_string()));
        args.extend(["-kernel".into(), elf.display().to_string()]);
        let mut c = Command::new("qemu-system-aarch64");
        c.args(args);
        return c;
    }
    args.extend(disk("/home.img"));
    args.extend(["-kernel".into(), "/kernel.elf".into()]);
    container_command("qemu-system-aarch64", &args, &[(elf, "/kernel.elf"), (home, "/home.img")])
}

fn kernel_i686() -> PathBuf {
    initramfs();
    let dir = root().join("crates/kernel-i686");
    run(Command::new("cargo").current_dir(&dir).args(["build", "--release"]));
    dir.join("target/i686-muruos/release/muruos-i686")
}

fn qemu_i386(elf: &Path, home: &Path, serial: &str) -> Command {
    let mut args: Vec<String> =
        ["-m", "512M", "-display", "none", "-no-reboot", "-serial"].iter().map(|s| s.to_string()).collect();
    args.push(serial.into());
    args.extend(network("ne2k_pci"));
    if have("qemu-system-i386") {
        args.extend(["-drive".into(), format!("format=raw,file={}", home.display())]);
        args.extend(["-kernel".into(), elf.display().to_string()]);
        let mut c = Command::new("qemu-system-i386");
        c.args(args);
        return c;
    }
    args.extend(["-drive".into(), "format=raw,file=/home.img".into()]);
    args.extend(["-kernel".into(), "/kernel.elf".into()]);
    container_command("qemu-system-i386", &args, &[(elf, "/kernel.elf"), (home, "/home.img")])
}

// v86 (browser PC emulator) assets, pinned. The BIOS files are not in the npm package.
const V86_NPM: &str = "0.5.494";
const V86_BIOS_REV: &str = "3d290f2fcdde31e41a70374fc87fc6ba19bc6849";

/// Assemble the static site in target/web: the page, the i686 kernel and the v86 emulator.
fn web() -> PathBuf {
    let kernel = kernel_i686();
    let out = root().join("target/web");
    let vendor = root().join("target/vendor/v86");
    let _ = fs::remove_dir_all(&out);
    fs::create_dir_all(&out).unwrap();
    fs::create_dir_all(&vendor).unwrap();
    if !vendor.join("libv86.js").exists() {
        let tmp = vendor.join("npm");
        fs::create_dir_all(&tmp).unwrap();
        run(Command::new("npm").current_dir(&tmp).args(["pack", &format!("v86@{V86_NPM}"), "--silent"]));
        let tgz = fs::read_dir(&tmp)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "tgz"))
            .expect("npm pack output");
        run(Command::new("tar").current_dir(&tmp).args(["xzf"]).arg(&tgz));
        for f in ["libv86.js", "v86.wasm"] {
            fs::copy(tmp.join("package/build").join(f), vendor.join(f)).unwrap();
        }
        fs::copy(tmp.join("package/LICENSE"), vendor.join("LICENSE.v86")).unwrap();
        for f in ["seabios.bin", "vgabios.bin"] {
            run(Command::new("curl")
                .args(["-fsSL", "-o"])
                .arg(vendor.join(f))
                .arg(format!("https://raw.githubusercontent.com/copy/v86/{V86_BIOS_REV}/bios/{f}")));
        }
    }
    for f in ["libv86.js", "v86.wasm", "seabios.bin", "vgabios.bin", "LICENSE.v86"] {
        fs::copy(vendor.join(f), out.join(f)).unwrap();
    }
    for f in ["index.html", "icon.svg", "CNAME"] {
        fs::copy(root().join("web").join(f), out.join(f)).unwrap();
    }
    fs::copy(kernel, out.join("muruos-i686.elf")).unwrap();
    out
}

fn test_boot_i686() {
    let elf = kernel_i686();
    drive(qemu_i386(&elf, &home_disk(true), "stdio"), "i686 multiboot", true, true);
}

fn kernel_aarch64(platform: &str) -> PathBuf {
    initramfs();
    let dir = root().join("crates/kernel-aarch64");
    run(Command::new("cargo").current_dir(&dir).args([
        "build",
        "--release",
        "--target",
        "aarch64-unknown-none-softfloat",
        "--no-default-features",
        "--features",
        platform,
    ]));
    let elf = dir.join("target/aarch64-unknown-none-softfloat/release/muruos-aarch64");
    let out = root().join(format!("target/images/muruos-{platform}.elf"));
    fs::create_dir_all(out.parent().unwrap()).unwrap();
    fs::copy(&elf, &out).unwrap();
    out
}

/// Raspberry Pi SD card contents: kernel8.img + config.txt (copy next to the firmware files).
fn pi_image(platform: &str) -> PathBuf {
    let elf = kernel_aarch64(platform);
    let dir = root().join(format!("target/images/{platform}-sdcard"));
    fs::create_dir_all(&dir).unwrap();
    let objcopy = Command::new("rustc").args(["--print", "sysroot"]).output().unwrap();
    let sysroot = String::from_utf8(objcopy.stdout).unwrap().trim().to_string();
    let tool = fs::read_dir(format!("{sysroot}/lib/rustlib"))
        .unwrap()
        .flatten()
        .map(|e| e.path().join("bin/llvm-objcopy"))
        .find(|p| p.exists())
        .expect("llvm-objcopy (rustup component add llvm-tools)");
    run(Command::new(tool).args(["-O", "binary"]).arg(&elf).arg(dir.join("kernel8.img")));
    fs::write(
        dir.join("config.txt"),
        "# Copy kernel8.img and this file onto a Raspberry Pi boot partition (with the stock firmware files).\narm_64bit=1\nenable_uart=1\nkernel=kernel8.img\nuart_2ndstage=1\ndisable_splash=1\n",
    )
    .unwrap();
    dir
}

fn test_boot_aarch64(platform: &str) {
    let elf = kernel_aarch64(platform);
    let cmd = qemu_aarch64(&elf, &home_disk(true), platform, "stdio");
    drive(cmd, &format!("aarch64 {platform}"), platform == "virt", platform == "virt");
}

fn test_boot(bios: bool) {
    let (uefi, bios_img) = images();
    let img = if bios { bios_img } else { uefi };
    drive(
        qemu_command(&img, &home_disk(true), bios, false, "stdio"),
        if bios { "x86_64 BIOS" } else { "x86_64 UEFI" },
        true,
        true,
    );
}

/// Boot a command that exposes the guest's serial port on stdio, type at it, and check the replies. With a disk, turn it
/// off and on again, and see whether a file is still there.
fn drive(mut cmd: Command, what: &str, disk: bool, net: bool) {
    let count = format!("{:7}", fs::read_dir(root().join("target/userland")).unwrap().count());
    let mut steps = vec![
        ("", ":~$ "),
        ("echo hello wasm\r", "hello wasm"),
        ("echo one two three | tr ' ' '\\n' | wc -l\r", "      3"),
        ("mkdir /tmp/x && cd /tmp/x && echo hi > f && cat f && pwd\r", "/tmp/x"),
        ("yes | head -2 | nl\r", "     2\ty"),
        // More than a pipe holds
        ("seq 20000 | sort -rn | tail -1; echo sorted\r", "\nsorted"),
        ("cd; muru build hello.muru; ./hello.wasm Pi\r", "Kia ora, Pi!"),
        ("sleep 1000\r", "sleep 1000"),
        ("\x03", "^C"),
        ("ls /bin | wc -l; echo $?\r", &count),
    ];
    if net {
        steps.push(("fetch 10.0.2.100/page | tr a-z A-Z\r", "FROM A WEB PAGE"));
    }
    if disk {
        steps.push(("mkdir -p a/b; echo from the disk > a/b/c; poweroff\r", "Powering off."));
    }
    let mut ok = talk(&mut cmd, &steps);
    if ok && disk {
        ok = talk(&mut cmd, &[("", ":~$ "), ("cat a/b/c | tr a-z A-Z; ls\r", "FROM THE DISK"), ("\r", "hello.wasm")]);
    }
    cleanup();
    if !ok {
        std::process::exit(1);
    }
    println!("boot test passed ({what})");
}

/// Starts the machine once. True if all replies came.
fn talk(cmd: &mut Command, steps: &[(&str, &str)]) -> bool {
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("qemu");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut seen = String::new();
    let wait_for = |needle: &str, secs: u64, seen: &mut String| -> bool {
        let end = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < end {
            if seen.contains(needle) {
                return true;
            }
            if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(200)) {
                seen.push_str(&String::from_utf8_lossy(&chunk));
            }
        }
        seen.contains(needle)
    };
    let mut ok = true;
    for (send, expect) in steps {
        if !send.is_empty() {
            stdin.write_all(send.as_bytes()).unwrap();
            stdin.flush().unwrap();
        }
        let found = wait_for(expect, 120, &mut seen);
        println!("[{}] {:?} -> {:?}", if found { " ok " } else { "FAIL" }, send.trim_end(), expect);
        if !found {
            ok = false;
            break;
        }
    }
    // It may be turning itself off.
    let end = Instant::now() + Duration::from_secs(5);
    while ok && steps.last().is_some_and(|s| s.0.contains("poweroff")) && Instant::now() < end {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    if !ok {
        eprintln!("--- serial output ---\n{seen}");
    }
    ok
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let bios = args.iter().any(|a| a == "--bios");
    let platform = args
        .iter()
        .position(|a| a == "--platform")
        .and_then(|i| args.get(i + 1))
        .cloned()
        .unwrap_or_else(|| "virt".into());
    match args.first().map(|s| s.as_str()) {
        Some("userland") => println!("{}", userland().display()),
        Some("initramfs") => println!("{}", initramfs().display()),
        Some("kernel") => println!("{}", kernel().display()),
        Some("image") => {
            let (u, b) = images();
            println!("{}\n{}", u.display(), b.display());
        }
        Some("run") => {
            let (u, b) = images();
            let home = home_disk(false);
            run(&mut qemu_command(if bios { &b } else { &u }, &home, bios, true, "stdio"));
            keep_disk(&home);
            cleanup();
        }
        Some("test-boot") => test_boot(bios),
        Some("test-boot-i686") => test_boot_i686(),
        Some("disk") => match args.get(1) {
            Some(path) if !Path::new(path).exists() => new_disk(&std::path::absolute(path).unwrap()),
            Some(path) => {
                eprintln!("{path} exists already");
                std::process::exit(1);
            }
            None => {
                eprintln!("usage: cargo xtask disk FILE");
                std::process::exit(2);
            }
        },
        Some("web") => println!("{}", web().display()),
        Some("kernel-aarch64") => println!("{}", kernel_aarch64(&platform).display()),
        Some("pi-image") => println!("{}", pi_image(&platform).display()),
        Some("run-aarch64") => {
            let home = home_disk(false);
            run(&mut qemu_aarch64(&kernel_aarch64(&platform), &home, &platform, "stdio"));
            keep_disk(&home);
            cleanup();
        }
        Some("test-boot-aarch64") => test_boot_aarch64(&platform),
        _ => {
            eprintln!("usage: cargo xtask <userland|initramfs|kernel|image|run|test-boot> [--bios]\n       cargo xtask <kernel-aarch64|pi-image|run-aarch64|test-boot-aarch64> [--platform virt|rpi3|rpi4]\n       cargo xtask <test-boot-i686|web>\n       cargo xtask disk FILE");
            std::process::exit(2);
        }
    }
}
