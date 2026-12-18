//! mush, the MuruOS shell.
//!
//! Supports quoting, `$VAR`, `*`/`?` globs, `|`, `<`, `>`, `>>`, `;`, `&&`, `||` and a few builtins.
//! Pipelines run one stage after another, with each stage's output buffered as the next one's input.

use crate::host::Host;
use crate::tty::{self, History};
use crate::vfs::{FsError, NodeId, NodeType, Vfs, ROOT};
use crate::wasi::{self, Proc, RunError};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

pub struct Sys {
    pub fs: Vfs,
    pub host: Box<dyn Host>,
}

pub struct Shell {
    sys: Option<Sys>,
    engine: wasmi::Engine,
    cwd: NodeId,
    pub env: BTreeMap<String, String>,
    pub status: i32,
    history: History,
}

#[derive(Debug, PartialEq)]
enum Tok {
    Word { text: String, glob: bool },
    Op(&'static str),
}

#[derive(Default)]
struct Cmd {
    argv: Vec<String>,
    stdin: Option<String>,
    stdout: Option<(String, bool)>,
}

struct Output {
    status: i32,
    data: Vec<u8>,
}

impl Shell {
    pub fn new(fs: Vfs, host: Box<dyn Host>) -> Self {
        let mut env = BTreeMap::new();
        env.insert("PATH".to_string(), "/bin:/usr/bin".to_string());
        env.insert("HOME".to_string(), "/home".to_string());
        env.insert("USER".to_string(), "muru".to_string());
        env.insert("HOSTNAME".to_string(), "muruos".to_string());
        env.insert("TERM".to_string(), "ansi".to_string());
        let mut sh = Shell {
            sys: Some(Sys { fs, host }),
            engine: wasi::engine(),
            cwd: ROOT,
            env,
            status: 0,
            history: History::default(),
        };
        let home = sh.env["HOME"].clone();
        if let Ok(h) = sh.sys().fs.mkdir_p(ROOT, &home) {
            sh.cwd = h;
        }
        sh
    }

    fn sys(&mut self) -> &mut Sys {
        self.sys.as_mut().expect("system is lent to a running program")
    }

    pub fn fs(&mut self) -> &mut Vfs {
        &mut self.sys().fs
    }

    fn print(&mut self, s: &str) {
        self.sys().host.console_write(s.as_bytes());
    }

    pub fn prompt(&mut self) -> String {
        let cwd = self.cwd;
        let path = self.sys().fs.path_of(cwd);
        let home = self.env.get("HOME").cloned().unwrap_or_default();
        let shown = if path == home {
            "~".to_string()
        } else {
            path
        };
        format!("\x1b[1mmuru\x1b[0m:{shown}$ ")
    }

    /// The interactive loop. Never returns.
    pub fn run(&mut self) -> ! {
        loop {
            let prompt = self.prompt();
            self.print(&prompt);
            let mut history = core::mem::take(&mut self.history);
            let line = tty::read_line(&mut *self.sys().host, Some(&mut history));
            match line {
                Some(line) => {
                    history.push(&line);
                    self.history = history;
                    self.run_line(&line);
                }
                None => {
                    self.history = history;
                    self.print("\nUse `poweroff` to shut down.\n");
                }
            }
        }
    }

    /// Create `/bin/<applet>` stubs (`#!/bin/box`) for every applet the multicall binary at
    /// `/bin/box` lists with `--list`.
    pub fn install_multicall(&mut self) {
        let out = self.spawn(&["/bin/box".to_string(), "--list".to_string()], None, true);
        let list = String::from_utf8_lossy(&out.data).into_owned();
        let _ = self.sys().fs.mkdir_p(ROOT, "/bin");
        for name in list.lines().filter(|n| !n.is_empty()) {
            let path = format!("/bin/{name}");
            let _ = self.sys().fs.write_file(ROOT, &path, b"#!/bin/box\n");
        }
    }

    // --- parsing ---

    fn lookup_var(&self, name: &str) -> String {
        if name == "?" {
            return self.status.to_string();
        }
        self.env.get(name).cloned().unwrap_or_default()
    }

    #[allow(unused_assignments)]
    fn tokenize(&self, line: &str) -> Result<Vec<Tok>, String> {
        let mut toks = Vec::new();
        let mut chars = line.chars().peekable();
        let mut cur = String::new();
        let mut in_word = false;
        let mut glob = false;
        macro_rules! flush {
            () => {
                if in_word {
                    toks.push(Tok::Word { text: core::mem::take(&mut cur), glob });
                    in_word = false;
                    glob = false;
                }
            };
        }
        while let Some(c) = chars.next() {
            match c {
                ' ' | '\t' => flush!(),
                '#' if !in_word => break,
                '\\' => {
                    in_word = true;
                    cur.push(chars.next().ok_or("trailing backslash")?);
                }
                '\'' => {
                    in_word = true;
                    loop {
                        match chars.next() {
                            Some('\'') => break,
                            Some(c) => cur.push(c),
                            None => return Err("unterminated quote".to_string()),
                        }
                    }
                }
                '"' => {
                    in_word = true;
                    loop {
                        match chars.next() {
                            Some('"') => break,
                            Some('\\') => match chars.next() {
                                Some(c @ ('"' | '\\' | '$')) => cur.push(c),
                                Some(c) => {
                                    cur.push('\\');
                                    cur.push(c);
                                }
                                None => return Err("unterminated quote".to_string()),
                            },
                            Some('$') => self.expand_var(&mut chars, &mut cur),
                            Some(c) => cur.push(c),
                            None => return Err("unterminated quote".to_string()),
                        }
                    }
                }
                '$' => {
                    in_word = true;
                    self.expand_var(&mut chars, &mut cur);
                }
                '*' | '?' => {
                    in_word = true;
                    glob = true;
                    cur.push(c);
                }
                '|' | '&' | ';' | '<' | '>' => {
                    flush!();
                    let op = match (c, chars.peek()) {
                        ('|', Some('|')) => {
                            chars.next();
                            "||"
                        }
                        ('&', Some('&')) => {
                            chars.next();
                            "&&"
                        }
                        ('>', Some('>')) => {
                            chars.next();
                            ">>"
                        }
                        ('|', _) => "|",
                        (';', _) => ";",
                        ('<', _) => "<",
                        ('>', _) => ">",
                        _ => return Err("background jobs (&) are not supported".to_string()),
                    };
                    toks.push(Tok::Op(op));
                }
                c => {
                    in_word = true;
                    cur.push(c);
                }
            }
        }
        flush!();
        Ok(toks)
    }

    fn expand_var(&self, chars: &mut core::iter::Peekable<core::str::Chars>, out: &mut String) {
        let mut name = String::new();
        let braced = chars.peek() == Some(&'{');
        if braced {
            chars.next();
            for c in chars.by_ref() {
                if c == '}' {
                    break;
                }
                name.push(c);
            }
        } else if chars.peek() == Some(&'?') {
            chars.next();
            name.push('?');
        } else {
            while let Some(&c) = chars.peek() {
                if c.is_alphanumeric() || c == '_' {
                    name.push(c);
                    chars.next();
                } else {
                    break;
                }
            }
        }
        if name.is_empty() {
            out.push('$');
        } else {
            out.push_str(&self.lookup_var(&name));
        }
    }

    fn glob(&mut self, pattern: &str) -> Vec<String> {
        let (dir_part, pat) = match pattern.rfind('/') {
            Some(i) => (&pattern[..=i], &pattern[i + 1..]),
            None => ("", pattern),
        };
        let cwd = self.cwd;
        let fs = &self.sys().fs;
        let Ok(dir) = fs.resolve(cwd, if dir_part.is_empty() { "." } else { dir_part }) else {
            return Vec::new();
        };
        let mut out: Vec<String> = fs
            .list(dir)
            .unwrap_or_default()
            .into_iter()
            .filter(|(n, _)| (!n.starts_with('.') || pat.starts_with('.')) && glob_match(pat, n))
            .map(|(n, _)| format!("{dir_part}{n}"))
            .collect();
        out.sort();
        out
    }

    // --- execution ---

    /// Run one line of input. Errors are printed; the exit status is left in `self.status`.
    pub fn run_line(&mut self, line: &str) {
        let toks = match self.tokenize(line) {
            Ok(t) => t,
            Err(e) => {
                self.print(&format!("mush: {e}\n"));
                self.status = 2;
                return;
            }
        };
        // Split into pipelines separated by ; && ||.
        let mut pipeline: Vec<Tok> = Vec::new();
        let mut pending_op: &'static str = ";";
        let mut iter = toks.into_iter().peekable();
        loop {
            let tok = iter.next();
            match tok {
                Some(Tok::Op(op @ (";" | "&&" | "||"))) => {
                    self.run_guarded(pending_op, core::mem::take(&mut pipeline));
                    pending_op = op;
                }
                Some(t) => pipeline.push(t),
                None => {
                    self.run_guarded(pending_op, pipeline);
                    return;
                }
            }
        }
    }

    fn run_guarded(&mut self, op: &str, toks: Vec<Tok>) {
        if toks.is_empty() {
            return;
        }
        let go = match op {
            "&&" => self.status == 0,
            "||" => self.status != 0,
            _ => true,
        };
        if go {
            self.status = self.run_pipeline(toks);
        }
    }

    fn parse_pipeline(&mut self, toks: Vec<Tok>) -> Result<Vec<Cmd>, String> {
        let mut cmds = alloc::vec![Cmd::default()];
        let mut iter = toks.into_iter();
        while let Some(t) = iter.next() {
            match t {
                Tok::Op("|") => cmds.push(Cmd::default()),
                Tok::Op(op @ ("<" | ">" | ">>")) => {
                    let target = match iter.next() {
                        Some(Tok::Word { text, .. }) => text,
                        _ => return Err(format!("expected a file after `{op}`")),
                    };
                    let c = cmds.last_mut().unwrap();
                    if op == "<" {
                        c.stdin = Some(target);
                    } else {
                        c.stdout = Some((target, op == ">>"));
                    }
                }
                Tok::Op(op) => return Err(format!("unexpected `{op}`")),
                Tok::Word { text, glob } => {
                    let words = if glob {
                        let m = self.glob(&text);
                        if m.is_empty() { alloc::vec![text] } else { m }
                    } else {
                        alloc::vec![text]
                    };
                    cmds.last_mut().unwrap().argv.extend(words);
                }
            }
        }
        if cmds.iter().any(|c| c.argv.is_empty()) {
            return Err("empty command".to_string());
        }
        Ok(cmds)
    }

    fn run_pipeline(&mut self, toks: Vec<Tok>) -> i32 {
        let cmds = match self.parse_pipeline(toks) {
            Ok(c) => c,
            Err(e) => {
                self.print(&format!("mush: {e}\n"));
                return 2;
            }
        };
        let last = cmds.len() - 1;
        let mut input: Option<Vec<u8>> = None;
        let mut status = 0;
        for (i, cmd) in cmds.into_iter().enumerate() {
            if let Some(path) = &cmd.stdin {
                let cwd = self.cwd;
                let fs = &self.sys().fs;
                match fs.resolve(cwd, path).and_then(|n| fs.read_all(n).map(|d| d.to_vec())) {
                    Ok(d) => input = Some(d),
                    Err(e) => {
                        self.print(&format!("mush: {path}: {}\n", fs_msg(e)));
                        return 1;
                    }
                }
            }
            let capture = i != last || cmd.stdout.is_some();
            let out = self.run_cmd(&cmd.argv, input.take(), capture);
            status = out.status;
            if let Some((path, append)) = &cmd.stdout {
                if let Err(e) = self.write_out(path, &out.data, *append) {
                    self.print(&format!("mush: {path}: {}\n", fs_msg(e)));
                    return 1;
                }
            } else if capture {
                input = Some(out.data);
            }
        }
        status
    }

    fn write_out(&mut self, path: &str, data: &[u8], append: bool) -> Result<(), FsError> {
        let cwd = self.cwd;
        let fs = &mut self.sys().fs;
        if append {
            let (dir, name) = fs.resolve_parent(cwd, path)?;
            let id = match fs.resolve(dir, name) {
                Ok(id) => id,
                Err(FsError::NotFound) => fs.create_file(dir, name)?,
                Err(e) => return Err(e),
            };
            let end = fs.size(id);
            fs.write(id, end, data)?;
        } else {
            fs.write_file(cwd, path, data)?;
        }
        Ok(())
    }

    fn run_cmd(&mut self, argv: &[String], stdin: Option<Vec<u8>>, capture: bool) -> Output {
        let name = argv[0].as_str();
        if let Some(out) = self.builtin(name, &argv[1..]) {
            if capture {
                return out;
            }
            self.sys().host.console_write(&out.data);
            return Output { status: out.status, data: Vec::new() };
        }
        self.spawn(argv, stdin, capture)
    }

    fn find_program(&mut self, name: &str) -> Option<NodeId> {
        let cwd = self.cwd;
        let path = self.env.get("PATH").cloned().unwrap_or_default();
        let fs = &self.sys().fs;
        let is_file = |id: &NodeId| fs.node_type(*id) == NodeType::File;
        if name.contains('/') {
            return fs.resolve(cwd, name).ok().filter(is_file);
        }
        path.split(':')
            .filter_map(|d| fs.resolve(ROOT, d).ok())
            .filter_map(|d| fs.resolve(d, name).ok())
            .find(is_file)
    }

    fn spawn(&mut self, argv: &[String], stdin: Option<Vec<u8>>, capture: bool) -> Output {
        let fail = |sh: &mut Self, msg: String, status: i32| {
            sh.print(&format!("mush: {msg}\n"));
            Output { status, data: Vec::new() }
        };
        let Some(node) = self.find_program(&argv[0]) else {
            return fail(self, format!("{}: command not found", argv[0]), 127);
        };
        // A `#!` file runs its interpreter with the command name as argv[0].
        let mut image = match self.sys().fs.read_all(node) {
            Ok(d) => d.to_vec(),
            Err(e) => return fail(self, format!("{}: {}", argv[0], fs_msg(e)), 126),
        };
        let mut args: Vec<String> = argv.to_vec();
        for _ in 0..4 {
            if !image.starts_with(b"#!") {
                break;
            }
            let first = image.split(|&b| b == b'\n').next().unwrap_or(&[]);
            let interp = String::from_utf8_lossy(&first[2..]).trim().to_string();
            let cwd = self.cwd;
            let fs = &self.sys().fs;
            match fs.resolve(cwd, &interp).and_then(|n| fs.read_all(n).map(|d| d.to_vec())) {
                Ok(d) => image = d,
                Err(_) => return fail(self, format!("{}: bad interpreter {interp}", argv[0]), 126),
            }
        }
        // WASI has no working directory: programs resolve relative paths against $PWD themselves.
        let cwd = self.cwd;
        let pwd = self.sys().fs.path_of(cwd);
        self.env.insert("PWD".to_string(), pwd);
        let env: Vec<String> = self.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let sys = self.sys.take().expect("system available");
        let mut proc = Proc::new(sys.fs, sys.host, core::mem::take(&mut args), env);
        proc.stdin = stdin.map(|d| (d, 0));
        if capture {
            proc.stdout = Some(Vec::new());
        }
        let (mut proc, result) = wasi::run(&self.engine, &image, proc);
        let data = proc.stdout.take().unwrap_or_default();
        self.sys = Some(Sys { fs: proc.fs, host: proc.host });
        match result {
            Ok(code) => Output { status: code, data },
            Err(RunError::Load(e)) => {
                let o = fail(self, format!("{}: cannot run: {e}", argv[0]), 126);
                Output { data, ..o }
            }
            Err(RunError::Trap(e)) => {
                let o = fail(self, format!("{}: trapped: {e}", argv[0]), 134);
                Output { data, ..o }
            }
        }
    }

    // --- builtins ---

    fn builtin(&mut self, name: &str, args: &[String]) -> Option<Output> {
        let ok = |s: String| Output { status: 0, data: s.into_bytes() };
        let err = |s: String| Output { status: 1, data: format!("mush: {s}\n").into_bytes() };
        Some(match name {
            "cd" => {
                let target = args.first().cloned().or_else(|| self.env.get("HOME").cloned()).unwrap_or_else(|| "/".to_string());
                let cwd = self.cwd;
                let fs = &self.sys().fs;
                match fs.resolve(cwd, &target) {
                    Ok(id) if fs.node_type(id) == NodeType::Dir => {
                        self.cwd = id;
                        let p = self.sys().fs.path_of(id);
                        self.env.insert("PWD".to_string(), p);
                        ok(String::new())
                    }
                    Ok(_) => err(format!("cd: {target}: Not a directory")),
                    Err(e) => err(format!("cd: {target}: {}", fs_msg(e))),
                }
            }
            "pwd" => {
                let cwd = self.cwd;
                ok(format!("{}\n", self.sys().fs.path_of(cwd)))
            }
            "export" | "set" => {
                if args.is_empty() {
                    ok(self.env.iter().map(|(k, v)| format!("{k}={v}\n")).collect())
                } else {
                    for a in args {
                        match a.split_once('=') {
                            Some((k, v)) => {
                                self.env.insert(k.to_string(), v.to_string());
                            }
                            None => {
                                let v = self.lookup_var(a);
                                self.env.insert(a.clone(), v);
                            }
                        }
                    }
                    ok(String::new())
                }
            }
            "unset" => {
                for a in args {
                    self.env.remove(a);
                }
                ok(String::new())
            }
            "source" | "." => match args.first() {
                None => err("source: file name required".to_string()),
                Some(f) => {
                    let cwd = self.cwd;
                    let fs = &self.sys().fs;
                    match fs.resolve(cwd, f).and_then(|n| fs.read_all(n).map(|d| d.to_vec())) {
                        Ok(d) => {
                            for line in String::from_utf8_lossy(&d).lines() {
                                self.run_line(line);
                            }
                            Output { status: self.status, data: Vec::new() }
                        }
                        Err(e) => err(format!("source: {f}: {}", fs_msg(e))),
                    }
                }
            },
            "clear" => ok("\x1b[2J\x1b[H".to_string()),
            "true" => ok(String::new()),
            "false" => Output { status: 1, data: Vec::new() },
            "exit" => ok("mush: this is the login shell; use `poweroff` to shut down\n".to_string()),
            "poweroff" | "halt" | "shutdown" => {
                self.print("Powering off.\n");
                self.sys().host.shutdown()
            }
            "help" => ok(String::from(
                "mush builtins: cd pwd export set unset source clear true false poweroff help\n\
                 Everything else is a WASI program in /bin (try `ls /bin`).\n\
                 Syntax: quotes, $VAR, * ?, | < > >>, ; && ||\n",
            )),
            _ => return None,
        })
    }
}

fn fs_msg(e: FsError) -> &'static str {
    match e {
        FsError::NotFound => "No such file or directory",
        FsError::Exists => "File exists",
        FsError::NotDir => "Not a directory",
        FsError::IsDir => "Is a directory",
        FsError::NotEmpty => "Directory not empty",
        FsError::Invalid => "Invalid argument",
    }
}

fn glob_match(pat: &str, s: &str) -> bool {
    let (p, s): (Vec<char>, Vec<char>) = (pat.chars().collect(), s.chars().collect());
    fn go(p: &[char], s: &[char]) -> bool {
        match p.split_first() {
            None => s.is_empty(),
            Some(('*', rest)) => (0..=s.len()).any(|i| go(rest, &s[i..])),
            Some(('?', rest)) => !s.is_empty() && go(rest, &s[1..]),
            Some((c, rest)) => s.first() == Some(c) && go(rest, &s[1..]),
        }
    }
    go(&p, &s)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn globs() {
        assert!(glob_match("*.txt", "a.txt"));
        assert!(!glob_match("*.txt", "a.rs"));
        assert!(glob_match("a?c", "abc"));
        assert!(glob_match("*", ""));
    }
}
