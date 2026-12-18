//! `box`: one WASI binary, many tools. It picks the applet from argv[0]; /bin/<name> is a `#!/bin/box`
//! stub, so `ls` runs `box` with argv[0] = "ls".

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::exit;

type Applet = fn(&[String]) -> i32;

const APPLETS: &[(&str, Applet)] = &[
    ("basename", basename),
    ("cat", cat),
    ("cp", cp),
    ("cut", cut),
    ("date", date),
    ("dirname", dirname),
    ("du", du),
    ("echo", echo),
    ("env", env_),
    ("false", |_| 1),
    ("find", find),
    ("grep", grep),
    ("head", head),
    ("hostname", |_| out("muruos\n")),
    ("id", |_| out("uid=0(muru) gid=0(muru)\n")),
    ("ls", ls),
    ("mkdir", mkdir),
    ("mv", mv),
    ("nl", nl),
    ("printenv", printenv),
    ("rev", rev),
    ("rm", rm),
    ("rmdir", rmdir),
    ("seq", seq),
    ("sleep", sleep),
    ("sort", sort),
    ("stat", stat),
    ("tac", tac),
    ("tail", tail),
    ("tee", tee),
    ("test", test),
    ("[", test),
    ("touch", touch),
    ("tr", tr),
    ("true", |_| 0),
    ("uname", uname),
    ("uniq", uniq),
    ("wc", wc),
    ("whoami", |_| out("muru\n")),
    ("xxd", xxd),
    ("yes", yes),
];

fn main() {
    let args: Vec<String> = env::args().collect();
    let name = args.first().map(|a| a.rsplit('/').next().unwrap_or(a)).unwrap_or("box").to_string();
    let rest = if args.is_empty() { &[][..] } else { &args[1..] };
    if name == "box" {
        match rest.first().map(|s| s.as_str()) {
            Some("--list") => {
                for (n, _) in APPLETS {
                    println!("{n}");
                }
            }
            Some(n) => run(n, &rest[1..]),
            None => {
                println!("box applets:");
                for (n, _) in APPLETS {
                    print!(" {n}");
                }
                println!();
            }
        }
    } else {
        run(&name, rest);
    }
}

fn run(name: &str, args: &[String]) -> ! {
    match APPLETS.iter().find(|(n, _)| *n == name) {
        Some((_, f)) => {
            let code = f(args);
            let _ = io::stdout().flush();
            exit(code)
        }
        None => {
            eprintln!("box: unknown applet '{name}'");
            exit(127)
        }
    }
}

// --- helpers ---------------------------------------------------------------

fn out(s: &str) -> i32 {
    print!("{s}");
    0
}

fn fail(tool: &str, what: &str, e: impl std::fmt::Display) -> i32 {
    eprintln!("{tool}: {what}: {e}");
    1
}

/// Make a path absolute using $PWD, so the result does not depend on how libc resolves relative paths.
fn abs(p: &str) -> PathBuf {
    if p.starts_with('/') {
        return PathBuf::from(p);
    }
    let pwd = env::var("PWD").unwrap_or_else(|_| "/".into());
    Path::new(&pwd).join(p)
}

/// Split args into flags (`-abc`, each letter a flag), `-n NUM` style options handled by callers, and operands.
fn flags(args: &[String]) -> (String, Vec<String>) {
    let mut f = String::new();
    let mut rest = Vec::new();
    let mut done = false;
    for a in args {
        if !done && a == "--" {
            done = true;
        } else if !done && a.len() > 1 && a.starts_with('-') && !a[1..].starts_with(|c: char| c.is_ascii_digit()) {
            f.push_str(&a[1..]);
        } else {
            rest.push(a.clone());
        }
    }
    (f, rest)
}

/// Read all inputs (files, or stdin when none / "-"), calling `f` with each one's bytes.
fn inputs(tool: &str, files: &[String], mut f: impl FnMut(Vec<u8>)) -> i32 {
    let mut status = 0;
    if files.is_empty() {
        let mut buf = Vec::new();
        let _ = io::stdin().read_to_end(&mut buf);
        f(buf);
    }
    for p in files {
        if p == "-" {
            let mut buf = Vec::new();
            let _ = io::stdin().read_to_end(&mut buf);
            f(buf);
            continue;
        }
        match fs::read(abs(p)) {
            Ok(b) => f(b),
            Err(e) => status = fail(tool, p, e),
        }
    }
    status
}

fn text_inputs(tool: &str, files: &[String], mut f: impl FnMut(String)) -> i32 {
    inputs(tool, files, |b| f(String::from_utf8_lossy(&b).into_owned()))
}

fn lines_of(s: &str) -> Vec<&str> {
    let mut v: Vec<&str> = s.split('\n').collect();
    if v.last() == Some(&"") {
        v.pop();
    }
    v
}

fn num_opt(args: &[String], default: usize) -> (usize, Vec<String>) {
    let mut n = default;
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "-n" && i + 1 < args.len() {
            n = args[i + 1].parse().unwrap_or(default);
            i += 1;
        } else if a.len() > 1 && a.starts_with('-') && a[1..].chars().all(|c| c.is_ascii_digit()) {
            n = a[1..].parse().unwrap_or(default);
        } else {
            rest.push(a.clone());
        }
        i += 1;
    }
    (n, rest)
}

// --- applets ---------------------------------------------------------------

fn echo(args: &[String]) -> i32 {
    let (nl, args) = match args.first().map(|s| s.as_str()) {
        Some("-n") => (false, &args[1..]),
        _ => (true, args),
    };
    print!("{}", args.join(" "));
    if nl {
        println!();
    }
    0
}

fn cat(args: &[String]) -> i32 {
    let (_, files) = flags(args);
    inputs("cat", &files, |b| {
        let _ = io::stdout().write_all(&b);
    })
}

fn tac(args: &[String]) -> i32 {
    text_inputs("tac", args, |s| {
        for l in lines_of(&s).iter().rev() {
            println!("{l}");
        }
    })
}

fn rev(args: &[String]) -> i32 {
    text_inputs("rev", args, |s| {
        for l in lines_of(&s) {
            println!("{}", l.chars().rev().collect::<String>());
        }
    })
}

fn nl(args: &[String]) -> i32 {
    let mut n = 0;
    text_inputs("nl", args, |s| {
        for l in lines_of(&s) {
            n += 1;
            println!("{n:6}\t{l}");
        }
    })
}

fn head(args: &[String]) -> i32 {
    let (n, files) = num_opt(args, 10);
    text_inputs("head", &files, |s| {
        for l in lines_of(&s).into_iter().take(n) {
            println!("{l}");
        }
    })
}

fn tail(args: &[String]) -> i32 {
    let (n, files) = num_opt(args, 10);
    text_inputs("tail", &files, |s| {
        let l = lines_of(&s);
        for x in &l[l.len().saturating_sub(n)..] {
            println!("{x}");
        }
    })
}

fn wc(args: &[String]) -> i32 {
    let (f, files) = flags(args);
    let all = f.is_empty();
    let (mut tl, mut tw, mut tb) = (0, 0, 0);
    let named = !files.is_empty();
    let mut names = files.clone().into_iter();
    let status = inputs("wc", &files, |b| {
        let l = b.iter().filter(|&&c| c == b'\n').count();
        let w = String::from_utf8_lossy(&b).split_whitespace().count();
        tl += l;
        tw += w;
        tb += b.len();
        print_wc(&f, all, l, w, b.len(), names.next().filter(|_| named));
    });
    if files.len() > 1 {
        print_wc(&f, all, tl, tw, tb, Some("total".into()));
    }
    status
}

fn print_wc(f: &str, all: bool, l: usize, w: usize, b: usize, name: Option<String>) {
    let mut parts = Vec::new();
    if all || f.contains('l') {
        parts.push(format!("{l:7}"));
    }
    if all || f.contains('w') {
        parts.push(format!("{w:7}"));
    }
    if all || f.contains('c') {
        parts.push(format!("{b:7}"));
    }
    if let Some(n) = name {
        parts.push(n);
    }
    println!("{}", parts.join(" "));
}

fn sort(args: &[String]) -> i32 {
    let (f, files) = flags(args);
    let mut all = Vec::new();
    let status = text_inputs("sort", &files, |s| all.extend(lines_of(&s).into_iter().map(String::from)));
    if f.contains('n') {
        all.sort_by(|a, b| {
            let (x, y) = (a.trim().parse::<f64>().unwrap_or(0.0), b.trim().parse::<f64>().unwrap_or(0.0));
            x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal).then(a.cmp(b))
        });
    } else {
        all.sort();
    }
    if f.contains('r') {
        all.reverse();
    }
    if f.contains('u') {
        all.dedup();
    }
    for l in all {
        println!("{l}");
    }
    status
}

fn uniq(args: &[String]) -> i32 {
    let (f, files) = flags(args);
    text_inputs("uniq", &files, |s| {
        let mut groups: Vec<(&str, usize)> = Vec::new();
        for l in lines_of(&s) {
            match groups.last_mut() {
                Some((p, n)) if *p == l => *n += 1,
                _ => groups.push((l, 1)),
            }
        }
        for (l, n) in groups {
            if f.contains('d') && n < 2 {
                continue;
            }
            if f.contains('c') {
                println!("{n:7} {l}");
            } else {
                println!("{l}");
            }
        }
    })
}

fn tr(args: &[String]) -> i32 {
    let (f, rest) = flags(args);
    let expand = |s: &str| -> Vec<char> {
        let s = s.replace("\\n", "\n").replace("\\t", "\t").replace("\\\\", "\\");
        let c: Vec<char> = s.chars().collect();
        let mut v = Vec::new();
        let mut i = 0;
        while i < c.len() {
            if i + 2 < c.len() && c[i + 1] == '-' {
                for x in c[i]..=c[i + 2] {
                    v.push(x);
                }
                i += 3;
            } else {
                v.push(c[i]);
                i += 1;
            }
        }
        v
    };
    let Some(set1) = rest.first().map(|s| expand(s)) else {
        eprintln!("tr: missing operand");
        return 1;
    };
    let set2 = rest.get(1).map(|s| expand(s)).unwrap_or_default();
    text_inputs("tr", &[], |s| {
        let mut o = String::new();
        for c in s.chars() {
            match set1.iter().position(|&x| x == c) {
                Some(_) if f.contains('d') => {}
                Some(i) if !set2.is_empty() => o.push(*set2.get(i).unwrap_or(set2.last().unwrap())),
                _ => o.push(c),
            }
        }
        print!("{o}");
    })
}

fn cut(args: &[String]) -> i32 {
    let (mut delim, mut fields, mut chars, mut files) = ('\t', None, None, Vec::new());
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let val = |a: &str, i: &mut usize| -> String {
            if a.len() > 2 {
                a[2..].to_string()
            } else {
                *i += 1;
                args.get(*i).cloned().unwrap_or_default()
            }
        };
        if a.starts_with("-d") {
            delim = val(a, &mut i).chars().next().unwrap_or('\t');
        } else if a.starts_with("-f") {
            fields = Some(val(a, &mut i));
        } else if a.starts_with("-c") {
            chars = Some(val(a, &mut i));
        } else {
            files.push(a.clone());
        }
        i += 1;
    }
    let spec = fields.clone().or(chars.clone()).unwrap_or_default();
    let ranges: Vec<(usize, usize)> = spec
        .split(',')
        .filter_map(|r| match r.split_once('-') {
            Some((a, b)) => Some((a.parse().unwrap_or(1), b.parse().unwrap_or(usize::MAX))),
            None => r.parse().ok().map(|n| (n, n)),
        })
        .collect();
    let want = |n: usize| ranges.iter().any(|&(a, b)| n >= a && n <= b);
    text_inputs("cut", &files, |s| {
        for l in lines_of(&s) {
            if fields.is_some() {
                let sel: Vec<&str> = l.split(delim).enumerate().filter(|(i, _)| want(i + 1)).map(|(_, p)| p).collect();
                println!("{}", sel.join(&delim.to_string()));
            } else {
                println!("{}", l.chars().enumerate().filter(|(i, _)| want(i + 1)).map(|(_, c)| c).collect::<String>());
            }
        }
    })
}

fn tee(args: &[String]) -> i32 {
    let (f, files) = flags(args);
    let mut data = Vec::new();
    let _ = io::stdin().read_to_end(&mut data);
    let _ = io::stdout().write_all(&data);
    let mut status = 0;
    for p in files {
        let r = if f.contains('a') {
            fs::OpenOptions::new().create(true).append(true).open(abs(&p)).and_then(|mut h| h.write_all(&data))
        } else {
            fs::write(abs(&p), &data)
        };
        if let Err(e) = r {
            status = fail("tee", &p, e);
        }
    }
    status
}

/// A small regex-free grep: fixed substrings by default, `^` / `$` anchors, `.` and `*` wildcards-light via glob.
fn grep(args: &[String]) -> i32 {
    let (f, rest) = flags(args);
    let Some(pat) = rest.first().cloned() else {
        eprintln!("usage: grep [-ivnc] PATTERN [FILE...]");
        return 2;
    };
    let files = &rest[1..];
    let ci = f.contains('i');
    let pat_cmp = if ci { pat.to_lowercase() } else { pat.clone() };
    let many = files.len() > 1;
    let mut any = false;
    let mut idx = 0;
    let names: Vec<String> = files.to_vec();
    let status = text_inputs("grep", files, |s| {
        let name = names.get(idx).cloned();
        idx += 1;
        let mut count = 0;
        for (n, l) in lines_of(&s).into_iter().enumerate() {
            let hay = if ci { l.to_lowercase() } else { l.to_string() };
            let hit = matches(&pat_cmp, &hay) != f.contains('v');
            if hit {
                any = true;
                count += 1;
                if !f.contains('c') {
                    let prefix = if many { format!("{}:", name.clone().unwrap_or_default()) } else { String::new() };
                    if f.contains('n') {
                        println!("{prefix}{}:{l}", n + 1);
                    } else {
                        println!("{prefix}{l}");
                    }
                }
            }
        }
        if f.contains('c') {
            println!("{count}");
        }
    });
    if status != 0 {
        2
    } else if any {
        0
    } else {
        1
    }
}

/// Matches `pat` anywhere in `s`, supporting `^`, `$`, `.` and `X*`.
fn matches(pat: &str, s: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let s: Vec<char> = s.chars().collect();
    fn here(p: &[char], s: &[char]) -> bool {
        match p {
            [] => true,
            ['$'] => s.is_empty(),
            [c, '*', rest @ ..] => {
                let mut i = 0;
                loop {
                    if here(rest, &s[i..]) {
                        return true;
                    }
                    if i < s.len() && (*c == '.' || s[i] == *c) {
                        i += 1;
                    } else {
                        return false;
                    }
                }
            }
            [c, rest @ ..] => !s.is_empty() && (*c == '.' || s[0] == *c) && here(rest, &s[1..]),
        }
    }
    if let Some(rest) = p.strip_prefix(&['^']) {
        return here(rest, &s);
    }
    (0..=s.len()).any(|i| here(&p, &s[i..]))
}

fn seq(args: &[String]) -> i32 {
    let n: Vec<i64> = args.iter().filter_map(|a| a.parse().ok()).collect();
    let (a, step, b) = match n.as_slice() {
        [b] => (1, 1, *b),
        [a, b] => (*a, 1, *b),
        [a, s, b] if *s != 0 => (*a, *s, *b),
        _ => {
            eprintln!("usage: seq [FIRST [INCREMENT]] LAST");
            return 1;
        }
    };
    let mut i = a;
    while (step > 0 && i <= b) || (step < 0 && i >= b) {
        println!("{i}");
        i += step;
    }
    0
}

fn yes(args: &[String]) -> i32 {
    let s = if args.is_empty() { "y".to_string() } else { args.join(" ") };
    let mut o = io::stdout().lock();
    loop {
        if writeln!(o, "{s}").is_err() {
            return 0;
        }
    }
}

fn sleep(args: &[String]) -> i32 {
    let secs: f64 = args.first().and_then(|a| a.parse().ok()).unwrap_or(0.0);
    std::thread::sleep(std::time::Duration::from_secs_f64(secs));
    0
}

fn date(_: &[String]) -> i32 {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (days, rem) = (secs / 86400, secs % 86400);
    // Civil-from-days (Howard Hinnant).
    let z = days as i64 + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + (m <= 2) as i64;
    println!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC", rem / 3600, rem % 3600 / 60, rem % 60);
    0
}

fn uname(args: &[String]) -> i32 {
    let (f, _) = flags(args);
    if f.contains('a') {
        println!("MuruOS muruos 0.2 wasi {}", std::env::consts::ARCH);
    } else {
        println!("MuruOS");
    }
    0
}

fn env_(_: &[String]) -> i32 {
    for (k, v) in env::vars() {
        println!("{k}={v}");
    }
    0
}

fn printenv(args: &[String]) -> i32 {
    match args.first() {
        None => env_(&[]),
        Some(k) => match env::var(k) {
            Ok(v) => out(&format!("{v}\n")),
            Err(_) => 1,
        },
    }
}

fn basename(args: &[String]) -> i32 {
    let Some(p) = args.first() else { return 1 };
    let mut b = p.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string();
    if b.is_empty() && p.starts_with('/') {
        b = "/".into();
    }
    if let Some(suf) = args.get(1) {
        if b.len() > suf.len() {
            if let Some(s) = b.strip_suffix(suf.as_str()) {
                b = s.to_string();
            }
        }
    }
    println!("{b}");
    0
}

fn dirname(args: &[String]) -> i32 {
    let Some(p) = args.first() else { return 1 };
    let t = p.trim_end_matches('/');
    println!("{}", match t.rfind('/') {
        Some(0) => "/",
        Some(i) => &t[..i],
        None => ".",
    });
    0
}

fn mkdir(args: &[String]) -> i32 {
    let (f, dirs) = flags(args);
    let mut status = 0;
    for d in dirs {
        let r = if f.contains('p') { fs::create_dir_all(abs(&d)) } else { fs::create_dir(abs(&d)) };
        if let Err(e) = r {
            status = fail("mkdir", &d, e);
        }
    }
    status
}

fn rmdir(args: &[String]) -> i32 {
    let mut status = 0;
    for d in args {
        if let Err(e) = fs::remove_dir(abs(d)) {
            status = fail("rmdir", d, e);
        }
    }
    status
}

fn rm(args: &[String]) -> i32 {
    let (f, files) = flags(args);
    let mut status = 0;
    for p in files {
        let path = abs(&p);
        let r = match fs::metadata(&path) {
            Ok(m) if m.is_dir() && (f.contains('r') || f.contains('R')) => fs::remove_dir_all(&path),
            Ok(m) if m.is_dir() => {
                status = fail("rm", &p, "is a directory");
                continue;
            }
            Ok(_) => fs::remove_file(&path),
            Err(_) if f.contains('f') => continue,
            Err(e) => Err(e),
        };
        if let Err(e) = r {
            status = fail("rm", &p, e);
        }
    }
    status
}

fn touch(args: &[String]) -> i32 {
    let mut status = 0;
    for p in args {
        let path = abs(p);
        if path.exists() {
            continue;
        }
        if let Err(e) = fs::write(&path, b"") {
            status = fail("touch", p, e);
        }
    }
    status
}

fn copy_tree(from: &Path, to: &Path, recursive: bool) -> io::Result<()> {
    if from.is_dir() {
        if !recursive {
            return Err(io::Error::new(io::ErrorKind::Other, "is a directory (use -r)"));
        }
        fs::create_dir_all(to)?;
        for e in fs::read_dir(from)? {
            let e = e?;
            copy_tree(&e.path(), &to.join(e.file_name()), true)?;
        }
        Ok(())
    } else {
        fs::write(to, fs::read(from)?)
    }
}

fn dest_for(src: &str, dst: &Path) -> PathBuf {
    if dst.is_dir() {
        dst.join(Path::new(src.trim_end_matches('/')).file_name().unwrap_or_default())
    } else {
        dst.to_path_buf()
    }
}

fn cp(args: &[String]) -> i32 {
    let (f, ops) = flags(args);
    if ops.len() < 2 {
        eprintln!("usage: cp [-r] SRC... DEST");
        return 1;
    }
    let dst = abs(ops.last().unwrap());
    let mut status = 0;
    for s in &ops[..ops.len() - 1] {
        if let Err(e) = copy_tree(&abs(s), &dest_for(s, &dst), f.contains('r') || f.contains('R')) {
            status = fail("cp", s, e);
        }
    }
    status
}

fn mv(args: &[String]) -> i32 {
    let (_, ops) = flags(args);
    if ops.len() < 2 {
        eprintln!("usage: mv SRC... DEST");
        return 1;
    }
    let dst = abs(ops.last().unwrap());
    let mut status = 0;
    for s in &ops[..ops.len() - 1] {
        if let Err(e) = fs::rename(abs(s), dest_for(s, &dst)) {
            status = fail("mv", s, e);
        }
    }
    status
}

fn human(n: u64) -> String {
    if n < 1024 {
        format!("{n}")
    } else if n < 1024 * 1024 {
        format!("{:.1}K", n as f64 / 1024.0)
    } else {
        format!("{:.1}M", n as f64 / 1048576.0)
    }
}

fn ls(args: &[String]) -> i32 {
    let (f, mut targets) = flags(args);
    if targets.is_empty() {
        targets.push(".".into());
    }
    let (long, all, one, hum) = (f.contains('l'), f.contains('a'), f.contains('1') || !io::stdout().is_terminal(), f.contains('h'));
    let mut status = 0;
    let multi = targets.len() > 1;
    for (i, t) in targets.iter().enumerate() {
        let path = abs(t);
        let meta = match fs::metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                status = fail("ls", t, e);
                continue;
            }
        };
        let mut entries: Vec<(String, bool, u64)> = Vec::new();
        if meta.is_dir() {
            if multi {
                if i > 0 {
                    println!();
                }
                println!("{t}:");
            }
            match fs::read_dir(&path) {
                Ok(rd) => {
                    for e in rd.flatten() {
                        let name = e.file_name().to_string_lossy().into_owned();
                        if !all && name.starts_with('.') {
                            continue;
                        }
                        let m = e.metadata().ok();
                        entries.push((name, m.as_ref().is_some_and(|m| m.is_dir()), m.map_or(0, |m| m.len())));
                    }
                }
                Err(e) => {
                    status = fail("ls", t, e);
                    continue;
                }
            }
        } else {
            entries.push((t.clone(), false, meta.len()));
        }
        entries.sort();
        if long {
            for (n, d, s) in &entries {
                let size = if hum { human(*s) } else { s.to_string() };
                println!("{} {:>8} {}{}", if *d { "d" } else { "-" }, size, n, if *d { "/" } else { "" });
            }
        } else {
            let names: Vec<String> = entries.iter().map(|(n, d, _)| if *d { format!("{n}/") } else { n.clone() }).collect();
            println!("{}", names.join(if one { "\n" } else { "  " }));
        }
    }
    status
}

fn stat(args: &[String]) -> i32 {
    let mut status = 0;
    for p in args {
        match fs::metadata(abs(p)) {
            Ok(m) => println!("  File: {p}\n  Size: {}\n  Type: {}", m.len(), if m.is_dir() { "directory" } else { "regular file" }),
            Err(e) => status = fail("stat", p, e),
        }
    }
    status
}

fn walk(dir: &Path, shown: &str, f: &mut dyn FnMut(&Path, &str, &fs::Metadata)) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut es: Vec<_> = rd.flatten().collect();
    es.sort_by_key(|e| e.file_name());
    for e in es {
        let name = e.file_name().to_string_lossy().into_owned();
        let shown_path = if shown == "/" { format!("/{name}") } else { format!("{shown}/{name}") };
        if let Ok(m) = e.metadata() {
            f(&e.path(), &shown_path, &m);
            if m.is_dir() {
                walk(&e.path(), &shown_path, f);
            }
        }
    }
}

fn find(args: &[String]) -> i32 {
    let mut start = ".".to_string();
    let mut name_pat: Option<String> = None;
    let mut want_type: Option<char> = None;
    let mut i = 0;
    if let Some(a) = args.first() {
        if !a.starts_with('-') {
            start = a.clone();
            i = 1;
        }
    }
    while i < args.len() {
        match args[i].as_str() {
            "-name" => {
                name_pat = args.get(i + 1).cloned();
                i += 1;
            }
            "-type" => {
                want_type = args.get(i + 1).and_then(|s| s.chars().next());
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    let ok = |shown: &str, m: &fs::Metadata| -> bool {
        let base = shown.rsplit('/').next().unwrap_or(shown);
        name_pat.as_ref().is_none_or(|p| glob(p, base)) && want_type.is_none_or(|t| (t == 'd') == m.is_dir())
    };
    if let Ok(m) = fs::metadata(abs(&start)) {
        if ok(&start, &m) {
            println!("{start}");
        }
    } else {
        return fail("find", &start, "No such file or directory");
    }
    walk(&abs(&start), &start, &mut |_, shown, m| {
        if ok(shown, m) {
            println!("{shown}");
        }
    });
    0
}

fn glob(p: &str, s: &str) -> bool {
    let (p, s): (Vec<char>, Vec<char>) = (p.chars().collect(), s.chars().collect());
    fn go(p: &[char], s: &[char]) -> bool {
        match p.split_first() {
            None => s.is_empty(),
            Some(('*', r)) => (0..=s.len()).any(|i| go(r, &s[i..])),
            Some(('?', r)) => !s.is_empty() && go(r, &s[1..]),
            Some((c, r)) => s.first() == Some(c) && go(r, &s[1..]),
        }
    }
    go(&p, &s)
}

fn du(args: &[String]) -> i32 {
    let (f, mut t) = flags(args);
    if t.is_empty() {
        t.push(".".into());
    }
    let mut sizes: BTreeMap<String, u64> = BTreeMap::new();
    for p in &t {
        let mut total = 0;
        walk(&abs(p), p, &mut |_, _, m| {
            if !m.is_dir() {
                total += m.len();
            }
        });
        sizes.insert(p.clone(), total);
    }
    for (p, s) in sizes {
        println!("{}\t{p}", if f.contains('h') { human(s) } else { s.to_string() });
    }
    0
}

fn xxd(args: &[String]) -> i32 {
    inputs("xxd", args, |b| {
        for (i, chunk) in b.chunks(16).enumerate() {
            let hex: Vec<String> = chunk.chunks(2).map(|p| p.iter().map(|x| format!("{x:02x}")).collect::<String>()).collect();
            let asc: String = chunk.iter().map(|&c| if (0x20..0x7f).contains(&c) { c as char } else { '.' }).collect();
            println!("{:08x}: {:<39}  {asc}", i * 16, hex.join(" "));
        }
    })
}

fn test(args: &[String]) -> i32 {
    let mut a: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    if a.last() == Some(&"]") {
        a.pop();
    }
    let neg = a.first() == Some(&"!");
    if neg {
        a.remove(0);
    }
    let r = match a.as_slice() {
        [] => false,
        [s] => !s.is_empty(),
        ["-e", p] => abs(p).exists(),
        ["-f", p] => abs(p).is_file(),
        ["-d", p] => abs(p).is_dir(),
        ["-z", s] => s.is_empty(),
        ["-n", s] => !s.is_empty(),
        [x, "=" | "==", y] => x == y,
        [x, "!=", y] => x != y,
        [x, op, y] => {
            let (x, y) = (x.parse::<i64>().unwrap_or(0), y.parse::<i64>().unwrap_or(0));
            match *op {
                "-eq" => x == y,
                "-ne" => x != y,
                "-lt" => x < y,
                "-le" => x <= y,
                "-gt" => x > y,
                "-ge" => x >= y,
                _ => false,
            }
        }
        _ => false,
    };
    if r != neg { 0 } else { 1 }
}

#[allow(dead_code)]
fn _unused(_: &dyn BufRead) {}
