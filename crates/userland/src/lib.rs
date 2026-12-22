//! Makes the programs of MuruOS: those in `userland/`, which are written in Murulang, and the compiler, `crates/muru`.

pub mod packages;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Other names for programs, which look at the name that they were started by if it matters.
const ALIASES: &[(&str, &str)] = &[("[", "test"), ("halt", "poweroff"), ("shutdown", "poweroff")];

/// The Murulang compiler as WebAssembly. Cargo builds it in a folder of its own, because this can run while Cargo uses the
/// other one.
fn compiler() -> Result<Vec<u8>, String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let target = root.join("target/muru");
    let done = Command::new("cargo")
        .current_dir(&root)
        .args(["build", "--quiet", "--package", "muru", "--profile", "small", "--target", "wasm32-wasip1"])
        .arg("--target-dir")
        .arg(&target)
        .status();
    if !done.is_ok_and(|s| s.success()) {
        return Err("crates/muru can't be built. Is the target there? rustup target add wasm32-wasip1\n".into());
    }
    fs::read(target.join("wasm32-wasip1/small/muru.wasm")).map_err(|e| format!("muru.wasm: {e}\n"))
}

fn folder() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../userland")
}

/// The files of `/bin`: name and WebAssembly. Err has the errors and warnings, to print.
pub fn programs() -> Result<Vec<(String, Vec<u8>)>, String> {
    let folder = folder();
    let mut files: Vec<PathBuf> = fs::read_dir(&folder)
        .map_err(|e| format!("{}: {e}", folder.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "muru"))
        .collect();
    files.sort();
    let mut out = Vec::new();
    let mut problems = String::new();
    for file in &files {
        let source = fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
        let shown = file.strip_prefix(&folder).unwrap_or(file).display().to_string();
        let found = match murulang::compile(&source, &|name| fs::read(folder.join(name)).ok()) {
            Ok(o) => {
                out.push((file.file_stem().unwrap().to_string_lossy().into_owned(), o.wasm));
                o.warnings
            }
            Err(errors) => errors,
        };
        for d in found {
            problems += &(d.render(&shown, &source) + "\n\n");
        }
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    for (alias, name) in ALIASES {
        let program = out.iter().find(|p| p.0 == *name).ok_or(format!("there is no {name}.muru"))?.1.clone();
        out.push((alias.to_string(), program));
    }
    out.push(("muru".into(), compiler()?));
    out.sort();
    Ok(out)
}
