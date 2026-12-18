//! Runs the real shell and the real `box` userland on the host, with a scripted console.
//! Needs `userland/target/wasm32-wasip1/release/box.wasm` (`cargo xtask userland`); skips without it.

use muru_core::host::Host;
use muru_core::shell::Shell;
use muru_core::vfs::{Vfs, ROOT};
use std::cell::RefCell;
use std::rc::Rc;

struct TestHost {
    out: Rc<RefCell<Vec<u8>>>,
    input: Vec<u8>,
    t: u64,
}

impl Host for TestHost {
    fn console_write(&mut self, data: &[u8]) {
        self.out.borrow_mut().extend_from_slice(data);
    }
    fn console_read(&mut self, buf: &mut [u8]) -> usize {
        if self.input.is_empty() {
            return 0;
        }
        buf[0] = self.input.remove(0);
        1
    }
    fn monotonic_ns(&mut self) -> u64 {
        self.t += 1000;
        self.t
    }
    fn random(&mut self, buf: &mut [u8]) {
        buf.fill(4);
    }
    fn shutdown(&mut self) -> ! {
        panic!("shutdown")
    }
}

fn boxed() -> Option<Vec<u8>> {
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/../../userland/target/wasm32-wasip1/release/box.wasm");
    match std::fs::read(p) {
        Ok(b) => Some(b),
        Err(_) => {
            eprintln!("skipping: build the userland first (cargo xtask userland)");
            None
        }
    }
}

fn session(input: &str) -> Option<(Shell, Rc<RefCell<Vec<u8>>>)> {
    let wasm = boxed()?;
    let out = Rc::new(RefCell::new(Vec::new()));
    let mut fs = Vfs::new();
    fs.mkdir_p(ROOT, "/bin").unwrap();
    fs.write_file(ROOT, "/bin/box", &wasm).unwrap();
    let host = TestHost { out: out.clone(), input: input.as_bytes().to_vec(), t: 0 };
    let mut sh = Shell::new(fs, Box::new(host));
    sh.install_multicall();
    Some((sh, out))
}

fn run(lines: &[&str]) -> Option<String> {
    let (mut sh, out) = session("")?;
    for l in lines {
        sh.run_line(l);
    }
    let s = String::from_utf8(out.borrow().clone()).unwrap();
    Some(s)
}

#[test]
fn echo_and_quotes() {
    let Some(o) = run(&["echo hello   'big  world' \"$USER\""]) else { return };
    assert_eq!(o, "hello big  world muru\n");
}

#[test]
fn files_and_pipes() {
    let Some(o) = run(&[
        "mkdir -p /tmp/t && cd /tmp/t",
        "echo banana > f.txt",
        "echo apple >> f.txt",
        "echo cherry >> f.txt",
        "cat f.txt | sort | head -2",
        "ls | cat",
        "wc -l f.txt",
        "grep an f.txt",
        "pwd",
    ]) else {
        return;
    };
    assert_eq!(o, "apple\nbanana\nf.txt\n      3 f.txt\nbanana\n/tmp/t\n");
}

#[test]
fn relative_paths_follow_cd() {
    let Some(o) = run(&["mkdir a", "cd a", "touch x y", "ls", "cd ..", "ls", "cp -r a b", "ls b", "rm -r a", "ls"]) else {
        return;
    };
    assert_eq!(o, "x  y\na/\nx  y\nb/\n");
}

#[test]
fn status_and_lists() {
    let Some(o) = run(&["false || echo recovered", "true && echo ok; echo $?", "nosuchcmd", "echo $?"]) else {
        return;
    };
    assert!(o.starts_with("recovered\nok\n0\n"), "{o}");
    assert!(o.contains("nosuchcmd: command not found"), "{o}");
    assert!(o.ends_with("127\n"), "{o}");
}

#[test]
fn globs_and_stdin() {
    let Some(o) = run(&["touch a.txt b.txt c.rs", "echo *.txt", "echo one two three | tr ' ' '\\n' | wc -l"]) else {
        return;
    };
    assert_eq!(o, "a.txt b.txt\n      3\n");
}

#[test]
fn interactive_stdin() {
    // `cat` with no arguments reads the console line by line until Ctrl-D.
    let Some((mut sh, out)) = session("hi there\n\x04") else { return };
    sh.run_line("cat");
    let s = String::from_utf8(out.borrow().clone()).unwrap();
    assert_eq!(s, "hi there\nhi there\n");
}
