//! Runs MuruOS on several computers at once, which are connected to each other, or one that connects to itself.

use muru_core::files::Files;
use muru_core::host::Host;
use muru_core::net::Card;
use muru_core::process::Kernel;
use muru_core::users::ROOT;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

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
            pack(&mut image, &format!("bin/{name}"), &wasm);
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
        pack(&mut image, "home/echo.muru", &std::fs::read(here.join("tests/network/echo.muru")).unwrap());
        pack(&mut image, "home/serve.muru", &std::fs::read(here.join("tests/network/serve.muru")).unwrap());
        pack(&mut image, "bin/serve-rust", &rust_server(here));
        image
    })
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
        let (text, files) = computer(Some(two), Output::default(), Arc::default(), client);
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
                    address     fe80::ff:fe00:2/64\naddress     fd00::2/64\naddress     127.0.0.1/8\naddress     10.0.0.2/24\n";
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
