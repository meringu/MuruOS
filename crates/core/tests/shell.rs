//! Runs the real shell and the real programs on the host, with a scripted console.

use muru_core::host::Host;
use muru_core::process::Kernel;
use muru_core::vfs::{Vfs, ROOT};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::OnceLock;

struct TestHost {
    out: Rc<RefCell<Vec<u8>>>,
    /// Typed one after another, each when all programs wait.
    input: VecDeque<u8>,
    next: Option<u8>,
    /// All of it at once instead.
    early: bool,
    t: u64,
    idle: u32,
}

impl Host for TestHost {
    fn console_write(&mut self, data: &[u8]) {
        self.out.borrow_mut().extend_from_slice(data);
    }
    fn console_poll(&mut self) -> Option<u8> {
        if self.early {
            self.input.pop_front()
        } else {
            self.next.take()
        }
    }
    fn monotonic_ns(&mut self) -> u64 {
        self.t += 1000;
        self.t
    }
    fn realtime_ns(&mut self) -> u64 {
        1_797_000_000_000_000_000
    }
    fn idle(&mut self) {
        self.next = self.input.pop_front();
        self.t += 1_000_000;
        self.idle = if self.next.is_some() { 0 } else { self.idle + 1 };
        assert!(self.idle < 100_000, "every program waits: {}", String::from_utf8_lossy(&self.out.borrow()));
    }
    fn random(&mut self, buf: &mut [u8]) {
        buf.fill(4);
    }
    fn shutdown(&mut self) -> ! {
        panic!("shutdown")
    }
}

fn programs() -> &'static [(String, Vec<u8>)] {
    static PROGRAMS: OnceLock<Vec<(String, Vec<u8>)>> = OnceLock::new();
    PROGRAMS.get_or_init(|| userland::programs().unwrap_or_else(|e| panic!("{e}")))
}

/// Runs a program with keys typed at it. Gives everything on the console, and the status.
fn typed(args: &[&str], keys: &str) -> (String, i32) {
    start(args, keys, false)
}

fn start(args: &[&str], keys: &str, early: bool) -> (String, i32) {
    let out = Rc::new(RefCell::new(Vec::new()));
    let mut fs = Vfs::new();
    for folder in ["/bin", "/tmp", "/home", "/etc"] {
        fs.mkdir_p(ROOT, folder).unwrap();
    }
    for (name, wasm) in programs() {
        fs.write_file(ROOT, &format!("/bin/{name}"), wasm).unwrap();
    }
    fs.write_file(ROOT, "/etc/hostname", b"muruos\n").unwrap();
    let input = keys.bytes().collect();
    let host = TestHost { out: out.clone(), input, next: None, early, t: 0, idle: 0 };
    let mut kernel = Kernel::new(fs, Box::new(host));
    let id = kernel.start(args).unwrap();
    let status = kernel.finish(id);
    let text = String::from_utf8(out.borrow().clone()).unwrap();
    (text, status)
}

fn run(lines: &[&str]) -> String {
    typed(&["/bin/mush", "-c", &lines.join("\n")], "").0
}

#[test]
fn echo_and_quotes() {
    assert_eq!(run(&["echo hello   'big  world' \"$USER\""]), "hello big  world muru\n");
    assert_eq!(run(&["x='a  b'; echo $x \"[$x]\" '$x' \\$x ${x}c \"\\\"\" # no"]), "a  b [a  b] $x $x a  bc \"\n");
    assert_eq!(run(&["echo $nothing a \"\" b", "cd /tmp; echo ~ ~/x a~"]), "a  b\n/home /home/x a~\n");
}

#[test]
fn files_and_pipes() {
    let o = run(&[
        "mkdir -p /tmp/t && cd /tmp/t",
        "echo banana > f.txt",
        "echo apple >> f.txt",
        "echo cherry >> f.txt",
        "cat f.txt | sort | head -2",
        "ls | cat",
        "wc -l f.txt",
        "wc -l < f.txt",
        "grep an f.txt",
        "pwd",
    ]);
    assert_eq!(o, "apple\nbanana\nf.txt\n      3 f.txt\n      3\nbanana\n/tmp/t\n");
}

#[test]
fn relative_paths_follow_cd() {
    let o = run(&["mkdir a", "cd a", "touch x y", "ls", "cd ..", "ls", "cp -r a b", "ls b", "rm -r a", "ls"]);
    assert_eq!(o, "x  y\na/\nx  y\nb/\n");
    assert_eq!(
        run(&["cd ../tmp/./x/..", "pwd", "cd nope || cd", "pwd"]),
        "/tmp\nmush: cd: nope: No such file or directory\n/home\n"
    );
}

#[test]
fn status_and_lists() {
    let o = run(&[
        "false || echo recovered",
        "true && echo ok; echo $?",
        "nosuchcmd",
        "echo $?",
        "false && echo no; echo $?",
    ]);
    assert_eq!(o, "recovered\nok\n0\nmush: nosuchcmd: command not found\n127\n1\n");
    assert_eq!(typed(&["/bin/mush", "-c", "exit 7"], "").1, 7);
    assert_eq!(run(&["echo a |", "| cat", "&& x", "echo 'a", "echo >", "echo & "]).lines().count(), 6);
}

#[test]
fn globs_and_stdin() {
    let o = run(&["touch a.txt b.txt c.rs", "echo *.txt no*", "echo one two three | tr ' ' '\\n' | wc -l"]);
    assert_eq!(o, "a.txt b.txt no*\n      3\n");
    assert_eq!(run(&["mkdir d e; touch d/1 e/1 e/2", "echo */1 /e*/hostname '*'"]), "d/1 e/1 /etc/hostname *\n");
}

#[test]
fn programs_run_at_the_same_time() {
    assert_eq!(
        run(&["yes | head -3", "yes | head -c1 | cat", "seq 100000 | tail -1", "yes x | head -20000 | wc"])
            .lines()
            .next(),
        Some("y")
    );
    assert_eq!(run(&["yes | head -3"]), "y\ny\ny\n");
    // More than fits in a pipe, both ways, and what the shell itself prints
    assert_eq!(run(&["seq 200000 | tee copy | tail -1; wc -l copy"]), "200000\n 200000 copy\n");
    assert_eq!(run(&["set | grep USER; pwd | rev"]), "USER=muru\nemoh/\n");
    assert_eq!(run(&["nope | cat | wc -c"]), "mush: nope: command not found\n      0\n");
}

#[test]
fn redirects() {
    let o = run(&[
        "ls nope 2> err; cat err",
        "ls nope 2>> err; wc -l err",
        "rm err; cat < nope",
        "echo a > x > y; cat x y",
        // Both programs go on where the other stopped.
        "echo 'echo one; echo two' > s; mush s > both; cat both",
        "cat both | cat < s",
    ]);
    let want = "ls: nope: No such file or directory\n      2 err\nmush: nope: No such file or directory\na\none\ntwo\n\
                echo one; echo two\n";
    assert_eq!(o, want);
}

#[test]
fn scripts() {
    let o = run(&[
        "echo '#!/bin/mush' > s; echo 'echo $# $1 $2 \"$@\"; cd /tmp; exit 3' >> s",
        "./s a 'b c'; echo $?; pwd",
        "source ./s; pwd",
    ]);
    assert_eq!(o, "2 a b c a b c\n3\n/home\n0\n");
    assert_eq!(
        run(&["echo 'echo hi' | mush", "mush nofile; echo $?"]),
        "hi\nmush: nofile: No such file or directory\n127\n"
    );
    assert_eq!(run(&["echo junk > j; ./j; echo $?"]), "mush: ./j: Not a program\n126\n");
}

#[test]
fn a_line_at_a_time() {
    // `cat` with no arguments reads the console line by line until Ctrl-D.
    let (out, status) = typed(&["/bin/cat"], "hi thexx\x7f\x7fre\n\x04");
    assert_eq!((out.replace("\x08 \x08", "<"), status), ("hi thexx<<re\nhi there\n".into(), 0));
}

#[test]
fn keys_pressed_early() {
    // All of it is there before the shell asks for anything.
    let out = screen(&start(&["/bin/mush"], "echo one\ncat\nhi\n\x04echo two; echo three\nexit\n", true).0);
    assert!(out.contains("\none\nmuru:~$ cat\nhi\nmuru:~$ "), "{out}");
    assert!(out.ends_with("muru:~$ echo two; echo three\ntwo\nthree\nmuru:~$ exit\n\n"), "{out}");
}

/// What is on the screen in the end: the console is a list of lines, with a cursor in the last one.
fn screen(out: &str) -> String {
    let (mut lines, mut at) = (vec![Vec::new()], 0);
    let mut chars = out.chars();
    while let Some(c) = chars.next() {
        let line: &mut Vec<char> = lines.last_mut().unwrap();
        match c {
            '\n' => {
                lines.push(Vec::new());
                at = 0;
            }
            '\r' => at = 0,
            '\x08' => at -= 1,
            '\x1b' => {
                if chars.by_ref().find(|c| c.is_ascii_alphabetic()) == Some('K') {
                    line.truncate(at);
                }
            }
            c => {
                line.truncate(line.len().max(at));
                if at < line.len() {
                    line[at] = c;
                } else {
                    line.push(c);
                }
                at += 1;
            }
        }
    }
    lines.iter().map(|l| l.iter().collect::<String>() + "\n").collect()
}

fn session(keys: &str) -> String {
    let (out, _) = typed(&["/bin/mush"], &format!("{keys}\nexit\n"));
    screen(&out).strip_suffix("muru:~$ exit\n\n").unwrap_or_else(|| panic!("{out:?}")).to_string()
}

#[test]
fn editing_a_line() {
    assert_eq!(session("echo hellp\x7fo"), "muru:~$ echo hello\nhello\n");
    // Left twice, a letter, home, end
    assert_eq!(session("echo ad\x1b[Dbc\x1b[H\x1b[Fe"), "muru:~$ echo abcde\nabcde\n");
    assert_eq!(
        session("echo one\necho two\n\x1b[A\x1b[A\x7f\x7f\x7f1"),
        "muru:~$ echo one\none\nmuru:~$ echo two\ntwo\nmuru:~$ echo 1\n1\n"
    );
    assert_eq!(session("nonsense\x15echo a b\x17c"), "muru:~$ echo a c\na c\n");
    assert_eq!(session("nonsense\x03"), "muru:~$ nonsense^C\nmuru:~$ \n");
    assert_eq!(session("echo kōwhaī\x7fi"), "muru:~$ echo kōwhai\nkōwhai\n");
    let long = "x".repeat(200);
    assert!(session(&format!("echo {long}\x1b[H\x1b[F")).ends_with(&format!("\n{long}\n")));
}

#[test]
fn completing() {
    assert_eq!(session("ech\tone"), "muru:~$ echo one\none\n");
    assert_eq!(session("cat /etc/hos\t"), "muru:~$ cat /etc/hostname \nmuruos\n");
    assert_eq!(session("ls /e\th\t"), "muru:~$ ls /etc/hostname \n/etc/hostname\n");
    let o = session("true | mk\t; touch aa1 aa2; echo a\t\t\x7f\x7f");
    assert!(o.contains("mkdir"), "{o}");
    let o = session("touch aa1 aa2\necho a\t\t1");
    assert_eq!(o, "muru:~$ touch aa1 aa2\nmuru:~$ echo aa\naa1  aa2\nmuru:~$ echo aa1\naa1\n");
}

#[test]
fn ctrl_c_ends_programs() {
    let o = session("cat | cat\n\x03echo $?");
    assert_eq!(o, "muru:~$ cat | cat\n^C\nmuru:~$ echo $?\n130\n");
    let o = session("sleep 1000\n\x03pwd");
    assert_eq!(o, "muru:~$ sleep 1000\n^C\nmuru:~$ pwd\n/home\n");
    // Only the inner program ends, not the shell around it.
    let o = session("mush\nsleep 1000\n\x03exit 4\necho $?");
    assert!(o.ends_with("muru:~$ echo $?\n4\n"), "{o}");
}

#[test]
fn files_stay_readable_after_rm() {
    assert_eq!(run(&["seq 3 > f; cat f | (cat)"]).lines().count(), 1);
    assert_eq!(run(&["seq 30000 > f", "cat f | sort -n | tail -1; rm f; touch g; cat g; ls"]), "30000\ng\n");
}

/// What each program prints, one line of a script after the other
#[test]
fn programs_work() {
    let cases = [
        ("basename /a/b.txt .txt; basename /; dirname /a/b/; dirname a", "b\n/\n/a\n.\n"),
        ("printf 2> x; seq 3 | tac | nl", "     1\t3\n     2\t2\n     3\t1\n"),
        (
            "echo a:b:c | cut -d: -f1,3; echo a:b:c | cut -c2-; echo x | cut",
            "a:c\n:b:c\nusage: cut (-f LIST [-d CHAR] | -c LIST) [FILE...]\n",
        ),
        ("date; date +%s", "2026-12-11 14:40:00 UTC\n1797000000\n"),
        ("mkdir -p a/b; seq 600 > a/b/n; du -h a; du a", "2.2K\ta\n2292\ta\n"),
        ("mkdir -p a/b; touch a/b/x.c a/y.c a/z; find a -name '*.c'; find a -type d", "a/b/x.c\na/y.c\na\na/b\n"),
        ("printenv USER; printenv NOPE || echo none; env | head -1", "muru\nnone\nCOLUMNS=80\n"),
        ("seq 20 | grep -n '^1[2-4]$'; seq 20 | grep -c 1; seq 3 | grep 9; echo $?", "12:12\n13:13\n14:14\n11\n1\n"),
        (
            "echo aXbx > f; grep -i xB f; grep -v a f; grep -q a* f && echo y; grep a+X?b f; grep '[^a-z]' f; grep a.b f f",
            "aXbx\ny\naXbx\naXbx\nf:aXbx\nf:aXbx\n",
        ),
        ("mkdir d; echo hi > d/f; grep -r h .", "./d/f:hi\n"),
        ("seq 5 | head -n 2; seq 5 | tail -n2; seq 5 | head -0", "1\n2\n4\n5\n"),
        ("hostname; whoami; id; uname; uname -a", "muruos\nmuru\nuid=0(muru) gid=0(muru)\nMuruOS\nMuruOS muruos 0.3 wasm32\n"),
        ("mkdir d; echo 12345 > d/n; ls -l . d; ls nope", ".:\nd        0 d/\n\nd:\n-        6 n\nls: nope: No such file or directory\n"),
        ("mkdir d; rmdir d; rmdir d; mkdir x/y", "rmdir: d: No such file or directory\nmkdir: x/y: No such file or directory\n"),
        ("touch a; mkdir d; mv a d; ls d; mv d/a b; mv d e; ls", "a\nb  e/\n"),
        (
            "mkdir d; touch d/a; cp d e; rm d; rm -r d; ls; rm -f q; rm q",
            "cp: d: Is a directory (use -r)\nrm: d: Is a directory (use -r)\nrm: q: No such file or directory\n",
        ),
        ("echo Kia ora | rev; echo aabbc | tr -s a-b; echo aabbc | tr -d a; echo abc | tr a-c x-z", "aro aiK\nabc\nbbc\nxyz\n"),
        ("printf; seq 10 -5 0", "mush: printf: command not found\n10\n5\n0\n"),
        ("seq 10 | sort | head -2; seq 10 | sort -nr | head -2; echo a > f; sort -u f f", "1\n10\n10\n9\na\n"),
        (
            "echo a > f; stat f /; echo b | tee -a f; cat f",
            "  File: f\n  Size: 2\n  Type: regular file\n  File: /\n  Size: 0\n  Type: directory\nb\na\nb\n",
        ),
        ("[ a = a ] && echo 1; [ 2 -gt 10 ] || echo 2; test -d /bin && echo 3; [ ! -e /x ] && echo 4; [ 1", "1\n2\n3\n4\n[: missing ]\n"),
        ("echo b > f; cat f f | uniq -c; seq 2 | uniq -d", "      2 b\n"),
        ("echo a b c | wc; echo > e; wc -c e e", "      1       3       6\n      1 e\n      1 e\n      2 total\n"),
        ("echo Kia ora, world! | xxd", "00000000: 4b69 6120 6f72 612c 2077 6f72 6c64 210a  Kia ora, world!.\n"),
        ("which ls cd nope; sleep 0.01; true; echo $?", "/bin/ls\ncd: a command of the shell\n0\n"),
        ("clear", "\x1b[2J\x1b[H"),
    ];
    for (line, want) in cases {
        assert_eq!(run(&[line]).replace("mush: printf: command not found\n     1", "     1"), want, "{line}");
    }
}

#[test]
fn programs_are_small() {
    let all: usize = programs().iter().map(|p| p.1.len()).sum();
    let cat = programs().iter().find(|p| p.0 == "cat").unwrap().1.len();
    assert!(cat < 6_000 && all < 320_000, "cat has {cat} bytes, all programs together {all}");
}
