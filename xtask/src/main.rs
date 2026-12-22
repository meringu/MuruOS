//! Build and run tooling: `cargo xtask <command>`.
//!
//!   userland            compile the Murulang programs in userland/ to target/userland
//!   initramfs           pack rootfs/, the programs and their sources into target/initramfs.tar
//!   kernel              build the x86_64 kernel
//!   image               build UEFI and BIOS disk images in target/images/
//!   run [--bios]        boot in QEMU (window + serial on the terminal)
//!   test-boot [--bios]  boot headless, type commands on the serial port, check the replies
//!   test-boot-i686      boot the 32-bit kernel (the one the website runs) in QEMU
//!   disk FILE            make an empty disk image for the files of MuruOS
//!   web                 build the static site in target/web (page + i686 kernel + v86)
//!   kernel-aarch64 [--platform virt|rpi3|rpi4]       build the aarch64 kernel
//!   pi-image --platform rpi3|rpi4                    kernel8.img + config.txt for an SD card
//!   kernel-riscv64      build the riscv64 kernel, for QEMU's machine `virt`
//!   run-riscv64 / test-boot-riscv64                  the same as for aarch64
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

/// `website` is for the one in the emulator of the website, whose browser makes the encrypted connections.
fn initramfs(website: bool) -> PathBuf {
    let programs = userland();
    let mut tar = Vec::new();
    pack(&mut tar, &root().join("rootfs"), "");
    tar_entry(&mut tar, "bin", &[], true);
    pack(&mut tar, &programs, "bin");
    // `muru` can compile them there.
    tar_entry(&mut tar, "usr/src", &[], true);
    pack(&mut tar, &root().join("userland"), "usr/src");
    if website {
        tar_entry(&mut tar, "etc/web-proxy", b"192.168.86.1\n", false);
    }
    tar.extend_from_slice(&[0u8; 1024]);
    let out = root().join("target/initramfs.tar");
    fs::create_dir_all(out.parent().unwrap()).unwrap();
    fs::write(&out, tar).unwrap();
    out
}

fn kernel() -> PathBuf {
    initramfs(false);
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

const QEMU_IMAGE: &str = "muruos-qemu:4";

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

/// Its name, and where the files are that were copied into it
type Container = (String, Vec<(PathBuf, String)>);

thread_local! {
    static CONTAINER: std::cell::RefCell<Option<Container>> = const { std::cell::RefCell::new(None) };
}

/// A disk for the files of MuruOS. It writes only to one that starts like this.
fn new_disk(path: &Path) {
    let mut data = vec![0; 64 << 20];
    data[..muru_core::files::MARK.len()].copy_from_slice(muru_core::files::MARK);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

/// The disk for `run`, which stays
fn home_disk() -> PathBuf {
    let path = root().join("target/home.img");
    if !path.exists() {
        new_disk(&path);
    }
    path
}

/// Where a disk is in the container
fn inside(n: usize) -> String {
    format!("/home{n}.img")
}

/// Gets the disks back from the container, if QEMU ran in one.
fn keep_disks(paths: &[&Path]) {
    CONTAINER.with(|c| {
        if let Some((name, files)) = c.borrow().as_ref() {
            for (path, inside) in files.iter().filter(|f| paths.contains(&f.0.as_path())) {
                run(Command::new("docker").args(["cp", "-q"]).arg(format!("{name}:{inside}")).arg(path));
            }
        }
    });
}

/// QEMU with its files and disks, on this computer or in the container. `args` gets their paths.
fn qemu(
    program: &str,
    files: &[(&Path, &str)],
    disks: &[&Path],
    args: impl Fn(&[String], &[String]) -> Vec<String>,
) -> Command {
    if have(program) {
        let here = |p: &Path| p.display().to_string();
        let files: Vec<_> = files.iter().map(|f| here(f.0)).collect();
        let disks: Vec<_> = disks.iter().map(|d| here(d)).collect();
        let mut c = Command::new(program);
        c.args(args(&files, &disks));
        return c;
    }
    let places: Vec<String> = (0..disks.len()).map(inside).collect();
    let mut all = files.to_vec();
    all.extend(disks.iter().zip(&places).map(|(d, p)| (*d, &p[..])));
    let files: Vec<_> = files.iter().map(|f| f.1.to_string()).collect();
    container_command(program, &args(&files, &places), &all)
}

fn drives(disks: &[String]) -> impl Iterator<Item = String> + '_ {
    disks.iter().flat_map(|d| ["-drive".into(), format!("format=raw,file={d}")])
}

/// A network card. Port 80 of 10.0.2.100 answers with a page, for the tests.
fn network(card: &str) -> [String; 4] {
    let page = "HTTP/1.1 200 OK\\r\\nTransfer-Encoding: chunked\\r\\n\\r\\n6\\r\\nfrom a\\r\\nA\\r\\n web page\\n\\r\\n0\\r\\n\\r\\n";
    // It reads the request first. If it ended before that, QEMU would drop the answer.
    let request = "while read -r l; do [ ${#l} -lt 2 ] && break; done";
    let server = format!("guestfwd=tcp:10.0.2.100:80-cmd:sh -c \"{request}; printf '{page}'\"");
    ["-netdev".into(), format!("user,id=net,{server}"), "-device".into(), format!("{card},netdev=net")]
}

/// Virtio disks, network card and random numbers. `bus` is "device" for those at fixed addresses, or "pci".
fn virtio(bus: &str, disks: &[String]) -> Vec<String> {
    let mut args = network(&format!("virtio-net-{bus}")).to_vec();
    args.extend(["-device".into(), format!("virtio-rng-{bus}")]);
    for (n, disk) in disks.iter().enumerate() {
        args.extend(["-drive".into(), format!("if=none,id=home{n},format=raw,file={disk}")]);
        args.extend(["-device".into(), format!("virtio-blk-{bus},drive=home{n}")]);
    }
    args
}

/// With a BIOS it is an older computer, with IDE disks and an NE2000. With UEFI it is a newer one: the first disk for files is
/// NVMe with blocks of 4096 bytes, the second SATA, and the network virtio.
fn qemu_args(bios: bool, display: bool, serial: &str, fw: &str, disks: &[String]) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-m".into(),
        "512M".into(),
        "-smp".into(),
        "4".into(),
        "-serial".into(),
        serial.into(),
        "-no-reboot".into(),
    ];
    if !display {
        args.extend(["-display".into(), "none".into()]);
    }
    if !bios {
        args.extend(["-drive".into(), format!("if=pflash,format=raw,readonly=on,file={fw}")]);
    }
    if bios {
        args.extend(network("ne2k_pci"));
        args.extend(drives(disks));
    } else {
        args.extend(drives(&disks[..1]));
        args.extend(virtio("pci", &[]));
        let homes =
            [("nvme,serial=home,logical_block_size=4096,physical_block_size=4096", ""), ("ide-hd", ",bus=sata.0")];
        args.extend(["-device".into(), "ahci,id=sata".into()]);
        for (n, (disk, (device, bus))) in disks[1..].iter().zip(homes).enumerate() {
            args.extend(["-drive".into(), format!("if=none,id=home{n},format=raw,file={disk}")]);
            args.extend(["-device".into(), format!("{device},drive=home{n}{bus}")]);
        }
    }
    args
}

/// The image has the same Ubuntu as `ubuntu-latest` on GitHub, so the same QEMU as in CI.
///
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
        b.stdin.take().unwrap().write_all(b"FROM ubuntu:26.04\nRUN apt-get update && apt-get install -y --no-install-recommends qemu-system-x86 qemu-system-arm qemu-system-misc qemu-system-riscv ovmf && rm -rf /var/lib/apt/lists/*\n").unwrap();
        assert!(b.wait().unwrap().success(), "docker build failed");
    }
    let _ = Command::new("docker").args(["rm", "-f", &name]).stdout(Stdio::null()).stderr(Stdio::null()).status();
    let mut create = Command::new("docker");
    create.args(["create", "-i", "--name", &name, QEMU_IMAGE, program]).args(args);
    run(&mut create);
    let list = files.iter().map(|(path, inside)| (path.to_path_buf(), inside.to_string())).collect();
    CONTAINER.with(|c| *c.borrow_mut() = Some((name.clone(), list)));
    for (host, inside) in files {
        run(Command::new("docker").arg("cp").arg(host).arg(format!("{name}:{inside}")));
    }
    let mut c = Command::new("docker");
    c.args(["start", "-ai", &name]);
    c
}

fn cleanup() {
    CONTAINER.with(|c| {
        if let Some((n, _)) = c.borrow_mut().take() {
            let _ = Command::new("docker").args(["rm", "-f", &n]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
    });
}

fn qemu_command(img: &Path, homes: &[&Path], bios: bool, display: bool, serial: &str) -> Command {
    let fw = ovmf().filter(|_| have("qemu-system-x86_64"));
    let fw = fw.map_or("/usr/share/OVMF/OVMF_CODE_4M.fd".into(), |p| p.display().to_string());
    let disks = [&[img], homes].concat();
    qemu("qemu-system-x86_64", &[], &disks, |_, disks| qemu_args(bios, display, serial, &fw, disks))
}

/// QEMU for the aarch64 kernels. `platform` is virt, rpi3 or rpi4 (rpi4 needs QEMU 9+).
fn qemu_aarch64(elf: &Path, homes: &[&Path], platform: &str, serial: &str) -> Command {
    let machine: &[&str] = match platform {
        "virt" => {
            &["-M", "virt", "-cpu", "cortex-a72", "-smp", "4", "-m", "1G", "-global", "virtio-mmio.force-legacy=false"]
        }
        "rpi3" => &["-M", "raspi3b"],
        "rpi4" => &["-M", "raspi4b"],
        p => panic!("unknown platform {p}"),
    };
    let virt = platform == "virt";
    qemu("qemu-system-aarch64", &[(elf, "/kernel.elf")], if virt { homes } else { &[] }, |files, disks| {
        let mut args: Vec<String> = machine.iter().map(|s| s.to_string()).collect();
        args.extend(["-display", "none", "-serial", serial, "-no-reboot", "-kernel", &files[0]].map(String::from));
        if virt {
            args.extend(virtio("device", disks));
        }
        args
    })
}

fn qemu_riscv64(elf: &Path, homes: &[&Path], serial: &str) -> Command {
    qemu("qemu-system-riscv64", &[(elf, "/kernel.elf")], homes, |files, disks| {
        let machine = ["-M", "virt", "-bios", "none", "-m", "512M", "-global", "virtio-mmio.force-legacy=false"];
        let mut args: Vec<String> = machine.map(String::from).into();
        args.extend(["-display", "none", "-serial", serial, "-no-reboot", "-kernel", &files[0]].map(String::from));
        args.extend(virtio("device", disks));
        args
    })
}

fn kernel_i686(website: bool) -> PathBuf {
    initramfs(website);
    let dir = root().join("crates/kernel-i686");
    run(Command::new("cargo").current_dir(&dir).args(["build", "--release"]));
    dir.join("target/i686-muruos/release/muruos-i686")
}

fn qemu_i386(elf: &Path, homes: &[&Path], serial: &str) -> Command {
    qemu("qemu-system-i386", &[(elf, "/kernel.elf")], homes, |files, disks| {
        let mut args: Vec<String> =
            ["-m", "512M", "-display", "none", "-no-reboot", "-serial", serial].map(String::from).into();
        // As on the website, but the second disk is virtio.
        args.extend(network("ne2k_pci"));
        args.extend(drives(&disks[..disks.len().min(1)]));
        for disk in disks.iter().skip(1) {
            args.extend(["-drive".into(), format!("if=virtio,format=raw,file={disk}")]);
        }
        args.extend(["-kernel".into(), files[0].clone()]);
        args
    })
}

// v86 (browser PC emulator) assets, pinned. The BIOS files are not in the npm package.
const V86_NPM: &str = "0.5.494";
const V86_BIOS_REV: &str = "3d290f2fcdde31e41a70374fc87fc6ba19bc6849";

/// Assemble the static site in target/web: the page, the i686 kernel and the v86 emulator.
fn web() -> PathBuf {
    let kernel = kernel_i686(true);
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
                .args(["-fsSL", "--retry", "8", "--retry-all-errors", "-o"])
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
    match packages() {
        Some(folder) => {
            fs::create_dir_all(out.join("packages")).unwrap();
            for file in fs::read_dir(folder).unwrap().flatten() {
                fs::copy(file.path(), out.join("packages").join(file.file_name())).unwrap();
            }
        }
        None => eprintln!("The website has no packages, because {PACKAGE_KEY} isn't set."),
    }
    out
}

// --- packages: programs that `pkg` installs, on the website as files ---

/// The variable with the secret key for the list of packages, 64 hexadecimal digits. `rootfs/etc/packages` has the public one.
const PACKAGE_KEY: &str = "MURUOS_PACKAGE_KEY";

/// Programs in Rust from crates.io: the program, the crate, its version, and what it does
const CRATES: &[[&str; 4]] = &[
    ["jaq", "jaq", "3.2.0", "Finds and changes values in JSON, like jq"],
    ["rg", "ripgrep", "15.1.0", "Searches all files of a folder for a pattern"],
];

/// Programs in `packages/`: the name, the version, and what it does
const PACKAGES: &[[&str; 3]] = &[["snake", "1.0", "A game, played with the arrow keys"]];

/// `None` if there is no key to sign the list with
fn packages() -> Option<PathBuf> {
    let key = std::env::var(PACKAGE_KEY).ok().filter(|k| !k.is_empty())?;
    let digits = |i: usize| u8::from_str_radix(key.trim().get(2 * i..2 * i + 2)?, 16).ok();
    let key: Vec<u8> = (0..32).map(|i| digits(i).expect("the key has to have 64 hexadecimal digits")).collect();
    let key: [u8; 32] = key.try_into().unwrap();
    let public: String = userland::packages::public(&key).iter().map(|b| format!("{b:02x}")).collect();
    let known = fs::read_to_string(root().join("rootfs/etc/packages")).unwrap();
    assert!(known.contains(&public), "rootfs/etc/packages has to have the public key {public}");

    let mut all = Vec::new();
    let mut files = Vec::new();
    for [name, version, about] in PACKAGES {
        let folder = root().join("packages");
        let source = fs::read_to_string(folder.join(format!("{name}.muru"))).unwrap();
        let wasm = match murulang::compile(&source, &|path| fs::read(folder.join(path)).ok()) {
            Ok(program) => program.wasm,
            Err(errors) => {
                errors.iter().for_each(|e| eprintln!("{}\n", e.render(&format!("packages/{name}.muru"), &source)));
                std::process::exit(1);
            }
        };
        all.push((name, version, about, wasm));
    }
    for [name, from, version, about] in CRATES {
        let to = root().join("target/packages");
        // Without its default features, jaq needs no C compiler. ripgrep has none.
        run(Command::new("cargo")
            .current_dir(root())
            .args(["install", from, "--version", version, "--locked", "--no-default-features"])
            .args(["--target", "wasm32-wasip1", "--root"])
            .arg(&to)
            .env("CARGO_TARGET_DIR", to.join("build"))
            .env("CARGO_PROFILE_RELEASE_STRIP", "true")
            .env("CARGO_PROFILE_RELEASE_OPT_LEVEL", "s")
            .env("CARGO_PROFILE_RELEASE_LTO", "true")
            .env("CARGO_PROFILE_RELEASE_CODEGEN_UNITS", "1"));
        all.push((name, version, about, fs::read(to.join(format!("bin/{name}.wasm"))).unwrap()));
        // Some crates don't come with the text of their licence.
        let own = fs::read_to_string(root().join(format!("packages/{name}.licence.txt"))).unwrap_or_default();
        files.push((format!("{name}-{version}.licences.txt"), (own + &licences(from, version)).into_bytes()));
    }
    let all = all.into_iter().map(|(name, version, about, wasm)| userland::packages::Package {
        name: name.to_string(),
        version: version.to_string(),
        about: about.to_string(),
        wasm,
    });
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    files.extend(userland::packages::list(all.collect(), now, &key));

    let out = root().join("target/packages/site");
    let _ = fs::remove_dir_all(&out);
    fs::create_dir_all(&out).unwrap();
    for (name, data) in files {
        fs::write(out.join(name), data).unwrap();
    }
    Some(out)
}

/// The licences of a crate that is installed, and of all that it uses
fn licences(name: &str, version: &str) -> String {
    let home = std::env::var("CARGO_HOME").unwrap_or_else(|_| std::env::var("HOME").unwrap() + "/.cargo");
    let sources = fs::read_dir(Path::new(&home).join("registry/src")).unwrap().flatten();
    let manifest = sources
        .map(|e| e.path().join(format!("{name}-{version}/Cargo.toml")))
        .find(|p| p.exists())
        .expect("cargo install leaves the sources");
    let tree = Command::new("cargo")
        .current_dir(root())
        .args(["tree", "--locked", "--no-default-features", "--edges", "normal", "--target", "wasm32-wasip1"])
        .args(["--prefix", "none", "--format", "{p}\t{l}\t{r}", "--manifest-path"])
        .arg(&manifest)
        .output()
        .unwrap();
    assert!(tree.status.success(), "{}", String::from_utf8_lossy(&tree.stderr));
    let lines = String::from_utf8(tree.stdout).unwrap();
    let mut seen = std::collections::BTreeSet::new();
    let mut out = String::new();
    for line in lines.lines() {
        // Such as `memchr v2.7.6<tab>MIT OR Apache-2.0<tab>https://...`. A repeated one ends with ` (*)`.
        let mut parts = line.trim_end_matches(" (*)").split('\t');
        let mut words = parts.next().unwrap().split(' ');
        let (Some(name), Some(version)) = (words.next(), words.next()) else { continue };
        let folder = manifest.parent().unwrap().with_file_name(format!("{name}-{}", version.trim_start_matches('v')));
        if !seen.insert(folder.clone()) {
            continue;
        }
        let licence = parts.next().unwrap_or("");
        out += &format!("=== {name} {version}: {licence}, {} ===\n\n", parts.next().unwrap_or(""));
        let is_licence = |name: &str| {
            ["LICEN", "COPYING", "UNLICENSE", "NOTICE"].iter().any(|start| name.to_uppercase().starts_with(start))
        };
        let mut texts: Vec<_> = fs::read_dir(&folder).unwrap().flatten().map(|e| e.path()).collect();
        texts.retain(|p| p.is_file() && is_licence(&p.file_name().unwrap().to_string_lossy()));
        texts.sort();
        texts.iter().for_each(|p| out += &(String::from_utf8_lossy(&fs::read(p).unwrap()).into_owned() + "\n"));
    }
    out
}

fn test_boot_i686() {
    let elf = kernel_i686(false);
    drive(&|disks| qemu_i386(&elf, disks, "stdio"), "i686 multiboot", true, true);
}

fn kernel_aarch64(platform: &str) -> PathBuf {
    initramfs(false);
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

fn kernel_riscv64() -> PathBuf {
    initramfs(false);
    let dir = root().join("crates/kernel-riscv64");
    let target = "riscv64imac-unknown-none-elf";
    run(Command::new("cargo").current_dir(&dir).args(["build", "--release", "--target", target]));
    let out = root().join("target/images/muruos-riscv64.elf");
    fs::create_dir_all(out.parent().unwrap()).unwrap();
    fs::copy(dir.join("target").join(target).join("release/muruos-riscv64"), &out).unwrap();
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
    let machine = |disks: &[&Path]| qemu_aarch64(&elf, disks, platform, "stdio");
    drive(&machine, &format!("aarch64 {platform}"), platform == "virt", platform == "virt");
}

fn test_boot_riscv64() {
    let elf = kernel_riscv64();
    drive(&|disks| qemu_riscv64(&elf, disks, "stdio"), "riscv64", true, true);
}

fn test_boot(bios: bool) {
    let (uefi, bios_img) = images();
    let img = if bios { bios_img } else { uefi };
    drive(
        &|disks| qemu_command(&img, disks, bios, false, "stdio"),
        if bios { "x86_64 BIOS" } else { "x86_64 UEFI" },
        true,
        true,
    );
}

/// Boot a command that exposes the guest's serial port on stdio, type at it, and check the replies. With a disk, start it
/// again with a second one, and then with only that one, which must have the files too.
fn drive(machine: &dyn Fn(&[&Path]) -> Command, what: &str, disk: bool, net: bool) {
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
        ("sleep 1000 & jobs; kill %1; wait %1; echo status $?\r", "status 143"),
        ("ls /bin | wc -l; echo $?\r", &count),
        ("id; echo x > /etc/x; su root id\r", "uid=0(root)"),
    ];
    if net {
        steps.push(("ping -n 1 10.0.2.2; net | grep address\r", "10.0.2.15/24"));
        steps.push(("fetch 10.0.2.100/page | tr a-z A-Z\r", "FROM A WEB PAGE"));
    }
    if disk {
        steps.push(("mkdir -p a/b; echo from the disk > a/b/c; fs snapshot /home@first\r", ":~$ "));
        steps.push(("su root mush -c 'echo echo at the start > /etc/start'; cat /etc/start\r", "\necho at the start"));
        steps.push(("rm -r a; poweroff\r", "Powering off."));
    }
    let disks = ["target/test-home.img", "target/test-mirror.img"].map(|p| root().join(p));
    let [first, second] = disks.each_ref().map(|d| d.as_path());
    if disk {
        new_disk(first);
        new_disk(second);
    }
    let mut ok = talk(&mut machine(&[first][..disk as usize]), &steps);
    if ok && disk {
        keep_disks(&[first]);
        let steps = [
            ("", "It has a copy of all files now."),
            ("", "at the start"),
            ("", ":~$ "),
            ("ls; cat .snapshots/first/a/b/c | tr a-z A-Z\r", "FROM THE DISK"),
            ("fs back /home@first; cat a/b/c | rev\r", "ksid eht morf"),
            ("su root fs scrub\r", " 0 repaired, 0 damaged"),
            ("fs remove /home@first; fs encrypt /home\r", "Passphrase: "),
            ("kia ora\r", "Passphrase again: "),
            ("kia ora\r", ":~$ "),
            ("poweroff\r", "Powering off."),
        ];
        ok = talk(&mut machine(&[first, second]), &steps);
    }
    if ok && disk {
        keep_disks(&[first, second]);
        let steps = [
            ("", "Passphrase for /home: "),
            ("kia ora\r", ":~$ "),
            ("cat a/b/c | tr a-z A-Z; ls\r", "FROM THE DISK"),
            ("su root fs scrub\r", " 0 repaired, 0 damaged"),
            ("poweroff\r", "Powering off."),
        ];
        ok = talk(&mut machine(&[second]), &steps);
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
        Some("initramfs") => println!("{}", initramfs(false).display()),
        Some("kernel") => println!("{}", kernel().display()),
        Some("image") => {
            let (u, b) = images();
            println!("{}\n{}", u.display(), b.display());
        }
        Some("run") => {
            let (u, b) = images();
            let home = home_disk();
            run(&mut qemu_command(if bios { &b } else { &u }, &[&home], bios, true, "stdio"));
            keep_disks(&[&home]);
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
        Some("packages") => match packages() {
            Some(folder) => println!("{}", folder.display()),
            None => {
                eprintln!("{PACKAGE_KEY} has to be the secret key.");
                std::process::exit(1);
            }
        },
        Some("web") => println!("{}", web().display()),
        Some("kernel-aarch64") => println!("{}", kernel_aarch64(&platform).display()),
        Some("pi-image") => println!("{}", pi_image(&platform).display()),
        Some("run-aarch64") => {
            let home = home_disk();
            run(&mut qemu_aarch64(&kernel_aarch64(&platform), &[&home], &platform, "stdio"));
            keep_disks(&[&home]);
            cleanup();
        }
        Some("test-boot-aarch64") => test_boot_aarch64(&platform),
        Some("kernel-riscv64") => println!("{}", kernel_riscv64().display()),
        Some("run-riscv64") => {
            let home = home_disk();
            run(&mut qemu_riscv64(&kernel_riscv64(), &[&home], "stdio"));
            keep_disks(&[&home]);
            cleanup();
        }
        Some("test-boot-riscv64") => test_boot_riscv64(),
        _ => {
            eprintln!("usage: cargo xtask <userland|initramfs|kernel|image|run|test-boot> [--bios]\n       cargo xtask <kernel-aarch64|pi-image|run-aarch64|test-boot-aarch64> [--platform virt|rpi3|rpi4]\n       cargo xtask <kernel-riscv64|run-riscv64|test-boot-riscv64>\n       cargo xtask <test-boot-i686|web|packages>\n       cargo xtask disk FILE");
            std::process::exit(2);
        }
    }
}
