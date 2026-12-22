//! `muru`: the Murulang compiler, and the one program of MuruOS that is written in Rust.

use std::hash::BuildHasher;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::{env, fs};

const USAGE: &str = "\
usage: muru run FILE.muru [ARGS...]         compile a program and start it
       muru build FILE.muru [-o OUT.wasm]   compile a program to a file
       muru check FILE.muru                 look for errors only";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["run", file, ref rest @ ..] => run(file, rest),
        ["build", file] => build(file, &Path::new(file).with_extension("wasm").to_string_lossy()),
        ["build", file, "-o", out] | ["build", "-o", out, file] => build(file, out),
        ["check", file] => compile(file).map(|_| 0),
        // A file that starts with `#!/usr/bin/env muru`
        [file, ref rest @ ..] if path(file).is_file() => run(file, rest),
        _ => Err(USAGE.to_string()),
    };
    match result {
        Ok(status) => ExitCode::from(status),
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

/// WASI has no current folder, so relative paths start at `$PWD`.
fn path(name: &str) -> PathBuf {
    Path::new(&env::var("PWD").unwrap_or("/".into())).join(name)
}

fn compile(file: &str) -> Result<murulang::Output, String> {
    let source = fs::read_to_string(path(file)).map_err(|e| format!("can't read {file}: {e}"))?;
    let folder = path(file).parent().map(PathBuf::from).unwrap_or_default();
    let show =
        |found: &[murulang::diag::Diag]| found.iter().map(|d| d.render(file, &source)).collect::<Vec<_>>().join("\n\n");
    let out = murulang::compile(&source, &|name| fs::read(folder.join(name)).ok()).map_err(|e| show(&e))?;
    if !out.warnings.is_empty() {
        eprintln!("{}\n", show(&out.warnings));
    }
    Ok(out)
}

fn build(file: &str, out: &str) -> Result<u8, String> {
    let wasm = compile(file)?.wasm;
    if path(out) == path(file) {
        return Err(format!("{file} would overwrite itself"));
    }
    fs::write(path(out), &wasm).map_err(|e| format!("can't write {out}: {e}"))?;
    println!("{out}: {} bytes", wasm.len());
    Ok(0)
}

fn run(file: &str, args: &[&str]) -> Result<u8, String> {
    let out = compile(file)?;
    if let Some(need) = out.needs.iter().find(|n| n.module != "wasi_snapshot_preview1" && n.module != "muruos") {
        return Err(format!("{file} uses `{}` from `{}`, which MuruOS doesn't have", need.field, need.module));
    }
    if !out.exports.iter().any(|(name, _)| name == "main!") {
        return Err(format!("{file} has no `main!`, which is what starts"));
    }
    // The kernel starts programs from files.
    let place = format!("/tmp/muru-{:x}", std::collections::hash_map::RandomState::new().hash_one(file));
    fs::write(&place, &out.wasm).map_err(|e| format!("can't write {place}: {e}"))?;
    let args: String = [file].iter().chain(args).map(|a| format!("{a}\0")).collect();
    let environment: String = env::vars().map(|(name, value)| format!("{name}={value}\0")).collect();
    let started = muruos::spawn(&place, &args, &environment);
    let _ = fs::remove_file(&place);
    match started {
        Ok(program) => Ok(muruos::wait(program) as u8),
        Err(why) => Err(format!("{file} can't be started: error {why}")),
    }
}

/// The functions that MuruOS has besides WASI
mod muruos {
    #[link(wasm_import_module = "muruos")]
    #[cfg(target_arch = "wasm32")]
    unsafe extern "C" {
        #[link_name = "spawn"]
        fn host_spawn(
            path: *const u8,
            path_len: usize,
            args: *const u8,
            args_len: usize,
            environment: *const u8,
            environment_len: usize,
            input: i32,
            output: i32,
            errors: i32,
            behind: i32,
        ) -> i32;
        #[link_name = "wait"]
        fn host_wait(program: i32, how: i32) -> i32;
    }

    /// Starts a program on the same console or pipes as this one. Gives its number, or the number of the problem.
    #[cfg(target_arch = "wasm32")]
    pub fn spawn(path: &str, args: &str, environment: &str) -> Result<i32, i32> {
        let program = unsafe {
            host_spawn(
                path.as_ptr(),
                path.len(),
                args.as_ptr(),
                args.len(),
                environment.as_ptr(),
                environment.len(),
                0,
                1,
                2,
                0,
            )
        };
        if program >= 0 {
            Ok(program)
        } else {
            Err(-program)
        }
    }

    #[cfg(target_arch = "wasm32")]
    pub fn wait(program: i32) -> i32 {
        unsafe { host_wait(program, 0) }
    }

    // Only so that `cargo clippy --workspace` can look at this crate
    #[cfg(not(target_arch = "wasm32"))]
    pub fn spawn(_: &str, _: &str, _: &str) -> Result<i32, i32> {
        Err(0)
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub fn wait(_: i32) -> i32 {
        0
    }
}
