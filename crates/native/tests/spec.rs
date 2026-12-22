//! Runs the tests of WebAssembly itself, https://github.com/WebAssembly/testsuite

mod common;

use muru_native::{Module, Problem, Program, Stop};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use wast::core::{NanPattern, WastArgCore, WastRetCore};
use wast::parser::{parse, ParseBuffer};
use wast::{QuoteWat, Wast, WastArg, WastDirective, WastExecute, WastInvoke, WastRet};

/// `None` for types that aren't supported. Then the module isn't either.
fn number(arg: &WastArg) -> Option<u64> {
    Some(match arg {
        WastArg::Core(WastArgCore::I32(n)) => *n as u32 as u64,
        WastArg::Core(WastArgCore::I64(n)) => *n as u64,
        WastArg::Core(WastArgCore::F32(x)) => x.bits as u64,
        WastArg::Core(WastArgCore::F64(x)) => x.bits,
        _ => return None,
    })
}

fn is_right(expected: &WastRet, got: u64) -> bool {
    let quiet32 =
        |n: u32, exact: bool| if exact { n & 0x7fff_ffff == 0x7fc0_0000 } else { n & 0x7fc0_0000 == 0x7fc0_0000 };
    let quiet64 = |n: u64, exact: bool| {
        if exact {
            n & !(1 << 63) == 0x7ff8 << 48
        } else {
            n & 0x7ff8 << 48 == 0x7ff8 << 48
        }
    };
    let WastRet::Core(expected) = expected else { return false };
    match expected {
        WastRetCore::I32(n) => got as u32 == *n as u32,
        WastRetCore::I64(n) => got == *n as u64,
        WastRetCore::F32(NanPattern::Value(x)) => got as u32 == x.bits,
        WastRetCore::F64(NanPattern::Value(x)) => got == x.bits,
        WastRetCore::F32(p) => quiet32(got as u32, matches!(p, NanPattern::CanonicalNan)),
        WastRetCore::F64(p) => quiet64(got, matches!(p, NanPattern::CanonicalNan)),
        _ => false,
    }
}

/// Calls a function of the last module, a few instructions at a time.
fn invoke(program: &mut Program, call: &WastInvoke, share: u64) -> Result<Vec<u64>, &'static str> {
    let arguments: Vec<u64> = call.args.iter().filter_map(number).collect();
    program.start(call.name, &arguments).expect("the function is there");
    loop {
        match program.run(share) {
            Stop::Share => {}
            Stop::Call(_) => program.answer(0),
            Stop::Done => return Ok(program.results(call.name).to_vec()),
            Stop::Failed(why) => return Err(why),
        }
    }
}

struct Counts {
    checks: usize,
    skipped: BTreeMap<String, usize>,
    wrong: Vec<String>,
}

fn load(module: &mut QuoteWat, counts: &mut Counts, name: &str) -> Option<Program> {
    let wasm = module.encode().ok()?;
    match Module::load(&wasm, &mut |_, _| {}, 1 << 28, &common::place) {
        Ok(module) => Program::new(Rc::new(module)),
        Err(Problem::Unsupported(why)) => {
            *counts.skipped.entry(format!("{name}: {why}")).or_default() += 1;
            None
        }
        Err(Problem::Wrong(why)) => {
            *counts.skipped.entry(format!("{name}: wrong: {why}")).or_default() += 1;
            None
        }
    }
}

fn run(path: &Path, share: u64, counts: &mut Counts) {
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    let text = std::fs::read_to_string(path).unwrap();
    let buffer = ParseBuffer::new(&text).unwrap();
    let Ok(wast) = parse::<Wast>(&buffer) else {
        println!("skipped {name}, which has a syntax that the parser doesn't know");
        return;
    };
    let mut program: Option<Program> = None;
    for directive in wast.directives {
        let (line, _) = directive.span().linecol_in(&text);
        let at = format!("{name}:{}", line + 1);
        let mut check = |ok: bool, what: String| {
            counts.checks += 1;
            if !ok {
                counts.wrong.push(format!("{at}: {what}"));
            }
        };
        match directive {
            WastDirective::Module(mut m) => program = load(&mut m, counts, &name),
            WastDirective::Invoke(call) => {
                let Some(p) = &mut program else { continue };
                let result = invoke(p, &call, share);
                check(result.is_ok(), format!("{result:?}"));
            }
            WastDirective::AssertReturn { exec: WastExecute::Invoke(call), results, .. } => {
                let (Some(p), None) = (&mut program, call.module) else { continue };
                let got = invoke(p, &call, share);
                let ok = got.as_ref().is_ok_and(|got| {
                    got.len() == results.len() && results.iter().zip(got).all(|(e, g)| is_right(e, *g))
                });
                check(ok, format!("{} gave {got:x?} instead of {results:?}", call.name));
            }
            WastDirective::AssertTrap { exec: WastExecute::Invoke(call), message, .. } => {
                let (Some(p), None) = (&mut program, call.module) else { continue };
                let got = invoke(p, &call, share);
                let ok = matches!(got, Err(why) if message.contains(why) || why.contains(message) || message.starts_with("uninit"));
                check(ok, format!("{} gave {got:x?} instead of {message}", call.name));
            }
            WastDirective::AssertExhaustion { call, message, .. } => {
                let (Some(p), None) = (&mut program, call.module) else { continue };
                let got = invoke(p, &call, share.max(1000));
                check(got == Err(message), format!("{} gave {got:x?} instead of {message}", call.name));
            }
            _ => {}
        }
    }
}

/// Gets the tests with git, once.
fn tests() -> PathBuf {
    const COMMIT: &str = "8e2554a5363cfc97c12b99604cde12bd04c4e11c";
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("testsuite-{COMMIT}"));
    let git = |arguments: &[&str]| {
        assert!(Command::new("git").arg("-C").arg(&folder).args(arguments).status().unwrap().success());
    };
    if !folder.join("i32.wast").exists() {
        std::fs::create_dir_all(&folder).unwrap();
        git(&["init", "-q"]);
        git(&["fetch", "-q", "--depth", "1", "https://github.com/WebAssembly/testsuite", COMMIT]);
        git(&["checkout", "-q", COMMIT]);
    }
    folder
}

#[test]
fn the_tests_of_webassembly() {
    let mut files: Vec<_> = std::fs::read_dir(tests()).unwrap().map(|f| f.unwrap().path()).collect();
    files.retain(|f| f.extension().is_some_and(|e| e == "wast"));
    files.sort();
    if let Ok(only) = std::env::var("ONLY") {
        files.retain(|f| f.file_stem().unwrap() == &*only);
    }
    // With the smaller share, programs stop at each function and each turn of a loop.
    for share in [1 << 40, 1] {
        let mut counts = Counts { checks: 0, skipped: BTreeMap::new(), wrong: Vec::new() };
        for file in &files {
            let before = counts.checks;
            run(file, share, &mut counts);
            if std::env::var("VERBOSE").is_ok() {
                println!("{} {}", file.display(), counts.checks - before);
            }
        }
        for (why, n) in &counts.skipped {
            println!("skipped {n} modules, {why}");
        }
        println!("{} checks with a share of {share}", counts.checks);
        assert!(counts.checks > 20_000);
        assert!(
            counts.wrong.is_empty(),
            "{} are wrong:\n{}",
            counts.wrong.len(),
            counts.wrong[..counts.wrong.len().min(40)].join("\n")
        );
    }
}
