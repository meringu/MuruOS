//! Build and run tooling: `cargo xtask <command>`.
//!
//!   userland            build the WASI userland (userland/target/wasm32-wasip1/release/box.wasm)
//!   initramfs           pack rootfs/ and /bin/box into target/initramfs.tar
//!   kernel              build the x86_64 kernel
//!   image               build UEFI and BIOS disk images in target/images/
//!   run [--bios]        boot in QEMU (window + serial on the terminal)
//!   test-boot [--bios]  boot headless, type commands on the serial port, check the replies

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

fn userland() -> PathBuf {
    let dir = root().join("userland");
    run(Command::new("cargo").current_dir(&dir).args(["build", "--release", "--target", "wasm32-wasip1"]));
    dir.join("target/wasm32-wasip1/release/box.wasm")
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

fn pack(out: &mut Vec<u8>, base: &Path, rel: &str) {
    let mut entries: Vec<_> = fs::read_dir(base.join(rel)).unwrap().flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let path = if rel.is_empty() { name } else { format!("{rel}/{name}") };
        if e.file_type().unwrap().is_dir() {
            tar_entry(out, &path, &[], true);
            pack(out, base, &path);
        } else {
            tar_entry(out, &path, &fs::read(e.path()).unwrap(), false);
        }
    }
}

fn initramfs() -> PathBuf {
    let boxed = userland();
    let mut tar = Vec::new();
    pack(&mut tar, &root().join("rootfs"), "");
    tar_entry(&mut tar, "bin", &[], true);
    tar_entry(&mut tar, "bin/box", &fs::read(boxed).unwrap(), false);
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
    ["/usr/share/OVMF/OVMF_CODE_4M.fd", "/usr/share/OVMF/OVMF_CODE.fd", "/usr/share/ovmf/OVMF.fd", "/usr/share/qemu/OVMF.fd"]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
}

thread_local! {
    static CONTAINER: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

fn qemu_args(bios: bool, display: bool, serial: &str, fw: &str, img: &str) -> Vec<String> {
    let mut args: Vec<String> = vec!["-m".into(), "512M".into(), "-serial".into(), serial.into(), "-no-reboot".into()];
    if !display {
        args.extend(["-display".into(), "none".into()]);
    }
    if !bios {
        args.extend(["-drive".into(), format!("if=pflash,format=raw,readonly=on,file={fw}")]);
    }
    args.extend(["-drive".into(), format!("format=raw,file={img}")]);
    args
}

fn container_command(name: String, img: &Path, bios: bool, display: bool, serial: &str) -> Command {
    let args = qemu_args(bios, display, serial, "/usr/share/OVMF/OVMF_CODE_4M.fd", "/disk.img");
    let mut create = Command::new("docker");
    create.args(["create", "-i", "--name", &name, QEMU_IMAGE, "qemu-system-x86_64"]).args(&args);
    run(&mut create);
    run(Command::new("docker").arg("cp").arg(img).arg(format!("{name}:/disk.img")));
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

fn qemu_command(img: &Path, bios: bool, display: bool, serial: &str) -> Command {
    let local = have("qemu-system-x86_64") && (bios || ovmf().is_some());
    if local {
        let fw = ovmf().map(|p| p.display().to_string()).unwrap_or_default();
        let mut c = Command::new("qemu-system-x86_64");
        c.args(qemu_args(bios, display, serial, &fw, &img.display().to_string()));
        return c;
    }
    {
        // Build the helper image once.
        let has = Command::new("docker").args(["image", "inspect", QEMU_IMAGE]).stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false);
        if !has {
            let mut b = Command::new("docker").args(["build", "-t", QEMU_IMAGE, "-"]).stdin(Stdio::piped()).spawn().expect("docker build");
            b.stdin.take().unwrap().write_all(b"FROM debian:bookworm-slim\nRUN apt-get update && apt-get install -y --no-install-recommends qemu-system-x86 qemu-system-arm qemu-system-gui ovmf && rm -rf /var/lib/apt/lists/*\n").unwrap();
            assert!(b.wait().unwrap().success(), "docker build failed");
        }
        // The Docker daemon may be remote (docker-in-docker), so copy the image in rather than bind-mounting it.
        let name = format!("muruos-qemu-{}", std::process::id());
        CONTAINER.with(|c| *c.borrow_mut() = Some(name.clone()));
        container_command(name, img, bios, display, serial)
    }
}

fn test_boot(bios: bool) {
    let (uefi, bios_img) = images();
    let img = if bios { bios_img } else { uefi };
    let mut child = qemu_command(&img, bios, false, "stdio").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("qemu");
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
    let mut wait_for = |needle: &str, secs: u64, seen: &mut String| -> bool {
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
    let steps: &[(&str, &str)] = &[
        ("", ":~$ "),
        ("echo hello wasm\r", "hello wasm"),
        ("echo one two three | tr ' ' '\\n' | wc -l\r", "      3"),
        ("mkdir /tmp/x && cd /tmp/x && echo hi > f && cat f && pwd\r", "/tmp/x"),
        ("ls /bin | wc -l\r", "     42"),
    ];
    let mut ok = true;
    for (send, expect) in steps {
        if !send.is_empty() {
            stdin.write_all(send.as_bytes()).unwrap();
            stdin.flush().unwrap();
        }
        let found = wait_for(expect, 90, &mut seen);
        println!("[{}] {:?} -> {:?}", if found { " ok " } else { "FAIL" }, send.trim_end(), expect);
        if !found {
            ok = false;
            break;
        }
    }
    let _ = child.kill();
    cleanup();
    if !ok {
        eprintln!("--- serial output ---\n{seen}");
        std::process::exit(1);
    }
    println!("boot test passed ({})", if bios { "BIOS" } else { "UEFI" });
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let bios = args.iter().any(|a| a == "--bios");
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
            run(&mut qemu_command(if bios { &b } else { &u }, bios, true, "stdio"));
            cleanup();
        }
        Some("test-boot") => test_boot(bios),
        _ => {
            eprintln!("usage: cargo xtask <userland|initramfs|kernel|image|run|test-boot> [--bios]");
            std::process::exit(2);
        }
    }
}
