//! Runs the real shell and the real programs on the host, with a scripted console.

mod common;

use muru_core::console::{Console, Screen, Style};
use muru_core::engine::Engine;
use muru_core::files::{Disk, DiskError, Files, MARK, SECTOR};
use muru_core::host::Host;
use muru_core::process::Kernel;
use muru_core::users::{FIRST, ROOT};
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
    /// How often keys were asked for since all programs waited
    busy: u32,
    t: u64,
    idle: u32,
    disks: Vec<TestDisk>,
}

/// The same disk can be put into the next machine.
#[derive(Clone)]
struct TestDisk(Rc<RefCell<Vec<u8>>>);

impl Disk for TestDisk {
    fn sectors(&self) -> u64 {
        (self.0.borrow().len() / SECTOR) as u64
    }
    fn read(&mut self, sector: u64, data: &mut [u8]) -> Result<(), DiskError> {
        let at = sector as usize * SECTOR;
        data.copy_from_slice(&self.0.borrow()[at..at + data.len()]);
        Ok(())
    }
    fn write(&mut self, sector: u64, data: &[u8]) -> Result<(), DiskError> {
        let at = sector as usize * SECTOR;
        self.0.borrow_mut()[at..at + data.len()].copy_from_slice(data);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), DiskError> {
        Ok(())
    }
}

impl Host for TestHost {
    fn engine(&mut self) -> Box<dyn Engine> {
        // These keys come after a number of polls, of which there are many more while a program is on another core.
        common::engine_with(if self.input.iter().any(|k| matches!(k, 3 | 0x1a)) { 0 } else { 2 })
    }
    fn console_write(&mut self, data: &[u8]) {
        self.out.borrow_mut().extend_from_slice(data);
    }
    fn console_poll(&mut self) -> Option<u8> {
        if self.early {
            self.input.pop_front()
        } else {
            // Ctrl-C and ctrl-Z also come while programs run.
            self.busy += 1;
            if self.busy > 5000 && matches!(self.input.front(), Some(3 | 0x1a)) {
                self.busy = 0;
                return self.input.pop_front();
            }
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
        self.busy = 0;
        self.next = self.input.pop_front();
        self.t += 1_000_000;
        self.idle = if self.next.is_some() { 0 } else { self.idle + 1 };
        assert!(self.idle < 100_000, "every program waits: {}", String::from_utf8_lossy(&self.out.borrow()));
    }
    fn disks(&mut self) -> Vec<Box<dyn Disk>> {
        self.disks.drain(..).map(|d| Box::new(d) as _).collect()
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
    let (out, status, _) = start_with(args, keys, early, &[]);
    (out, status)
}

/// With files in `/home` besides. Also gives the files that are there at the end.
fn start_with(args: &[&str], keys: &str, early: bool, files: &[(&str, &str)]) -> (String, i32, Files) {
    machine(args, keys, early, files, &[])
}

/// Adds a file to an archive, or a folder if its name ends with `/`.
fn pack(image: &mut Vec<u8>, name: &str, data: &[u8]) {
    let mut head = [0; 512];
    head[..name.len()].copy_from_slice(name.as_bytes());
    head[124..135].copy_from_slice(format!("{:011o}", data.len()).as_bytes());
    head[156] = if name.ends_with('/') { b'5' } else { b'0' };
    image.extend(head);
    image.extend(data);
    image.resize(image.len().next_multiple_of(512), 0);
}

fn new_disk(megabytes: usize) -> TestDisk {
    let mut data = vec![0; megabytes << 20];
    data[..MARK.len()].copy_from_slice(MARK);
    TestDisk(Rc::new(RefCell::new(data)))
}

fn machine(args: &[&str], keys: &str, early: bool, files: &[(&str, &str)], disks: &[TestDisk]) -> (String, i32, Files) {
    let out = Rc::new(RefCell::new(Vec::new()));
    let mut image = Vec::new();
    pack(&mut image, "tmp/", b"");
    for (name, wasm) in programs() {
        userland::paths_of(name).iter().for_each(|path| pack(&mut image, path, wasm));
    }
    pack(&mut image, "etc/hostname", b"muruos\n");
    pack(&mut image, "etc/users", b"root:0:/\nmuru:1000:/home\n");
    for (name, text) in files {
        pack(&mut image, &format!("home/{name}"), text.as_bytes());
    }
    let input = keys.bytes().collect();
    let host = TestHost { out: out.clone(), input, next: None, early, busy: 0, t: 0, idle: 0, disks: disks.to_vec() };
    let mut kernel = Kernel::new(&image, Box::new(host));
    // `root` in front is for programs of root.
    let id = match args {
        ["root", args @ ..] => kernel.start(args, ROOT),
        _ => kernel.start(args, if args.contains(&"-l") { ROOT } else { FIRST }),
    };
    let id = id.unwrap();
    let status = kernel.finish(id);
    let text = String::from_utf8(out.borrow().clone()).unwrap();
    (text, status, kernel.into_files())
}

fn run(lines: &[&str]) -> String {
    typed(&["/bin/mush", "-c", &lines.join("\n")], "").0
}

#[test]
fn files_are_kept_on_the_disk() {
    let disks = [new_disk(8), new_disk(8)];
    let on = |line: &str, files: &[(&str, &str)], disks: &[TestDisk]| {
        machine(&["root", "/bin/mush", "-c", line], "", false, files, disks).0
    };
    let run = |line: &str| on(line, &[("hello", "from the image")], &disks);
    assert_eq!(
        run("ls; echo one > a; mkdir -p b/c; mv a b/c/d; rm hello; echo no > /tmp/x; echo two > /etc/x"),
        "hello\n"
    );
    // What was removed stays that way, and `/tmp` is empty after a start.
    assert_eq!(run("ls; cat b/c/d /etc/x; ls /tmp; echo three >> b/c/d"), "b/\none\ntwo\n");
    assert_eq!(run("cat b/c/d; rm -r b; echo four > e"), "one\nthree\n");
    assert_eq!(run("cat e; ls"), "four\ne\n");
    let o = run("seq 3000000 > big; echo $?; rm big; ls; echo five > e");
    assert_eq!(o.split_once('\n').unwrap().1, "1\ne\n", "{o}");

    // One of the two disks has everything.
    assert_eq!(on("cat e", &[("hello", "from the image")], &disks[1..]), "five\n");
    // Another version of the system: files that were changed or removed stay, and new ones come.
    let newer = [("hello", "of the new image"), ("new", "new\n")];
    let o = on("ls; cat new e", &newer, &disks);
    let (first, rest) = o.split_once('\n').unwrap();
    assert!(first.starts_with("This is another version of MuruOS. The files from before are in /.snapshots/before-"));
    assert_eq!(rest, "e\tnew\nnew\nfive\n".replace('\t', "  "));
    let o = on("ls /.snapshots/before-*; ls /; ls -a / | grep snap; echo no > /.snapshots/x", &newer, &disks);
    assert_eq!(
        o,
        "bin/  etc/  tmp/  usr/\nbin/  dev/  etc/  home/  tmp/  usr/\nmush: /.snapshots/x: Read-only file system\n"
    );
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
    for wrong in ["echo a |", "| cat", "&& x", "echo 'a", "echo >", "& x", "f() {", "case x in", "echo $((1 +"] {
        assert_eq!(run(&["echo not run", wrong]).lines().count(), 1, "{wrong}");
    }
}

#[test]
fn functions() {
    let o = run(&[
        "greet() { echo hello $1; return 3; echo no; }",
        "greet world; echo $?",
        "f() { local x=2; y=3; echo $x $# \"$@\"; }",
        "x=1; f a 'b c'; echo $x $y",
        "count() {",
        "  if [ $1 -gt 0 ]; then echo $1; count $(($1 - 1)); fi",
        "}",
        "count 3 | tac",
        "greet file > out; cat out; which greet",
        "echo $(greet inside)",
        "unset greet; greet",
    ]);
    let expected = "hello world\n3\n2 2 a b c\n1 3\n1\n2\n3\nhello file\ngreet: a function\nhello inside\n\
                    mush: greet: command not found\n";
    assert_eq!(o, expected);
}

#[test]
fn case_loops_and_groups() {
    let o = run(&[
        "for f in a.txt b.rs c7 d; do case $f in *.txt|*.md) echo text;; *.rs) echo rust;; c[0-9]) echo digit;; *) echo other;; esac; done",
        "for i in 1 2 3 4 5; do if [ $i = 2 ]; then continue; fi; if [ $i = 4 ]; then break; fi; echo $i; done",
        "for a in 1 2; do for b in 1 2; do if [ $b = 2 ]; then continue 2; fi; echo $a$b; done; done",
        "{ echo one; echo two; } | wc -l",
        "x=1; (x=2; cd /tmp; echo $x); echo $x; pwd",
        "! true; echo $?; ! false && echo yes",
    ]);
    assert_eq!(o, "text\nrust\ndigit\nother\n1\n3\n11\n21\n      2\n2\n1\n/home\n1\nyes\n");
}

#[test]
fn arithmetic() {
    let o = run(&[
        "x=5; echo $((x * 2 + 1)) $(( (1 + 2) * 3 )) $((7 / 2)) $((-7 % 3)) $((x > 3 && x < 5)) $((1 << 4 | 1))",
        "i=0; while [ $i -lt 3 ]; do i=$((i + 1)); done; echo $i",
        "echo $((1 / 0))",
    ]);
    let (first, rest) = o.split_once("\nmush: ").unwrap();
    assert_eq!(first, "11 9 3 -1 0 17\n3");
    assert!(rest.lines().count() <= 2, "{o}");
}

#[test]
fn parts_of_variables() {
    let o = run(&[
        "f=a/b.tar.gz; echo ${f##*/} ${f%.*} ${f%%.*} ${f#*/} ${#f}",
        "echo ${nothing:-default} ${f:+set} [${nothing:+set}]",
    ]);
    assert_eq!(o, "b.tar.gz a/b.tar a/b b.tar.gz 10\ndefault set []\n");
}

#[test]
fn read_takes_a_line() {
    let o = run(&[
        "printf 'one two three\\nfour\\n' > f",
        "while read a b; do echo \"$b,$a\"; done < f",
        "echo x y | { read v; echo \"<$v>\"; }",
        "read v < /dev/null; echo $?",
    ]);
    assert_eq!(o, "two three,one\n,four\n<x y>\n1\n");
}

#[test]
fn redirects_of_errors() {
    let o = run(&[
        "ls nope > out 2>&1; wc -l < out",
        "ls nope 2>&1 | wc -l",
        "echo wrong >&2 | cat",
        "ls nope &> both; wc -l < both",
    ]);
    assert_eq!(o, "      1\n      1\nwrong\n      1\n");
}

#[test]
fn programs_in_the_background() {
    let o = run(&[
        "sleep 0.2 && echo later &",
        "echo first",
        "wait; echo $?",
        "sleep 100 & p=$!",
        "ps | grep -c '& sleep 100$'",
        "kill $p; wait $p; echo $?",
        "sleep 100 & kill -9 $!; wait $!; echo $?",
        "(exit 7) & wait $!; echo $?",
        "seq 3 | tac & wait",
        "cat & wait; echo $?",
        "kill 9999; kill -NOPE 1",
    ]);
    let expected = "first\nlater\n0\n1\n143\n137\n7\n3\n2\n1\n0\n";
    assert!(o.starts_with(expected), "{o}");
    assert_eq!(o[expected.len()..].lines().count(), 2, "{o}");
}

#[test]
fn a_program_can_take_signals() {
    let system = std::fs::read_to_string("../../userland/lib/system.muru").unwrap();
    let program = "import \"lib/system.muru\"\nimport std/bytes\nimport std/io\nmain! =\n  signals = system.take_signals!\n  \
                   io.print!(\"ready\\n\")\n  next!(signals)\nnext!(signals) =\n  match io.read_at_most!(signals, 1)\n    \
                   Ok([15, ..]) -> 5\n    Ok([n, ..]) ->\n      io.print!(bytes.from_int(i64(n)) ++ \"\\n\")\n      \
                   next!(signals)\n    _ -> 1\n";
    let line = "muru build s.muru > /dev/null; ./s.wasm & sleep 0.1; kill -HUP $!; kill -INT $!; sleep 0.1; kill $!; \
                wait $!; echo $?; ./s.wasm & sleep 0.1; kill -9 $!; wait $!; echo $?";
    let files = [("lib/system.muru", system.as_str()), ("s.muru", program)];
    let o = start_with(&["/bin/mush", "-c", line], "", false, &files).0;
    assert_eq!(o, "ready\n1\n2\n5\nready\n137\n");
}

#[test]
fn files_belong_to_users() {
    let o = run(&[
        "id; su root id; su root whoami",
        "echo x > /etc/x; echo x >> /etc/users; mkdir /bin/x; rm /bin/ls; mv /etc/hostname /tmp; touch /etc/hostname",
        "cat /etc/seed; su root touch /home/r; ln r h; rm r; chown muru /etc/hostname; chmod 666 /etc/hostname",
        "echo mine > a; ls -l a | cut -c1-21; chmod 600 a; ls -l a | cut -c1-21",
    ]);
    let expected = "\
uid=1000(muru) gid=1000(muru)
uid=0(root) gid=0(root)
root
mush: /etc/x: Permission denied
mush: /etc/users: Permission denied
mkdir: /bin/x: Permission denied
rm: /bin/ls: Permission denied
mv: /etc/hostname: Permission denied
touch: /etc/hostname: Permission denied
cat: /etc/seed: Permission denied
ln: h: Operation not permitted
chown: /etc/hostname: Only its owner or root can do this
chmod: /etc/hostname: Only its owner or root can do this
-rw-r--r-- muru      \n-rw------- muru      \n";
    assert_eq!(o, expected);
}

#[test]
fn users_are_kept_apart() {
    let o = run(&[
        "su root user add anna; su root user add anna; su root user add 'a:b'; user add ben; user | cut -c1-30",
        "ls /anna; su anna whoami; su anna 'pwd'",
        "echo muru > /tmp/m; chmod 644 /tmp/m",
        "su anna mush -c 'cd /anna; echo secret > s; ls; cat /tmp/m; rm /tmp/m; mv /tmp/m /tmp/n; echo a >> /tmp/m; echo a > /home/a'",
        "cat /anna/s; ls /anna; su anna chmod 711 /anna; su anna chmod 604 /anna/s; cat /anna/s; ls /anna",
        "sleep 100 & su anna kill $!; su root kill $!; wait $!; echo $?",
        "su anna mush -c 'sleep 100 & kill $!; wait $!; echo $?'",
        "su nobody; su root user remove anna; su anna",
    ]);
    let expected = "\
`passwd anna` gives anna a password. Without one anybody at this computer can log in as anna.
user: anna: There is such a user already
user: a:b: A name has up to 32 of a to z, 0 to 9, - and _, and starts with a letter
user: ben: Only root can do this. `su` starts a shell of root
root                 0  /
muru              1000  /home
anna              1001  /anna
ls: /anna: Permission denied
anna
/home
s
muru
rm: /tmp/m: Operation not permitted
mv: /tmp/m: Operation not permitted
mush: /tmp/m: Permission denied
mush: /home/a: Permission denied
cat: /anna/s: Permission denied
ls: /anna: Permission denied
secret
ls: /anna: Permission denied
mush: kill: PID: It belongs to another user
143
143
su: nobody: There is no such user
The files stay in /anna
su: anna: There is no such user
";
    let o: Vec<_> = o
        .lines()
        .map(|l| if l.contains("belongs") { "mush: kill: PID: It belongs to another user" } else { l })
        .collect();
    assert_eq!(o.join("\n") + "\n", expected);
}

#[test]
fn passwords() {
    let disk = [new_disk(8)];
    let on = |script: &str, keys: &str| machine(&["/bin/mush", "-c", script], keys, false, &[], &disk).0;
    // The passwords aren't shown.
    let o = on("passwd root; su root whoami", "one\ntwo\none\n");
    assert_eq!(
        o,
        "New password of root: \nThe same again: \npasswd: root: They aren't the same, so nothing has changed\nroot\n"
    );
    let o = on("passwd root; su root whoami; su root whoami", "one\none\none\ntwo\n");
    let expected = "New password of root: \nThe same again: \nPassword of root: \nroot\nPassword of root: \nsu: root: The password is wrong\n";
    assert_eq!(o, expected);
    // After a restart it is still there, and not to be read.
    let o = on("cat /etc/passwords; su root cat /etc/passwords; fs scrub", "one\n");
    assert!(
        o.starts_with("cat: /etc/passwords: Permission denied\nPassword of root: \nroot:") && !o.contains("one"),
        "{o}"
    );
    assert!(o.ends_with("fs: scrub: Only its owner or root can do this. `su` starts a shell of root\n"), "{o}");
    let o = on("passwd root; passwd; su root whoami", "two\nmine\nmine\none\n");
    assert!(o.contains("passwd: root: The password is wrong"), "{o}");

    // Now the login asks.
    let (o, _, _) = machine(&["/bin/mush", "-l"], "no\nmine\nid\nexit\n", false, &[], &disk);
    assert!(
        o.contains("Password of muru: \nThat is wrong.\nPassword of muru: \n") && o.contains("uid=1000(muru)"),
        "{o}"
    );
    on("su root user add anna", "one\n");
    let (o, _, _) = machine(&["/bin/mush", "-l"], "ben\nno\nanna\npwd; whoami\nexit\n", false, &[], &disk);
    assert!(o.contains("Name: ben\nPassword of ben: \nThat is wrong.\nName: anna\n"), "{o}");
    assert!(o.contains("/anna\nanna\n"), "{o}");
}

#[test]
fn ctrl_z_stops_a_program() {
    let o = typed(&["/bin/mush"], "sleep 1000\n\x1ajobs\nbg\njobs\nfg\n\x03echo status $?\nexit 4\n");
    assert_eq!(o.1, 4, "{}", o.0);
    for part in ["^Z", "[1] Stopped     sleep 1000", "[1] Running     sleep 1000", "^C", "status 130"] {
        assert!(o.0.contains(part), "{part}: {}", o.0);
    }
    // Ctrl-C leaves what is in the background alone, and the end of a job is shown.
    let o = typed(&["/bin/mush"], "sleep 1000 &\nsleep 500\n\x03jobs\nkill %1\ntrue\necho rest $(ps | wc -l)\nexit\n");
    assert!(o.0.contains("[1] Running     sleep 1000"), "{}", o.0);
    assert!(o.0.contains("[1] Status 143  sleep 1000"), "{}", o.0);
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
fn commands_with_commands_inside() {
    let cases = [
        ("for i in 1 2 'a b'; do echo $i; echo -; done", "1\n-\n2\n-\na b\n-\n"),
        ("touch b a; for f in *; do echo \"<$f>\"; done; for f in; do echo $f; done; echo $?", "<a>\n<b>\n0\n"),
        ("if false; then echo a; elif true; then echo b; else echo c; fi; if false; then x; fi; echo $?", "b\n0\n"),
        ("if cd /nope; then echo a; else echo $?; fi", "mush: cd: /nope: No such file or directory\n1\n"),
        ("while [ ! -e d ]; do echo x; mkdir d; done; until test ! -e d; do rmdir d; done; ls", "x\n"),
        ("for a in 1 2; do for b in x y; do [ $a$b = 1y ] && echo $a$b; done; done; echo $a", "1y\n2\n"),
        (
            "for i in 3 1 2; do echo $i; done | sort > f; cat f; for i in 5; do echo $i; done >> f; tail -1 f",
            "1\n2\n3\n5\n",
        ),
        ("echo $(echo a; echo b) \"$(echo a; echo b)\" x$(echo ')')y", "a b a\nb x)y\n"),
        ("for i in $(seq 3); do echo $i; done; x=$(echo one two | wc -w); echo $(echo $(echo $x))", "1\n2\n3\n2\n"),
        ("echo done if; echo for", "done if\nfor\n"),
        ("echo a &&\n\n echo b |\n cat # c\necho 'x\ny' z\\\nw", "a\nb\nx\ny zw\n"),
        ("for i in 1; do echo $i", "mush: there is no `done`\n"),
        ("echo a; done", "mush: there is nothing that this `done` belongs to\n"),
        ("if true; then echo a; fi echo b", "mush: there is no ; before the next command\n"),
        ("for i do echo a; done", "mush: `for` needs a name, `in` and words\n"),
        ("for i in 1 > f; do echo a; done", "mush: a redirect goes after `done`\n"),
        ("while true; echo a; done", "mush: there is nothing that this `done` belongs to\n"),
        ("echo $(echo a", "mush: a $( has no )\n"),
        ("| cat", "mush: there is no command before |\n"),
        ("echo a ||", "mush: there is no command after ||\n"),
    ];
    for (line, want) in cases {
        assert_eq!(run(&[line]), want, "{line}");
    }
    let script = "echo '#!/bin/mush\nfor f in \"$@\"\ndo\n  if test -d $f\n  then echo $f is a folder\n  fi\ndone' > s; ./s /bin s '/etc'";
    assert_eq!(run(&[script]), "/bin is a folder\n/etc is a folder\n");
    assert_eq!(run(&["echo 'for i in 1; do echo $1 $i; done | cat' > s; mush s arg"]), "arg 1\n");
}

#[test]
fn a_command_over_several_lines() {
    let out = screen(&session("for i in 1 2\ndo echo $i\ndone\necho 'a\nb'"));
    let want = "muru:~$ for i in 1 2\n> do echo $i\n> done\n1\n2\nmuru:~$ echo 'a\n> b'\na\nb\n";
    assert!(out.contains(want), "{out}");
    // Also when no program runs for long
    for script in ["while true; do true; done", "while true; do cd /; done", "while true; do true; done | cat"] {
        let out = screen(&typed(&["/bin/mush"], &format!("{script}\n\x03echo $?\nexit\n")).0);
        assert!(out.contains("^C\n") && out.contains("$ echo $?\n130\n"), "{out}");
    }
    // Ctrl-C ends the whole loop, or gives up the command.
    let out = screen(&session("while true; do sleep 100; done\n\x03if true\n\x03echo $?"));
    assert!(out.contains("^C\nmuru:~$ if true\n> ^C\nmuru:~$ echo $?\n130\n"), "{out}");
}

#[test]
fn a_page_at_a_time() {
    let (out, _) =
        typed(&["/bin/mush"], "seq 100 | less\n G/7\nn\x1b[Aq\nseq 3 | less\nseq 30 | less | tail -1\nless\nexit\n");
    let pages: Vec<&str> = out.split("\x1b[H").skip(1).map(|p| p.split("\x1b[K").next().unwrap()).collect();
    assert_eq!(pages, ["1", "25", "77", "77", "77", "76"]);
    assert!(out.contains("24%") && out.contains("$ exit"), "{out}");
}

#[test]
fn options_that_are_unknown() {
    let o = run(&["ls -z; ls --help; echo $?; wc -lx"]);
    let usage = "usage: ls [-1adhl] [PATH...]\n";
    assert_eq!(
        o,
        format!("there is no option -z\n{usage}{usage}2\nthere is no option -x\nusage: wc [-clw] [FILE...]\n")
    );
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

/// 80 columns and 25 rows, as on the screen of a PC
struct Grid(Rc<RefCell<Shown>>);

/// The letters, and the column and row of the cursor
type Shown = (Vec<Vec<char>>, (usize, usize));

impl Screen for Grid {
    fn size(&self) -> (usize, usize) {
        (80, 25)
    }
    fn draw(&mut self, col: usize, row: usize, c: char, _: Style) {
        self.0.borrow_mut().0[row][col] = c;
    }
    fn scroll(&mut self) {
        self.0.borrow_mut().0.rotate_left(1);
        self.0.borrow_mut().0[24] = vec![' '; 80];
    }
    fn cursor(&mut self, col: usize, row: usize) {
        self.0.borrow_mut().1 = (col, row);
    }
}

const SAVE: &str = "\x13";
const EXIT: &str = "\x18";

/// Edits a file. Gives the file after that, and the screen before the last key, with the row and column of the cursor.
fn edited(text: &str, keys: &str) -> (String, Vec<String>, (usize, usize)) {
    let (out, status, mut fs) = start_with(&["/usr/bin/edit", "f"], &format!("{keys}{EXIT}"), false, &[("f", text)]);
    assert_eq!(status, 0, "{out}");
    let grid = Rc::new(RefCell::new((vec![vec![' '; 80]; 25], (0, 0))));
    let mut console = Console::new(Grid(grid.clone()));
    console.write(out.strip_suffix("\x1b[2J\x1b[H").expect("it clears the screen at the end").as_bytes());
    let (rows, (col, row)) = &*grid.borrow();
    let rows = rows.iter().map(|r| r.iter().collect::<String>().trim_end().to_string()).collect();
    (String::from_utf8(fs.read_all("/home/f").unwrap()).unwrap(), rows, (*row, *col))
}

#[test]
fn editing_a_file() {
    let (left, right, up, down, home, end) = ("\x1b[D", "\x1b[C", "\x1b[A", "\x1b[B", "\x1b[H", "\x1b[F");
    let (delete, page_up, page_down) = ("\x1b[3~", "\x1b[5~", "\x1b[6~");
    let saved = |text: &str, keys: &[&str]| edited(text, &(keys.concat() + SAVE)).0;

    let (file, rows, cursor) = edited("one\ntwo\n", "");
    assert_eq!(
        (file.as_str(), &rows[..3], cursor),
        ("one\ntwo\n", &["one".into(), "two".into(), "~".into()][..], (0, 0))
    );
    assert_eq!(rows[23], format!(" f{:>77}", "Line 1 of 2, column 1"));
    assert!(rows[24].starts_with("Ctrl-S save, X exit"));

    // Typing, and the changes at the ends of lines
    assert_eq!(saved("one\ntwo\n", &["a", down, "b", end, "c"]), "aone\ntbwoc\n");
    assert_eq!(saved("one\ntwo", &[end, "\r", "x", down, home, "\x7f"]), "one\nxtwo\n");
    assert_eq!(saved("one\ntwo\n", &[delete, end, delete, right, "\x08"]), "newo\n");
    assert_eq!(saved("one\ntwo\n", &[down, left, "!", right, home, "-"]), "one!\n-two\n");
    // Letters of several bytes, and the column kept over a shorter line
    assert_eq!(
        saved("kōwhai\n\nāāāāā\n", &[right, right, right, down, down, "x", up, up, "\x7f"]),
        "kōwai\n\nāāāxāā\n"
    );
    assert_eq!(saved("ā\n", &[end, "\x7f", "ē"]), "ē\n");
    // Indentation
    assert_eq!(saved("", &["main =\r\tif\r\tthen\r\x7f\x7felse"]), "main =\n  if\n    then\n  else\n");
    // Cutting and pasting
    assert_eq!(saved("1\n2\n3\n4\n", &["\x0b\x0b", down, "\x15\x15"]), "3\n1\n2\n1\n2\n4\n");
    assert_eq!(saved("1\n", &["\x0b\x0bx"]), "x\n");
    // Pages
    let long: String = (1..=100).map(|n| format!("{n}\n")).collect();
    let (_, rows, cursor) = edited(&long, &[page_down, page_down].concat());
    assert_eq!((rows[0].as_str(), rows[22].as_str(), cursor), ("25", "47", (22, 0)));
    assert_eq!(edited(&long, &[page_down, page_down, page_up, up].concat()).1[0], "23");

    // Exiting with changes
    let (file, rows, _) = edited("a\n", &format!("b{EXIT}n"));
    assert_eq!((file.as_str(), &rows[23][..15]), ("a\n", " f (not saved) "));
    assert!(rows[24].starts_with("Save the changes?"));
    assert_eq!(edited("a\n", &format!("b{EXIT}y")).0, "ba\n");
    let (file, rows, _) = edited("a\n", &format!("b{EXIT} c{SAVE}"));
    assert_eq!((file.as_str(), rows[24].as_str()), ("bca\n", "Saved 1 line"));
    // Finding, from the cursor on and then from the start; again with Enter; and not at all
    let (_, _, cursor) = edited("a b a\nb\n", "\x06b\r");
    assert_eq!(cursor, (0, 2));
    assert_eq!(edited("a b a\nb\n", "\x06b\r\x06\r").2, (1, 0));
    assert_eq!(edited("a b a\nb\n", "\x06b\r\x06\r\x06\r").2, (0, 2));
    assert_eq!(edited("a\n", "\x06nope\r").1[24], "It isn't in the text");
    // Long lines, tabs and what isn't text
    let (_, rows, cursor) = edited(&format!("\ta\x1b\u{1}b\n{}end\n", "ā".repeat(100)), &[down, end].concat());
    assert_eq!((rows[0].as_str(), rows[1].len(), cursor), ("", "ā".len() * 37 + 3, (1, 40)));
    assert_eq!(edited("\ta\x1b\u{1}b\n", right).1[0], "        a??b");
}

#[test]
fn undoing() {
    let (undo, redo, down) = ("\x1a", "\x19", "\x1b[B");
    let saved = |text: &str, keys: &[&str]| edited(text, &(keys.concat() + SAVE)).0;
    // Up to a space at a time
    assert_eq!(saved("x\n", &["one two", undo]), "one x\n");
    assert_eq!(saved("x\n", &["one two", undo, undo, undo, undo]), "x\n");
    assert_eq!(saved("x\n", &["one two", undo, undo, undo, redo, redo]), "one twox\n");
    // Something new after an undo drops what could be done again.
    assert_eq!(saved("x\n", &["a", undo, "b", redo]), "bx\n");
    // Lines that were cut, pasted, joined and split
    assert_eq!(
        saved("1\n2\n3\n", &["\x0b\x0b", down, "\x15\r\x7f\x7f", undo, undo, undo, undo, undo, undo]),
        "1\n2\n3\n"
    );
    assert_eq!(saved("1\n", &["\x0b", undo, undo, "a"]), "a1\n");
}

#[test]
fn colours_in_the_editor() {
    let file = [("a.muru", "main = \"hi # é\" # x\nif i32.x 1.5 Some abc\n")];
    let (out, _, _) = start_with(&["/usr/bin/edit", "a.muru"], EXIT, false, &file);
    let want = "\x1b[94mmain\x1b[39m = \x1b[32m\"hi # é\"\x1b[39m \x1b[90m# x\x1b[39m";
    assert!(out.contains(want), "{out:?}");
    let want = "\x1b[95mif\x1b[39m i32.x \x1b[33m1.5\x1b[39m \x1b[36mSome\x1b[39m abc";
    assert!(out.contains(want), "{out:?}");
}

/// Ctrl-R compiles and starts the program, or goes to its first error.
#[test]
fn running_from_the_editor() {
    let edit = |text: &str, keys: &str| {
        let (out, status, _) = start_with(&["/usr/bin/edit", "a.muru"], keys, false, &[("a.muru", text)]);
        assert_eq!(status, 0, "{out}");
        out
    };
    let o = edit("import std/io\nmain! = io.print!(\"it runs\\n\")\n", "\x12 \x18");
    assert!(o.contains("\x1b[Hit runs\n\n\x1b[7m It ended with status 0."), "{o:?}");
    let o = edit("main! = ()\n\nf = 1 +\n", "\x12\x18");
    assert!(o.contains("error: expected an expression") && o.contains("Line 3 of 3, column 7"), "{o:?}");
    let o = edit("export f : i32\nf = 1\n", "\x12\x18");
    assert!(o.contains("It has no `main!`"), "{o:?}");
}

#[test]
fn the_editor_without_the_compiler() {
    let keys = format!("PATH=/bin\n/usr/bin/edit a.muru\n\x12{EXIT}exit\n");
    let (o, _, _) = start_with(&["/bin/mush"], &keys, false, &[("a.muru", "main! = ()\n")]);
    assert!(screen(&o).contains("The compiler isn't installed. `su root pkg install muru` does that"), "{o:?}");
}

#[test]
fn what_edit_refuses() {
    assert_eq!(run(&["edit; echo a > f; echo x | edit f; edit f | cat; cat f; echo $?"]), "usage: edit FILE\nedit: f: It can only be edited from the keyboard\nedit: f: It can only be edited from the keyboard\na\n0\n");
    // A new file, in a folder that isn't there
    let (out, _) = typed(&["/usr/bin/edit", "no/f"], &format!("a{SAVE}{EXIT}n"));
    assert!(out.contains("Can't save no/f: No such file or directory"), "{out}");
    // The shell goes on as before.
    let o = typed(&["/bin/mush"], &format!("edit new\nhi{SAVE}{EXIT}cat new\nexit\n")).0;
    assert!(screen(&o).contains("cat new\nhi\n"), "{o:?}");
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
    assert_eq!(run(&["seq 3 > f; cat f | (cat; rm f; cat f)"]), "1\n2\n3\ncat: f: No such file or directory\n");
    assert_eq!(run(&["seq 30000 > f", "cat f | sort -n | tail -1; rm f; touch g; cat g; ls"]), "30000\ng\n");
}

/// What each program prints, one line of a script after the other
#[test]
fn programs_work() {
    let cases = [
        ("basename /a/b.txt .txt; basename /; dirname /a/b/; dirname a", "b\n/\n/a\n.\n"),
        ("seq 3 | tac | nl", "     1\t3\n     2\t2\n     3\t1\n"),
        (
            "echo a:b:c | cut -d: -f1,3; echo a:b:c | cut -c2-; echo x | cut",
            "a:c\n:b:c\nusage: cut (-f LIST [-d CHAR] | -c LIST) [FILE...]\n",
        ),
        ("date; date +%s", "2026-12-11 14:40:00 UTC\n1797000000\n"),
        ("fetch example.com; fetch https://a.b", "fetch: example.com: There is no network\nfetch: a.b: There is no network\n"),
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
        ("hostname; whoami; id; uname; uname -a", "muruos\nmuru\nuid=1000(muru) gid=1000(muru)\nMuruOS\nMuruOS muruos 0.3 wasm32\n"),
        ("mkdir d; echo 12345 > d/n; ls -l . d; ls nope", ".:\ndrwxr-xr-x muru            0 2026-12-11 14:40 d/\n\nd:\n-rw-r--r-- muru            6 2026-12-11 14:40 n\nls: nope: No such file or directory\n"),
        ("mkdir d; rmdir d; rmdir d; mkdir x/y", "rmdir: d: No such file or directory\nmkdir: x/y: No such file or directory\n"),
        ("touch a; mkdir d; mv a d; ls d; mv d/a b; mv d e; ls", "a\nb  e/\n"),
        (
            "mkdir d; touch d/a; cp d e; rm d; rm -r d; ls; rm -f q; rm q",
            "cp: d: Is a directory (use -r)\nrm: d: Is a directory (use -r)\nrm: q: No such file or directory\n",
        ),
        ("echo Kia ora | rev; echo aabbc | tr -s a-b; echo aabbc | tr -d a; echo abc | tr a-c x-z", "aro aiK\nabc\nbbc\nxyz\n"),
        ("seq 10 -5 0", "10\n5\n0\n"),
        (
            "printf '%s is %d%%\\n' a 1 b 2; printf '[%5s|%-5s|%05d|%x]\\n' kō kō -12 255; printf; printf 'x\\ty\\\\n%q'",
            "a is 1%\nb is 2%\n[   kō|kō   |-0012|ff]\nusage: printf FORMAT [ARG...]\nx\ty\\n%q",
        ),
        ("echo aXa bXb | sed s/a/o/; echo aXa | sed 's/a/<&&>/g; s/X/\\n/'; echo a/b | sed 's|/|\\&|;s/x*$/!/'", "oXa bXb\n<aa>\n<aa>\na&b!\n"),
        ("seq 9 | sed '2,4d;/[68]/d;$d'; seq 5 | sed -n '2p;4,$p'; seq 9 | sed 2q; seq 4 | sed '/2/,/3/!d'", "1\n5\n7\n2\n4\n5\n1\n2\n2\n3\n"),
        ("echo aaa | sed s/a*/b/g; echo abc | sed 's/b*/-/g'; echo abab | sed 's/^ab/x/g'", "b\n-a-c-\nxab\n"),
        ("seq 3 > f; sed -i s/2/two/ f; cat f; sed s/a f; sed z f; sed -i d q", "1\ntwo\n3\nsed: s/a: s needs three times the same sign, as in s/a/b/\nsed: z: There is no command z\nsed: q: No such file or directory\n"),
        (
            "seq 20 > a; sed '2d;s/^9/nine/;s/^20/20\\n21/' a > b; diff a b; echo $?; diff a a; echo $?; diff a c",
            "--- a\n+++ b\n@@ -1,12 +1,11 @@\n 1\n-2\n 3\n 4\n 5\n 6\n 7\n 8\n-9\n+nine\n 10\n 11\n 12\n\
             @@ -18,3 +17,4 @@\n 18\n 19\n 20\n+21\n1\n0\ndiff: c: No such file or directory\n",
        ),
        ("touch a; echo x > b; diff a b; diff b a", "--- a\n+++ b\n@@ -0,0 +1,1 @@\n+x\n--- b\n+++ a\n@@ -1,1 +0,0 @@\n-x\n"),
        ("seq 10 | sort | head -2; seq 10 | sort -nr | head -2; echo a > f; sort -u f f", "1\n10\n10\n9\na\n"),
        (
            "echo a > f; stat f /; echo b | tee -a f; cat f",
            "  File: f\n  Size: 2\n  Type: regular file\n  Mode: rw-r--r--\n Owner: muru\n Names: 1\nChange: 2026-12-11 14:40\n  File: /\n  Size: 0\n  Type: directory\n  Mode: rwxr-xr-x\n Owner: root\n Names: 1\nChange: 2026-12-11 14:40\nb\na\nb\n",
        ),
        ("[ a = a ] && echo 1; [ 2 -gt 10 ] || echo 2; test -d /bin && echo 3; [ ! -e /x ] && echo 4; [ 1", "1\n2\n3\n4\n[: missing ]\n"),
        ("echo b > f; cat f f | uniq -c; seq 2 | uniq -d", "      2 b\n"),
        ("echo a b c | wc; echo > e; wc -c e e", "      1       3       6\n      1 e\n      1 e\n      2 total\n"),
        ("printf 'a b\\n\"c d\" e\\n' | xargs -n 2 printf '<%s>'; echo; seq 3 | xargs; printf '' | xargs", "<a><b><c d><e>\n1 2 3\n"),
        ("printf 'a b\\nc\\n' | xargs -I % echo '[%] %'; echo x | xargs false; echo $?; echo x | xargs nothing 2> /dev/null; echo $?", "[a b] a b\n[c] c\n123\n127\n"),
        ("mkdir d; touch 'd/a b' d/c; find d -type f -print0 | xargs -0 rm; ls d; seq 12000 | xargs | wc -l", "      3\n"),
        ("timeout 0.05 sleep 9; echo $?; timeout 5 false; echo $?; timeout 0.05 yes | tail -n 0; time true 2>&1 | tr 0-9 n", "124\n1\nn.nnn s\n"),
        ("env A=1 B=2 printenv B; env -x; echo $?", "2\nenv: -x: No such program\n127\n"),
        (
            "echo 'echo $0 $# $2' > a; for i in '/usr/bin/env mush' '/bin/env  mush ' '/bin/env no' '/no'; do (echo \"#!$i\"; cat a) > s; ./s 1 'x y'; echo $?; done",
            "/home/s 2 x y\n0\n/home/s 2 x y\n0\nenv: no: No such program\n127\nmush: ./s: Can't be started\n126\n",
        ),
        // Programs run on one core of a 32-bit computer.
        ("nproc", if cfg!(target_arch = "x86") { "1\n" } else { "3\n" }),
        ("printf Kia | base64; printf 'Kia o' | base64; echo S2lh | base64 -d; echo; seq 99 > a; base64 a | head -1 | wc -c; base64 a | base64 -d | cmp - a && echo same", "S2lh\nS2lhIG8=\nKia\n     77\nsame\n"),
        ("printf 'abc\\0\\377' | base64 | tee e; base64 -d e | xxd; echo abc | base64 -d; echo $?", "YWJjAP8=\n00000000: 6162 6300 ff                             abc..\nbase64: standard input: This isn't base64, or its end is missing\n1\n"),
        ("seq 3 > a; printf 'x\\ny\\n' > b; paste a b; paste -d , a b; paste -s a; paste -sd+ a", "1\tx\n2\ty\n3\t\n1,x\n2,y\n3,\n1\t2\t3\n1+2+3\n"),
        ("printf 'a\\nb\\nd\\n' > a; printf 'b\\nc\\n' > b; comm a b; comm -12 a b; comm -3 a b; comm -13 a b", "a\n\t\tb\n\tc\nd\nb\na\n\tc\nd\nc\n"),
        ("echo 'one two three' | fold -w 5; echo 'one two three' | fold -s -w 8; echo kōwhai | fold -w 3", "one t\nwo th\nree\none two \nthree\nkōw\nhai\n"),
        ("seq 2500 | split; wc -l x*; seq 5 | split -l 2 - n; cat nac; seq 5 > a; split -b 4 a b; ls b*; cat baa bab bac | cmp - a; echo $?", "   1000 xaa\n   1000 xab\n    500 xac\n   2500 total\n5\nbaa\nbab\nbac\n0\n"),
        ("f=$(mktemp); ls -l $f | cut -c1-10; d=$(mktemp -d q.XXXX); ls -d q.*| wc -l; mktemp ab; echo $?", "-rw-------\n      1\nmktemp: ab: The name has to end with at least three X\n1\n"),
        ("mkdir -p p/q; ln -s p/q l; touch p/q/f; realpath l/f l/.. .; realpath nothing; ln -s o o; realpath o", "/home/p/q/f\n/home/p\n/home\nrealpath: nothing: No such file or directory\nrealpath: o: Too many links\n"),
        ("printf 'a\\nb' > a; printf 'a\\nc' > b; cmp a b; echo $?; printf a | cmp - a; cmp -s a b; echo $?; cmp a nothing; echo $?", "a b differ: byte 3, line 2\n1\ncmp: - a: One ends after byte 1\n1\ncmp: nothing: No such file or directory\n2\n"),
        ("seq 100 > a; seq 100 | shuf | sort -n | cmp - a; echo $?; seq 100 | shuf -n 5 | wc -l", "0\n      5\n"),
        (
            "echo -n abc > a; sha256sum a | tee s; sha256sum -c s; echo -n b >> a; sha256sum -c s; echo $?",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  a\na: OK\na: FAILED\n1\n",
        ),
        ("echo Kia ora, world! | xxd", "00000000: 4b69 6120 6f72 612c 2077 6f72 6c64 210a  Kia ora, world!.\n"),
        ("which ls cd nope; sleep 0.01; true; echo $?", "/bin/ls\ncd: a command of the shell\n0\n"),
        ("ps | cut -c1-12,40- | head -1", "   ID PARENTSTATE    COMMAND\n"),
        ("clear", "\x1b[2J\x1b[H"),
    ];
    let wrong: Vec<String> = (cases.iter())
        .map(|(line, want)| (line, want, run(&[line])))
        .filter(|(_, want, got)| got != *want)
        .map(|(line, want, got)| format!("{line}\n  gives {got:?}\n  and not {want:?}\n"))
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn programs_are_small() {
    let size = |name: &str| programs().iter().find(|p| p.0 == name).unwrap().1.len();
    let system = programs().iter().filter(|p| userland::folder_of(&p.0) == "bin");
    let all = system.map(|p| p.1.len()).sum::<usize>();
    let (cat, muru) = (size("cat"), size("muru"));
    assert!(cat < 7_000 && all < 750_000, "cat has {cat} bytes, all programs of the system together {all}");
    assert!(muru < 900_000, "muru has {muru} bytes");
}

/// What the web server does with requests is in `network.rs`.
#[test]
fn settings_of_the_web_server() {
    for (settings, expected) in [
        ("listen 80\nfiles / /home # all\n", "/home/w is valid\n"),
        ("listen 80\nsite a\nproxy / b:1 [::1]:2\ncache 5\nhealth /x", "/home/w is valid\n"),
        ("files / /home", "There is no line with `listen`"),
        ("listen 99999", "line 1: A port is a number from 1 to 65535"),
        ("listen 80\n\nproxy / b", "line 3: b isn't a name and a port, such as 10.0.0.5:8080"),
        ("listen 80\ncache 5", "line 2: This has to come after a line with `proxy`"),
        ("listen 80\nfiles x /home", "line 2: `files` needs something else after it. Paths start with /"),
        ("listen 80\nfile / /home", "line 2: There is no setting `file`"),
    ] {
        let out = run(&[&format!("printf '{}' > /home/w; web -t /home/w", settings.replace('\n', "\\n"))]);
        assert!(out.contains(expected), "{settings}: {out}");
    }
}

/// The Murulang compiler, which runs on MuruOS like the other programs
#[test]
fn compiling() {
    let source = |name: &str| std::fs::read_to_string(format!("{}/../../{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
    let hello = source("rootfs/home/hello.muru");
    let mush = |line: &str, files: &[(&str, &str)]| start_with(&["/bin/mush", "-c", line], "", false, files).0;

    let o = mush(
        "muru run hello.muru a b; ./hello.muru; muru build hello.muru; ./hello.wasm c; ls /tmp",
        &[("hello.muru", &hello)],
    );
    let (before, after) = o.split_once("hello.wasm: ").unwrap();
    assert_eq!(before, "Kia ora, a!\nKia ora, b!\nKia ora, world!\n");
    assert_eq!(after.split_once(" bytes\n").unwrap().1, "Kia ora, c!\n");

    // The same file as the compiler makes elsewhere, with imports, and in another folder
    let files = ["cat.muru", "lib/tool.muru"].map(|f| (f, source(&format!("userland/{f}"))));
    let files = files.each_ref().map(|(f, s)| (*f, s.as_str()));
    let (_, status, mut fs) =
        start_with(&["/bin/mush", "-c", "cd /tmp; muru build ../home/cat.muru -o cat"], "", false, &files);
    let made = fs.read_all("/tmp/cat").unwrap();
    assert!(status == 0 && made == programs().iter().find(|p| p.0 == "cat").unwrap().1);

    // Its status is that of the program, and it uses the same pipes.
    let count = "import std/bytes\nimport std/io\nmain! =\n  io.print!(match io.read_all!(io.stdin)\n    Ok(t) -> bytes.upper(t)\n    _ -> \"\")\n  3\n";
    assert_eq!(mush("echo ab | muru run up.muru; echo $?", &[("up.muru", count)]), "AB\n3\n");

    let o = mush(
        "muru check a.muru; echo $?; muru run b.muru; muru run c.muru; muru build no.muru; muru",
        &[
            ("a.muru", "main = 1 +\n"),
            ("b.muru", "main = 1\n"),
            ("c.muru", "import std/browser\nmain! = browser.clear!\n"),
        ],
    );
    for part in [
        "a.muru:1",
        "\n1\n",
        "b.muru has no `main!`",
        "from `browser`, which MuruOS doesn't have",
        "can't read no.muru",
        "usage: muru run",
    ] {
        assert!(o.contains(part), "{part}: {o}");
    }
}

/// Write a program, run it, and stop it.
#[test]
fn from_the_editor_to_the_program() {
    let program = "import std/io\n\nmain! =\n\tio.print!(\"it runs\\n\")\n_ = io.read_all!(io.stdin)\n()";
    let o = session(&format!("edit a.muru\n{program}{SAVE}{EXIT}muru run a.muru\n\x03echo $?"));
    assert!(o.contains("muru run a.muru\nit runs\n"), "{o}");
    assert!(o.ends_with("^C\nmuru:~$ echo $?\n130\n"), "{o}");
}

#[test]
fn links_and_times() {
    let o = run(&[
        "mkdir d; echo one > d/a; ln d/a b; ln -s d/a c; ln -s /home/d /tmp/e; echo two >> c; cat b /tmp/e/a",
        "ls -l | sed 's/ 20[0-9-]* [0-9:]* / /'; readlink c; stat b | grep Names",
        "test -L c && echo link; test -f c && echo file; ln -s nothing n; cat n; echo made > n; cat nothing",
        "ln -s loop loop; cat loop; find . -type l; cp c copied; test -L copied || echo copied",
        "rm -r /tmp/e; ls d; ln d/a /tmp/a; ln d x; mv d /tmp; cat /tmp/d/a; ls; rm b; cat /tmp/d/a | wc -l",
        "touch /tmp/new; mkdir /tmp/t; cp -rp /tmp/d /tmp/t; ls /tmp/t/d/",
    ]);
    let want = "one\ntwo\none\ntwo
-rw-r--r-- muru            8 b\nlrwxrwxrwx muru            3 c -> d/a\ndrwxr-xr-x muru            0 d/\nd/a\n Names: 2
link\nfile\ncat: n: No such file or directory\nmade
cat: loop: Too many levels of symbolic links\n./c\n./loop\n./n\ncopied
a\nln: /tmp/a: Cross-device link\nln: x: Is a directory\none\ntwo\nb\nc\ncopied\nloop\nn\nnothing\n      2\na\n";
    assert_eq!(o, want.replace("b\nc\ncopied\nloop\nn\nnothing", "b  c  copied  loop  n  nothing"));
}

#[test]
fn snapshots_and_copies() {
    let disk = [new_disk(32)];
    let on = |lines: &[&str]| machine(&["root", "/bin/mush", "-c", &lines.join("\n")], "", false, &[], &disk).0;
    let o = on(&[
        "echo one > a; fs snapshot /home@first; echo two > a; echo b > b; cat .snapshots/first/a; ls /home/.snapshots/first",
        "fs snapshot /home@second; rm a; cat .snapshots/second/a; fs back /home@first; fs back /home@second; cat a",
        "fs snapshots /home | sed 's/ .*//'; fs send /home@first > /tmp/1; fs send /home@second /home@first > /tmp/2",
        "fs receive /copy < /tmp/2; fs receive /copy < /tmp/1; cat /copy/a; ls /; fs receive /copy < /tmp/2; cat /copy/a /copy/b",
        "echo x > /copy/a; head -c 100 /tmp/1 > /tmp/3; fs receive /other < /tmp/3; ls /copy/.snapshots",
        "fs writable /copy; echo changed > /copy/a; cat /copy/a; fs receive /copy < /tmp/2",
        "fs clone /home@first /old; cat /old/a; fs remove /home@first; fs remove /old; fs remove /home@first; fs snapshots /home | wc -l",
        "fs create /small; fs quota /small 100K; seq 100000 > /small/x; fs | sed 's/  .*//'; fs scrub | cut -d , -f 2-; fs nope 2> /dev/null; echo $?",
    ]);
    let want = "one\na\ntwo
fs: /home@first: There are newer snapshots, which have to be removed first\ntwo
snapshot\n/home@first\n/home@second
fs: /copy: The stream has only changes, and there is no copy here that they are for\none\nbin/  copy/  dev/  etc/  home/  tmp/  usr/\ntwo\nb
mush: /copy/a: Read-only file system\nfs: /other: The stream is damaged, or its end is missing\nfirst/  second/
changed\nfs: /copy: It has this snapshot already
one\nfs: /home@first: Something still uses it\n      2
The output can't be written: Disk quota exceeded
";
    let (start, end) = o.split_at(want.len().min(o.len()));
    assert_eq!(start, want);
    assert!(
        end.contains("file system\n/\n") && end.contains(" 0 repaired, 0 damaged\n") && end.ends_with("\n2\n"),
        "{end}"
    );
    assert_eq!(on(&["cat a /copy/a /home/.snapshots/second/b"]), "two\nchanged\nb\n");
}

#[test]
fn a_scrub_in_steps() {
    let disk = [new_disk(64)];
    let on = |line: &str| machine(&["root", "/bin/mush", "-c", line], "", false, &[], &disk).0;
    let o = on("head -c 12000000 /dev/random > big; fs scrub > out & sleep 0.005; fs scrub; echo x > small; rm big; wait; cut -d , -f 2- out");
    assert!(o.ends_with(" 0 repaired, 0 damaged\n") && o.contains("fs: scrub: Another scrub is running\n"), "{o}");
}

#[test]
fn encrypted_file_systems() {
    let disk = [new_disk(32)];
    let on = |script: &str, keys: &str| machine(&["root", "/bin/mush", "-c", script], keys, false, &[], &disk).0;
    let o = on(
        &[
            "echo pass > /tmp/p; cp /tmp/p p; echo pass >> /tmp/p; fs create -e /safe < /tmp/p; echo hidden > /safe/a; fs | sed '1,2d; s/  .*  / /'",
            "fs snapshot /safe@one; fs lock /safe; ls /safe; cat /safe/a; ls /; fs | grep -c locked",
            "echo no | fs unlock /safe; fs unlock /safe < p; fs unlock /safe < /tmp/p; cat /safe/.snapshots/one/a",
            "fs encrypt /home < /tmp/p; ls; cat p; fs encrypt /home < /tmp/p; fs encrypt /; fs create -e /x < /dev/null",
        ]
        .join("\n"),
        "",
    );
    let want = "/ -
/home -
/safe encrypted
ls: /safe: Permission denied
cat: /safe/a: Permission denied
bin/  dev/  etc/  home/  safe/  tmp/  usr/
1
fs: /safe: The passphrase is wrong
hidden
p
pass
fs: /home: It is encrypted already
fs: /: The system starts from here, before anybody can give a passphrase
fs: /x: It needs a passphrase
";
    assert_eq!(o, want);
    // On a terminal it asks up to three times. The login shell does this by itself.
    let (o, _, _) = machine(&["/bin/mush"], "fs unlock /home\rno\rpasx\x7fs\rcat p\rexit\r", false, &[], &disk);
    assert!(o.contains("Passphrase for /home: \n") && !o.contains("pasx"), "{o}");
    assert!(o.contains("The passphrase is wrong") && o.contains("cat p\npass\n"), "{o}");
}

#[test]
fn programs_on_other_cores() {
    let count = "import std/bytes
import std/io
main! = io.print!(bytes.from_int(count(0, 0)) ++ \"\\n\")
count(i, sum) = if i == 30000000 then sum else count(i + 1, (sum + i) % 1000)
";
    let forever = "import std/bytes
import std/io
main! = io.print!(bytes.from_int(turn(0)))
turn(i) = if i < 0 then i else turn((i + 1) % 1000)
";
    // More programs than cores, and one that ends while it is on another core
    let o = start_with(
        &["/bin/mush", "-c", "muru build count.muru > /dev/null; muru build forever.muru > /dev/null; for i in 1 2 3; do ./count.wasm & done; wait; \
          ./forever.wasm & sleep 0.01; ps > ps; kill $!; wait $!; echo $?; ./count.wasm"],
        "",
        false,
        &[("count.muru", count), ("forever.muru", forever)],
    );
    assert_eq!(o.0, "0\n0\n0\n143\n0\n");
}
