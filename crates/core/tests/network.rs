//! Runs MuruOS on several computers at once, which are connected to each other, or one that connects to itself.

mod common;

use muru_core::engine::Engine;
use muru_core::files::Files;
use muru_core::host::Host;
use muru_core::net::{Card, Net, Settings};
use muru_core::process::Kernel;
use muru_core::users::ROOT;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output as Ended, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use userland::packages::{list, public, Package};

/// A cable to one other computer. It loses one of so many frames, if that isn't 0.
struct Cable {
    address: u8,
    from: Receiver<Vec<u8>>,
    to: Sender<Vec<u8>>,
    loses: usize,
    sent: usize,
    /// The start of a connection, which a slow computer sends again although the other one has it
    again: Vec<(usize, Vec<u8>)>,
}

impl Card for Cable {
    fn address(&self) -> [u8; 6] {
        [2, 0, 0, 0, 0, self.address]
    }
    fn receive(&mut self, frame: &mut Vec<u8>) -> bool {
        self.from.try_recv().map(|f| *frame = f).is_ok()
    }
    fn send(&mut self, frame: &[u8]) {
        self.sent += 1;
        if frame.get(47) == Some(&2) && frame[23] == 6 {
            self.again.push((self.sent + 3, frame.to_vec()));
        }
        if let Some(i) = self.again.iter().position(|a| a.0 == self.sent) {
            let _ = self.to.send(self.again.remove(i).1);
        }
        if self.loses == 0 || !self.sent.is_multiple_of(self.loses) {
            let _ = self.to.send(frame.to_vec());
        }
    }
}

fn cable(loses: usize) -> [Cable; 2] {
    let ((to_b, from_a), (to_a, from_b)) = (channel(), channel());
    [(1, from_b, to_b), (2, from_a, to_a)].map(|(address, from, to)| Cable {
        address,
        from,
        to,
        loses,
        sent: 0,
        again: Vec::new(),
    })
}

type Output = Arc<Mutex<Vec<u8>>>;

struct TestHost {
    out: Output,
    start: Instant,
    card: Option<Cable>,
    /// Then it types Ctrl-D.
    end: Arc<AtomicBool>,
}

impl Host for TestHost {
    fn engine(&mut self) -> Box<dyn Engine> {
        common::engine()
    }
    fn console_write(&mut self, data: &[u8]) {
        self.out.lock().unwrap().extend_from_slice(data);
    }
    fn console_poll(&mut self) -> Option<u8> {
        self.end.swap(false, Relaxed).then_some(4)
    }
    fn monotonic_ns(&mut self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }
    fn realtime_ns(&mut self) -> u64 {
        1_800_000_000_000_000_000
    }
    fn idle(&mut self) {
        let text = String::from_utf8_lossy(&self.out.lock().unwrap()).into_owned();
        assert!(self.start.elapsed() < Duration::from_secs(120), "it takes too long: {text}");
        thread::sleep(Duration::from_micros(200));
    }
    fn card(&mut self) -> Option<Box<dyn Card>> {
        self.card.take().map(|c| Box::new(c) as _)
    }
    fn shutdown(&mut self) -> ! {
        panic!("shutdown")
    }
}

/// The files that all of the computers have
fn image() -> &'static [u8] {
    static IMAGE: OnceLock<Vec<u8>> = OnceLock::new();
    IMAGE.get_or_init(|| {
        let mut image = Vec::new();
        for (name, wasm) in userland::programs().unwrap_or_else(|e| panic!("{e}")) {
            userland::paths_of(&name).iter().for_each(|path| pack(&mut image, path, &wasm));
        }
        let here = Path::new(env!("CARGO_MANIFEST_DIR"));
        for file in std::fs::read_dir(here.join("../../userland/lib")).unwrap().flatten() {
            let name = file.file_name().into_string().unwrap();
            pack(&mut image, &format!("usr/src/lib/{name}"), &std::fs::read(file.path()).unwrap());
        }
        for name in ["ca.pem", "p256.pem", "p256.key"] {
            let folder = if name == "ca.pem" { "etc/certificates" } else { "etc/keys" };
            let data = std::fs::read(here.join("../crypto/tests/keys").join(name)).unwrap();
            pack(&mut image, &format!("{folder}/{name}"), &data);
        }
        pack(
            &mut image,
            "etc/hosts",
            b"# The computers of the test\n10.0.0.1 one muru.test\n10.0.0.2 two\nfd00::1 one6\n",
        );
        pack(&mut image, "etc/users", b"root:0:/\nmuru:1000:/home\n");
        pack(&mut image, "home/echo.muru", &std::fs::read(here.join("tests/network/echo.muru")).unwrap());
        pack(&mut image, "home/serve.muru", &std::fs::read(here.join("tests/network/serve.muru")).unwrap());
        pack(&mut image, "bin/serve-rust", &rust_server(here));
        packages(&mut image);
        image
    })
}

/// Folders with packages: a list, a newer one, and some with something wrong
fn packages(image: &mut Vec<u8>) {
    let program = |text: &str| {
        let source = format!("import std/io\nmain! = io.print!(\"{text}\\n\")\n");
        murulang::compile(&source, &|_| None).ok().unwrap().wasm
    };
    let (old, new) = (program("Kia ora"), program("Kia ora koutou"));
    let package = |version, wasm: &[u8]| Package {
        name: "greet".into(),
        version,
        about: "Says hello".into(),
        files: vec![("bin/greet".into(), wasm.to_vec())],
    };
    // Another list of files, for a package that has more than one and then others
    let several = |version: &str, files: &[(&str, &str)]| Package {
        name: "tools".into(),
        version: version.into(),
        about: "Two programs".into(),
        files: files.iter().map(|(path, text)| (path.to_string(), program(text))).collect(),
    };
    let key = [7; 32];
    let mut add = |folder: &str, files: Vec<(String, Vec<u8>)>| {
        files.iter().for_each(|(name, data)| pack(image, &format!("srv/{folder}/{name}"), data));
    };
    add("one", list(vec![package("1.0".into(), &old)], 100, &key));
    add("two", list(vec![package("1.1".into(), &new)], 200, &key));
    add("other-key", list(vec![package("1.2".into(), &old)], 300, &[8; 32]));
    let mut changed = list(vec![package("1.3".into(), &old)], 400, &key);
    changed.iter_mut().filter(|f| f.0.ends_with(".tar")).for_each(|f| f.1[600] ^= 1);
    add("changed", changed);
    let mut longer = list(vec![package("1.4".into(), &old)], 500, &key);
    longer.iter_mut().filter(|f| f.0.ends_with(".tar")).for_each(|f| f.1.push(0));
    add("longer", longer);
    let shell = Package {
        name: "ls".into(),
        version: "1".into(),
        about: String::new(),
        files: vec![("bin/ls".into(), old.clone())],
    };
    add("shell", list(vec![shell], 600, &key));
    add("several", list(vec![several("1", &[("bin/a", "a"), ("bin/b", "b"), ("src/a/c/d", "d")])], 700, &key));
    add("fewer", list(vec![several("2", &[("bin/a", "new a"), ("bin/e", "e")])], 800, &key));
    add("outside", list(vec![several("3", &[("bin/a", "a"), ("bin/../../bin/ls", "no")])], 900, &key));
    // It would replace a file of the package `greet`.
    add("taken", list(vec![several("4", &[("bin/greet", "no")])], 1000, &key));
}

fn rust_server(here: &Path) -> Vec<u8> {
    let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join("serve.wasm");
    let done = Command::new("rustc")
        .args(["--edition", "2024", "--target", "wasm32-wasip1", "-O", "-o"])
        .args([&out, &here.join("tests/network/serve.rs")])
        .status();
    assert!(done.unwrap().success());
    std::fs::read(out).unwrap()
}

fn pack(image: &mut Vec<u8>, name: &str, data: &[u8]) {
    let mut head = [0; 512];
    head[..name.len()].copy_from_slice(name.as_bytes());
    head[124..135].copy_from_slice(format!("{:011o}", data.len()).as_bytes());
    head[156] = b'0';
    image.extend(head);
    image.extend(data);
    image.resize(image.len().next_multiple_of(512), 0);
}

/// Runs a script on a computer until it ends. Gives what it printed, and the files.
fn computer(cable: Option<Cable>, out: Output, end: Arc<AtomicBool>, script: &str) -> (String, Files) {
    let mut image = image().to_vec();
    if let Some(cable) = &cable {
        pack(
            &mut image,
            "etc/network",
            format!("address 10.0.0.{0}/24\naddress fd00::{0}/64\n", cable.address).as_bytes(),
        );
    }
    let host = TestHost { out: out.clone(), start: Instant::now(), card: cable, end };
    let mut kernel = Kernel::new(&image, Box::new(host));
    let id = kernel.start(&["/bin/mush", "-c", script], ROOT).unwrap();
    kernel.finish(id);
    let text = String::from_utf8(out.lock().unwrap().clone()).unwrap();
    (text, kernel.into_files())
}

/// Starts a server on one computer, and once it is ready a script on another one. The first one runs until both are done.
fn two(loses: usize, server: &str, client: &str) -> (String, String, Files) {
    let [one, two] = cable(loses);
    let (out, end) = (Output::default(), Arc::new(AtomicBool::new(false)));
    let server = format!("{server}; cat");
    thread::scope(|s| {
        let running = s.spawn({
            let (out, end) = (out.clone(), end.clone());
            move || computer(Some(one), out, end, &server).0
        });
        while !running.is_finished() && !String::from_utf8_lossy(&out.lock().unwrap()).contains("ready\n") {
            thread::sleep(Duration::from_millis(1));
        }
        // If its last frame is lost, it has to be there to send it again. The server would wait for minutes.
        let client = if loses > 0 { format!("{client}; sleep 3") } else { client.into() };
        let (text, files) = computer(Some(two), Output::default(), Arc::default(), &client);
        end.store(true, Relaxed);
        (running.join().unwrap(), text, files)
    })
}

fn numbers(n: usize) -> String {
    (1..=n).map(|i| format!("{i}\n")).collect()
}

const BUILD: &str = "muru build serve.muru > /dev/null; seq 100000 > big; ";

#[test]
fn files_come_from_another_computer() {
    let server = format!("{BUILD}./serve.wasm 80 3 big");
    let client = "fetch -o a one/big; fetch http://10.0.0.1/ | tail -1; fetch muru.test | wc -l; fetch one:81; echo $?";
    let (o, text, mut files) = two(0, &server, client);
    assert_eq!(o, "ready\n");
    assert_eq!(text, "100000\n 100000\nfetch: one: The connection was refused\n1\n");
    assert!(files.read_all("/home/a").unwrap() == numbers(100000).as_bytes());
}

#[test]
fn encrypted_files_come_from_another_computer() {
    // One of 40 frames is lost each way.
    let server = format!("{BUILD}./serve.wasm 443 3 big /etc/keys/p256.pem /etc/keys/p256.key");
    let client =
        "fetch -o a https://muru.test/big; fetch https://one; rm /etc/certificates/ca.pem; fetch https://muru.test";
    let (o, text, mut files) = two(40, &server, client);
    println!("{o}\n{text}");
    assert!(files.read_all("/home/a").unwrap() == numbers(100000).as_bytes());
    let problems: Vec<&str> = text.lines().collect();
    assert_eq!(problems.len(), 2, "{text}");
    assert!(problems[0].starts_with("fetch: one: ") && problems[1].starts_with("fetch: muru.test: "), "{text}");
}

#[test]
fn over_ipv6() {
    let server = format!("{BUILD}./serve.wasm 80 3 big");
    let client = "fetch one6/big | tail -1; fetch http://[fd00::1]:80/ | wc -l; fetch '[fe80::ff:fe00:1]' | head -1; \
                  fetch one6:81; net one6; net | grep address";
    let (_, text, _) = two(30, &server, client);
    let expected = "100000\n 100000\n1\nfetch: one6: The connection was refused\nfd00::1\naddress     ::1/128\n\
                    address     fe80::ff:fe00:2/64\naddress     fd00::2/64\naddress     10.0.0.2/24\naddress     127.0.0.1/8\n";
    assert_eq!(text, expected);
}

#[test]
fn computers_answer() {
    let client = "ping -n 1 one | tr 0-9 n; ping -n 1 one6 | cut -c1-9; ping -n 1 ::1 | cut -c1-5; ping -n 1 localhost | cut -c1-9; \
                  ping -n 1 10.0.0.9; echo $?; ping -n 1 fd00::9";
    let (_, text, _) = two(0, "echo ready", client);
    let (first, rest) = text.split_once('\n').unwrap();
    assert!(first.starts_with("nn.n.n.n: n") && first.ends_with(".nnn ms"), "{text}");
    let expected =
        "fd00::1: \n::1: \n127.0.0.1\nping: 10.0.0.9: There was no answer\n1\nping: fd00::9: There was no answer\n";
    assert_eq!(rest, expected);
}

#[test]
fn datagrams() {
    let server = "muru build echo.muru > /dev/null; ./echo.wasm 53 3";
    let client =
        "muru build echo.muru > /dev/null; for a in 10.0.0.1 fd00::1; do ./echo.wasm \"$a 53\" kia-ora; done; \
                  ./echo.wasm '10.0.0.1 53' $(seq 100 | tr '\\n' -); ./echo.wasm 'one 53' x; \
                  ./echo.wasm 53 1 & sleep 0.1; ./echo.wasm 53 1; ./echo.wasm '127.0.0.1 53' self; wait";
    let (_, text, _) = two(0, server, client);
    let long: String = (1..=100).map(|n| format!("{n}-")).collect();
    let expected = format!(
        "10.0.0.1 53: KIA-ORA\nfd00::1 53: KIA-ORA\n10.0.0.1 53: {}\nInvalid argument\nready\nAnother program has this port\n127.0.0.1 53: SELF\n",
        long.to_uppercase()
    );
    assert_eq!(text, expected);
}

#[test]
fn a_rust_program_is_a_server() {
    let (o, text, _) = two(0, "serve-rust 8080 2", "fetch one:8080/a/b; fetch http://one:8080");
    assert_eq!((o.as_str(), text.as_str()), ("ready\n", "Rust has /a/b\nRust has /\n"));
}

#[test]
fn a_computer_connects_to_itself() {
    let client = "head -1; fetch localhost | tail -1; fetch 127.0.0.1/x | wc -l";
    let script = format!("{BUILD} echo '{client}' > client; ./serve.wasm 80 2 big | mush client");
    let (text, _) = computer(None, Output::default(), Arc::default(), &script);
    assert_eq!(text, "ready\n100000\n 100000\n");
}

#[test]
fn packages_are_installed() {
    let server = "for f in one two other-key changed longer shell several fewer outside taken; do echo files /$f /srv/$f >> s; done; \
                  echo listen 80 >> s; web s & echo ready";
    // `use` makes an address the one that packages come from. The first one stands for all of them, as after a change on
    // the server.
    let client = "use() { echo one/$1 KEY > /etc/packages; }; try() { use $1; pkg install greet; echo $?; greet; }; \
                  use one; pkg; pkg install greet nothing; echo $?; greet; pkg; cut -f 1-3 /var/packages/installed > i; cat i > /var/packages/installed; pkg install greet; \
                  use two; pkg; pkg upgrade; greet; try other-key; try changed; try longer; \
                  use shell; pkg install ls; ls /usr/bin; \
                  use several; pkg install tools; ls /usr/bin; ls /usr/src/a/c; b; use fewer; pkg upgrade; ls /usr/bin; a; \
                  use outside; pkg upgrade; use taken; pkg upgrade; pkg; a; ls /usr/src; pkg remove tools; ls /usr/bin; \
                  echo one/one 1 > /var/packages/dates; use one; pkg > /dev/null; cat /var/packages/dates; \
                  echo one/one 101 > /var/packages/dates; pkg install greet; \
                  pkg remove greet; echo $?; ls /usr/bin; pkg remove greet; \
echo one/one KEY > /etc/packages; rm /var/packages/dates; su muru pkg install greet; su muru pkg";
    let key: String = public(&[7; 32]).iter().map(|b| format!("{b:02x}")).collect();
    let (_, text, _) = two(0, server, &client.replace("KEY", &key));
    let expected = "\
greet  1.0    3.5K  Says hello
greet 1.0 is installed now
pkg: nothing: It isn't in a list that can be used. `pkg` shows them
1
Kia ora
greet  1.0    3.5K  Says hello (installed)
greet 1.0 is installed
greet  1.1    3.5K  Says hello (1.0 is installed)
greet 1.1 is installed now
Kia ora koutou
pkg: one/other-key: The list isn't signed with the key in /etc/packages
pkg: greet: It isn't in a list that can be used. `pkg` shows them
1
Kia ora koutou
pkg: greet: What the server sent isn't the program in the signed list
1
Kia ora koutou
pkg: greet: one/longer/greet-1.4-35c1923e.tar: The file is too large
1
Kia ora koutou
pkg: ls: MuruOS has a program with the name ls
edit  env  greet  muru  sftp  snake  sshd  web
tools 1 is installed now
a  b  edit  env  greet  muru  sftp  snake  sshd  web
d
b
tools 2 is installed now
a  e  edit  env  greet  muru  sftp  snake  sshd  web
new a
pkg: tools: The archive isn't one that pkg can read
pkg: tools: /usr/bin/greet is there already, and isn't from this package
tools  4    3.5K  Two programs (2 is installed)
new a
lib/
edit  env  greet  muru  sftp  snake  sshd  web
one/one 100
pkg: one/one: The list is older than the last one from there
pkg: greet: It isn't in a list that can be used. `pkg` shows them
0
edit  env  muru  sftp  snake  sshd  web
pkg: greet: It isn't installed
pkg: Only root can do this. `su` starts a shell of root
greet  1.0    3.5K  Says hello
";
    assert_eq!(text, expected);
}

// --- logging in -----------------------------------------------------------

/// Both ends of a connection, and what still has to go to the far and to the near one
type Carried = (TcpStream, Arc<muru_core::net::Connection>, Vec<u8>, Vec<u8>);

/// Connects a computer at the other end of the cable with the one that runs the test: `inwards` are listeners here and the
/// port there that each leads to, `outwards` a port of 10.0.0.2 and the server here that it leads to.
fn bridge(cable: Cable, inwards: Vec<(TcpListener, u16)>, outwards: Vec<(u16, SocketAddr)>, end: &AtomicBool) {
    let start = Instant::now();
    let mut net = Net::new(Some(Box::new(cable)), Settings::read("address 10.0.0.2/24"), 1);
    let mut open: Vec<Carried> = Vec::new();
    inwards.iter().for_each(|(l, _)| l.set_nonblocking(true).unwrap());
    let doors: Vec<_> = outwards.iter().map(|(port, server)| (net.listen(*port).unwrap(), server)).collect();
    while !end.load(Relaxed) {
        let now = start.elapsed().as_nanos() as u64;
        net.poll(now);
        for (listener, port) in &inwards {
            if let Ok((stream, _)) = listener.accept() {
                stream.set_nonblocking(true).unwrap();
                open.push((stream, net.connect("10.0.0.1".into(), *port, now), Vec::new(), Vec::new()));
            }
        }
        for (door, server) in &doors {
            if let Some(Ok(far)) = net.accept(door) {
                let stream = TcpStream::connect(server).unwrap();
                stream.set_nonblocking(true).unwrap();
                open.push((stream, far, Vec::new(), Vec::new()));
            }
        }
        open.retain_mut(|(stream, far, to_far, to_near)| {
            let Some(result) = net.connected(far) else { return true };
            let mut data = [0; 4096];
            let mut goes_on = result.is_ok();
            if to_far.is_empty() {
                match stream.read(&mut data) {
                    Ok(0) => goes_on = false,
                    Ok(n) => to_far.extend(&data[..n]),
                    Err(_) => {}
                }
            }
            if let Some(Ok(n)) = net.write(far, to_far) {
                to_far.drain(..n);
            }
            if to_near.is_empty() {
                match net.read(far, &mut data) {
                    Some(Ok(n)) if n > 0 => to_near.extend(&data[..n]),
                    Some(_) => goes_on = false,
                    None => {}
                }
            }
            if let Ok(n) = stream.write(to_near) {
                to_near.drain(..n);
            }
            goes_on
        });
        thread::sleep(Duration::from_micros(100));
    }
}

/// Ends the server and the bridge also if the test fails.
struct AtTheEnd<'a>(&'a AtomicBool, &'a AtomicBool);

impl Drop for AtTheEnd<'_> {
    fn drop(&mut self) {
        self.0.store(true, Relaxed);
        self.1.store(true, Relaxed);
    }
}

struct Client {
    folder: PathBuf,
    port: u16,
}

impl Client {
    /// `ssh` or `scp`. Without a password it uses its key.
    fn program(&self, name: &str, password: Option<&str>) -> Command {
        let answers = self.folder.join(format!("answer-{}", password.unwrap_or("").replace(' ', "-")));
        std::fs::write(&answers, format!("#!/bin/sh\necho '{}'\n", password.unwrap_or(""))).unwrap();
        std::fs::set_permissions(&answers, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut program = Command::new(name);
        program
            .args(["-F", "none", "-o", "StrictHostKeyChecking=no", "-o", "LogLevel=ERROR"])
            .args(["-o", "UserKnownHostsFile=/dev/null", "-o", "IdentityAgent=none", "-o", "NumberOfPasswordPrompts=1"])
            .args([
                "-o",
                if password.is_some() { "PubkeyAuthentication=no" } else { "PasswordAuthentication=no" },
                "-i",
            ])
            .arg(self.folder.join("key"))
            .env("SSH_ASKPASS", answers)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        program
    }

    fn command(&self, password: Option<&str>, args: &[&str]) -> Command {
        let mut ssh = self.program("ssh", password);
        ssh.args(["-p", &self.port.to_string()]).args(args);
        ssh
    }

    fn run(&self, password: Option<&str>, args: &[&str], input: &[u8]) -> Ended {
        let mut child = self.command(password, args).spawn().unwrap();
        let mut to = child.stdin.take().unwrap();
        thread::scope(|s| {
            s.spawn(move || drop(to.write_all(input)));
            child.wait_with_output().unwrap()
        })
    }

    fn says(&self, command: &str) -> String {
        let out = self.run(None, &["muru@127.0.0.1", command], b"");
        String::from_utf8(out.stdout).unwrap() + &String::from_utf8_lossy(&out.stderr)
    }
}

/// Types something, and waits until the terminal shows an answer.
fn type_at(child: &mut Child, keys: &str, answer: &str) {
    child.stdin.as_mut().unwrap().write_all(keys.as_bytes()).unwrap();
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains(answer) {
        let mut byte = [0];
        let n = child.stdout.as_mut().unwrap().read(&mut byte).unwrap();
        assert!(n > 0, "{answer:?} is missing in {:?}", String::from_utf8_lossy(&seen));
        seen.push(byte[0]);
    }
}

#[test]
fn users_log_in_from_another_computer() {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join("login");
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let made =
        Command::new("ssh-keygen").args(["-q", "-N", "", "-t", "ed25519", "-f"]).arg(folder.join("key")).status();
    assert!(made.unwrap().success());
    let public = std::fs::read_to_string(folder.join("key.pub")).unwrap();

    let [one, two] = cable(0);
    let (out, end) = (Output::default(), Arc::new(AtomicBool::new(false)));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = Client { folder, port: listener.local_addr().unwrap().port() };
    let server = format!(
        "mkdir /home/.ssh; echo '{}' > /home/.ssh/authorized_keys; user add mere 2> /dev/null; \
         printf 'kia ora\\nkia ora\\n' | passwd mere 2> /dev/null; sshd & sleep 0.5; sshd -k; echo ready; cat",
        public.trim()
    );
    thread::scope(|s| {
        let running = s.spawn({
            let (out, end) = (out.clone(), end.clone());
            move || computer(Some(one), out, end, &server).0
        });
        let over = AtomicBool::new(false);
        let over = Box::leak(Box::new(over));
        s.spawn(|| bridge(two, vec![(listener, 22)], Vec::new(), over));
        let at_the_end = AtTheEnd(&end, over);
        while !running.is_finished() && !String::from_utf8_lossy(&out.lock().unwrap()).contains("ready\n") {
            thread::sleep(Duration::from_millis(1));
        }

        // A command: its input, output, errors and status
        let done = client.run(None, &["muru@127.0.0.1", "whoami; pwd; wc -c; echo oh >&2; exit 3"], &[b'x'; 700_000]);
        let text = String::from_utf8_lossy(&done.stdout);
        assert_eq!((done.status.code(), &*text, &done.stderr[..]), (Some(3), "muru\n/home\n 700000\n", &b"oh\n"[..]));
        assert!(client.says("seq 100000") == numbers(100000));

        // Who gets in, and who doesn't
        let done = client.run(Some("kia ora"), &["mere@127.0.0.1", "id"], b"");
        assert!(String::from_utf8_lossy(&done.stdout).starts_with("uid=1001(mere)"), "{done:?}");
        for (user, password) in [("mere", "wrong"), ("muru", ""), ("root", ""), ("nobody", "x")] {
            let done = client.run(Some(password), &[&format!("{user}@127.0.0.1"), "id"], b"");
            assert_eq!((done.status.code(), &done.stdout[..]), (Some(255), &b""[..]), "{user}");
        }
        let done = client.run(None, &["mere@127.0.0.1", "id"], b"");
        assert_eq!(done.status.code(), Some(255));

        // Files in both directions
        let port = client.port.to_string();
        let local = client.folder.join("files");
        std::fs::create_dir_all(local.join("sub")).unwrap();
        let data: Vec<u8> = (0..300_000u32).map(|i| (i.wrapping_mul(i) >> 9) as u8).collect();
        std::fs::write(local.join("sub/data"), &data).unwrap();
        std::fs::write(local.join("a b.txt"), "kia ora\n").unwrap();
        let copy = |from: &str, to: &str| {
            let done = client.program("scp", None).args(["-P", &port, "-r", "-p", from, to]).output().unwrap();
            assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
        };
        copy(local.to_str().unwrap(), "muru@127.0.0.1:copy");
        assert_eq!(
            client.says("cat 'copy/a b.txt'; wc -c < copy/sub/data; ls copy"),
            "kia ora\n 300000\na b.txt\nsub/\n"
        );
        let back = client.folder.join("back");
        copy("muru@127.0.0.1:/home/copy", back.to_str().unwrap());
        assert!(std::fs::read(back.join("sub/data")).unwrap() == data);
        let time =
            |p: PathBuf| p.metadata().unwrap().modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap();
        assert_eq!(time(back.join("a b.txt")).as_secs(), time(local.join("a b.txt")).as_secs());

        // A terminal: ctrl-C and ctrl-Z are for what runs there, and the end of the connection ends it.
        let mut shell = client.command(None, &["-tt", "muru@127.0.0.1"]).spawn().unwrap();
        type_at(&mut shell, "", "$ ");
        type_at(&mut shell, "echo $COLUMNS $TERM | rev\r", "08");
        type_at(&mut shell, "sleep 1000\r", "sleep 1000\r\n");
        type_at(&mut shell, "\x03", "^C");
        type_at(&mut shell, "cat\r", "cat\r\n");
        type_at(&mut shell, "xyz\r", "xyz\r\nxyz\r\n");
        type_at(&mut shell, "\x1a", "Stopped     cat\r\n");
        type_at(&mut shell, "fg\r", "cat\r\n");
        type_at(&mut shell, "abc\r", "abc\r\nabc\r\n");
        shell.kill().unwrap();
        shell.wait().unwrap();
        thread::sleep(Duration::from_millis(300));
        // Only the program that looks after this connection is left.
        let left = client.says("ps");
        let count = |end: &str| left.lines().filter(|l| l.contains(" muru ") && l.ends_with(end)).count();
        assert_eq!((count("  cat"), count(" --guest")), (0, 1), "{left}");
        let mut shell = client.command(None, &["-tt", "muru@127.0.0.1"]).spawn().unwrap();
        type_at(&mut shell, "exit 4\r", "exit 4");
        assert_eq!(shell.wait().unwrap().code(), Some(4));
        drop(at_the_end);
        let text = running.join().unwrap();
        assert!(text.contains("ssh-ed25519 AAAA") && text.contains("SHA256:"), "{text}");
    });
}

// --- the web server -------------------------------------------------------

/// A server that `web` passes requests on to. What it does depends on the path.
fn other_server(mut stream: TcpStream, asked: &Mutex<usize>, commands: &Mutex<Vec<String>>) {
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).unwrap_or(0) == 0 {
            return;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let path = head.split(' ').nth(1).unwrap().to_string();
    let plain =
        |more: &str, text: &str| format!("HTTP/1.1 200 OK\r\n{more}Content-Length: {}\r\n\r\n{text}", text.len());
    let answer = match path.as_str() {
        "/command" => plain("", &commands.lock().unwrap().pop().unwrap_or_default()),
        "/api/head" => plain("Keep-Alive: 5\r\nX-Own: yes\r\n", &head),
        "/api/count" | "/api/private" => {
            *asked.lock().unwrap() += 1;
            let how = if path == "/api/count" { "max-age=60" } else { "private" };
            plain(&format!("Cache-Control: {how}\r\n"), &format!("{}", asked.lock().unwrap()))
        }
        "/api/size" => {
            if head.contains("Expect: 100-continue") || head.contains("expect: 100-continue") {
                stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
            }
            let length = head.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length: ")?.parse().ok());
            let mut data = Vec::new();
            match length {
                Some(n) => std::io::copy(&mut (&mut stream).take(n), &mut data).unwrap(),
                None => {
                    while !data.ends_with(b"0\r\n\r\n") {
                        assert!(stream.read(&mut byte).unwrap() > 0);
                        data.push(byte[0]);
                    }
                    data.len() as u64
                }
            };
            plain("", &format!("{} {}", if length.is_some() { "length" } else { "chunks" }, data.len()))
        }
        "/api/chunks" => {
            stream.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5;x=1\r\nkia o\r\n").unwrap();
            thread::sleep(Duration::from_millis(50));
            "2\r\nra\r\n0\r\nX-Sum: 7\r\n\r\n".into()
        }
        "/api/end" => format!("HTTP/1.0 200 OK\r\n\r\n{}", "e".repeat(200_000)),
        "/api/short" => "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc".into(),
        "/api/broken" => "what?\r\n\r\n".into(),
        "/api/socket" => {
            stream
                .write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: test\r\nConnection: Upgrade\r\n\r\n")
                .unwrap();
            let mut data = [0; 100];
            while let Ok(n @ 1..) = stream.read(&mut data) {
                stream.write_all(&data[..n].to_ascii_uppercase()).unwrap();
            }
            return;
        }
        _ => return,
    };
    let _ = stream.write_all(answer.as_bytes());
}

/// Sends bytes as they are, and gives all that comes until the connection ends.
fn raw(port: u16, text: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    stream.write_all(text.as_bytes()).unwrap();
    let mut out = Vec::new();
    let _ = stream.read_to_end(&mut out);
    String::from_utf8_lossy(&out).into_owned()
}

const WEB: &str = "listen 80
listen 443 /etc/keys/p256.pem /etc/keys/p256.key
metrics 9100

files / /home/site
proxy /api two:9000
redirect /old https://example.com/new

site pool.test
proxy / 127.0.0.1:81 127.0.0.1:82 127.0.0.1:83
health /healthy

site gone.test   # Nothing has this port.
proxy / 127.0.0.1:99

site both.test
proxy / 127.0.0.1:99 two:9000
cache 60
";

#[test]
fn a_web_server() {
    let [one, two] = cable(0);
    let (out, end) = (Output::default(), Arc::new(AtomicBool::new(false)));
    let listen = || TcpListener::bind("127.0.0.1:0").unwrap();
    let port = |l: &TcpListener| l.local_addr().unwrap().port();
    let (plain, secure, metrics, other) = (listen(), listen(), listen(), listen());
    let (http, https, numbers_at, behind) = (port(&plain), port(&secure), port(&metrics), other.local_addr().unwrap());
    let small: String = [81, 82].map(|p| {
        format!("mkdir s{p}; echo {p} > s{p}/index.html; echo ok > s{p}/healthy; printf 'listen {p}\nfiles / /home/s{p}\n' > {p}.conf; web {p}.conf > /dev/null & ")
    }).concat();
    let server = format!(
        "cd /home; mkdir site site/docs site/.well-known; echo '<p>hi' > site/index.html; echo docs > site/docs/index.html; \
         echo secret > site/.env; echo known > site/.well-known/x; seq 100000 > site/big.txt; echo zip > site/index.html.gz; \
         echo space > 'site/a b.txt'; {small} \
         echo '{WEB}' > /etc/web; web -t; web > log & echo $! > pid; echo ready; \
         while true; do fetch two:9000/command > c; mush c; sleep 0.05; done & cat"
    );
    let (asked, commands) = (Mutex::new(0), Mutex::new(Vec::new()));
    let (asked, commands) = (&asked, &commands);
    thread::scope(|s| {
        let running = s.spawn({
            let (out, end) = (out.clone(), end.clone());
            move || computer(Some(one), out, end, &server).0
        });
        let over: &AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
        s.spawn(move || bridge(two, vec![(plain, 80), (secure, 443), (metrics, 9100)], vec![(9000, behind)], over));
        s.spawn(move || {
            other.set_nonblocking(true).unwrap();
            while !over.load(Relaxed) {
                match other.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        s.spawn(move || other_server(stream, asked, commands));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(1)),
                }
            }
        });
        let _at_the_end = AtTheEnd(&end, over);
        let shows = |text: &str| {
            let start = Instant::now();
            while !String::from_utf8_lossy(&out.lock().unwrap()).contains(text) {
                let seen = || String::from_utf8_lossy(&out.lock().unwrap()).into_owned();
                assert!(!running.is_finished() && start.elapsed().as_secs() < 60, "{text:?} isn't in {:?}", seen());
                thread::sleep(Duration::from_millis(1));
            }
        };
        let told = |command: &str| {
            commands.lock().unwrap().push(format!("{command}; echo did {}", command.len()));
            shows(&format!("did {}\n", command.len()));
        };
        let curl = |args: &[&str]| {
            let args = args.iter().map(|a| {
                a.replace("HTTPS", &format!("https://muru.test:{https}"))
                    .replace("HTTP", &format!("http://muru.test:{http}"))
            });
            let done = Command::new("curl")
                .args(["-sS", "-m", "30", "--noproxy", "*", "--connect-to", "::127.0.0.1:"])
                .args(["--cacert", concat!(env!("CARGO_MANIFEST_DIR"), "/../crypto/tests/keys/ca.pem")])
                .args(args)
                .output()
                .unwrap();
            String::from_utf8_lossy(&done.stdout).into_owned() + &String::from_utf8_lossy(&done.stderr)
        };
        shows("ready\n");
        shows("/etc/web is valid\n");

        // Files
        assert_eq!(curl(&["--retry", "9", "--retry-connrefused", "HTTP/"]), "<p>hi\n");
        assert!(curl(&["HTTP/big.txt"]) == numbers(100000));
        assert!(curl(&["HTTPS/big.txt"]) == numbers(100000));
        assert_eq!(curl(&["HTTP/docs/", "HTTP/a%20b.txt", "HTTP/.well-known/x"]), "docs\nspace\nknown\n");
        assert_eq!(curl(&["-r", "6-9", "HTTP/big.txt"]), "4\n5\n");
        assert_eq!(curl(&["-r", "-3", "HTTP/big.txt"]), "00\n");
        assert_eq!(curl(&["-H", "Accept-Encoding: gzip", "HTTP/"]), "zip\n");
        let status = |args: &[&str]| curl(&[&["-o", "/dev/null", "-w", "%{http_code} %{redirect_url}"], args].concat());
        for (path, expected) in [
            ("HTTP/none", "404 "),
            ("HTTP/.env", "404 "),
            ("HTTP/%2e%2e/c", "404 "),
            ("HTTP/docs/..%2f..%2fc", "404 "),
            ("HTTP/a%zz", "404 "),
            ("HTTP/old/x?y=1", "308 https://example.com/new/x?y=1"),
        ] {
            assert_eq!(status(&["--path-as-is", path]), expected, "{path}");
        }
        assert_eq!(status(&["HTTP/docs"]), format!("308 http://muru.test:{http}/docs/"));
        assert_eq!(status(&["-r", "9999999-", "HTTP/big.txt"]), "416 ");
        assert_eq!(status(&["-d", "x", "HTTP/"]), "405 ");
        let head = curl(&["-I", "HTTP/"]);
        assert!(head.contains("Content-Length: 6\r\n") && head.contains("text/html"), "{head}");
        let tag = head.lines().find_map(|l| l.strip_prefix("ETag: ")).unwrap();
        assert_eq!(status(&["-H", &format!("If-None-Match: {tag}"), "HTTP/"]), "304 ");

        // Requests one after the other on one connection, and wrong ones
        let two_at_once =
            raw(http, "GET / HTTP/1.1\r\nHost: x\r\n\r\nGET /docs/ HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
        assert_eq!(two_at_once.matches("HTTP/1.1 200 OK").count(), 2, "{two_at_once}");
        for wrong in [
            "GET / HTTP/1.1\r\n\r\n",
            "nonsense\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: x\r\nHost: y\r\n\r\n",
            "GET / HTTP/1.1\r\nHost : x\r\n\r\n",
            "POST /api/size HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
        ] {
            assert!(raw(http, wrong).starts_with("HTTP/1.1 400 "), "{wrong}");
        }

        // Another server
        let head = curl(&["-i", "-H", "X-Forwarded-For: 1.2.3.4", "-H", "TE: x", "HTTPS/api/head"]).to_lowercase();
        assert!(
            head.contains(
                "x-forwarded-for: 1.2.3.4, 10.0.0.2\r\nx-forwarded-proto: https\r\nx-forwarded-host: muru.test\r\n"
            ),
            "{head}"
        );
        assert!(head.contains("x-own: yes") && !head.contains("keep-alive") && !head.contains("te: x"), "{head}");
        assert_eq!(curl(&["HTTP/api/chunks", "HTTP/api/chunks"]), "kia orakia ora");
        assert_eq!(curl(&["HTTP/api/end"]).len(), 200_000);
        assert_eq!(curl(&["-d", &"x".repeat(100_000), "HTTP/api/size"]), "length 100000");
        assert_eq!(curl(&["-H", "Expect: 100-continue", "-d", "abc", "HTTP/api/size"]), "length 3");
        assert_eq!(curl(&["-H", "Transfer-Encoding: chunked", "-d", "abc", "HTTP/api/size"]), "chunks 13");
        assert!(curl(&["HTTP/api/short"]).starts_with("abccurl: (18)"));
        assert_eq!(status(&["HTTP/api/broken"]), "502 ");
        assert_eq!(status(&["HTTP/api/nothing"]), "502 ");
        assert_eq!(status(&["-H", "Host: gone.test", "HTTP/"]), "502 ");
        assert_eq!(curl(&["-H", "Host: both.test", "HTTP/api/chunks"]), "kia ora");

        // Answers that are kept
        assert_eq!(curl(&["HTTP/api/count", "HTTP/api/count", "HTTP/api/private", "HTTP/api/private"]), "1123");
        assert_eq!(curl(&["-H", "Cookie: a=b", "HTTP/api/count"]), "4");
        assert!(curl(&["-i", "HTTP/api/count"]).contains("X-Cache: hit\r\n"));

        // After `Upgrade` both sides send what they like.
        let mut stream = TcpStream::connect(("127.0.0.1", http)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        stream
            .write_all(b"GET /api/socket HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: test\r\n\r\nkia")
            .unwrap();
        let mut seen = String::new();
        let mut byte = [0];
        while !seen.ends_with("KIA") {
            assert!(stream.read(&mut byte).unwrap() > 0, "{seen}");
            seen.push(byte[0] as char);
        }
        assert!(seen.starts_with("HTTP/1.1 101 ") && seen.contains("upgrade: test\r\n"), "{seen}");

        // Several servers: they take turns, and one that is down gets nothing.
        let all = || (0..6).map(|_| curl(&["-H", "Host: pool.test", "HTTP/"])).collect::<String>();
        let mixed = all();
        assert_eq!((mixed.matches("81").count(), mixed.matches("82").count()), (3, 3), "{mixed}");
        told("rm s81/healthy; until grep -q 'down.*:81' log; do sleep 0.1; done");
        assert_eq!(all(), "82\n".repeat(6));
        told("echo ok > s81/healthy; until grep -q 'up.*:81' log; do sleep 0.1; done");
        assert!(all().contains("81"));

        let start = Instant::now();
        let many = curl(&["-Z", "--parallel-max", "50", "HTTP/docs/?[1-200]"]);
        assert_eq!(many, "docs\n".repeat(200));
        println!("200 requests in {:?}", start.elapsed());

        // New settings, while the connection above stays open
        told("echo nonsense > /etc/web; kill -HUP $(cat pid); until grep -q problem log; do sleep 0.1; done");
        assert_eq!(curl(&["HTTP/docs/"]), "docs\n");
        told("printf 'listen 80\nmetrics 9100\nfiles / /home/site/docs\n' > /etc/web; kill -HUP $(cat pid); until grep -q 'reload.}' log; do sleep 0.1; done");
        assert_eq!(curl(&["HTTP/"]), "docs\n");
        stream.write_all(b"ora").unwrap();
        let mut three = [0; 3];
        stream.read_exact(&mut three).unwrap();
        assert_eq!(&three, b"ORA");

        let numbers = raw(numbers_at, "GET /metrics HTTP/1.0\r\n\r\n");
        assert!(
            numbers.contains("web_requests_total{status=\"200\"} ") && numbers.contains("web_cache_hits_total 2\n"),
            "{numbers}"
        );
        assert!(raw(numbers_at, "GET /healthz HTTP/1.0\r\n\r\n").ends_with("ok\n"));

        // It ends when the last request has.
        told("kill $(cat pid); until grep -q stop log; do sleep 0.1; done");
        assert!(TcpStream::connect(("127.0.0.1", http))
            .map_or(String::new(), |_| raw(http, "GET / HTTP/1.0\r\n\r\n"))
            .is_empty());
        drop(stream);
        told("until grep -q '\"end\"' log; do sleep 0.1; done; grep big.txt log | head -1");
        let text = String::from_utf8_lossy(&out.lock().unwrap()).into_owned();
        assert!(text.contains("\"path\":\"/big.txt\",\"via\":\"\",\"status\":200,"), "{text}");
    });
}
