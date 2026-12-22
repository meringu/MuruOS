//! Makes the programs of MuruOS: those in `userland/`, which are written in Murulang, and the compiler, `crates/muru`. Some
//! are part of the system, in `/bin`. `pkg` installs the others.

pub mod packages;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Other names for programs, which look at the name that they were started by if it matters.
const ALIASES: &[(&str, &str)] = &[("[", "test"), ("halt", "poweroff"), ("shutdown", "poweroff")];

/// Programs in this repository that `pkg` installs: the package, what it does, and its programs
pub const PACKAGES: &[(&str, &str, &[&str])] = &[
    ("edit", "A text editor, which also starts Murulang programs if muru is installed", &["edit"]),
    ("muru", "The Murulang compiler, and the sources of these programs in /usr/src", &["muru"]),
    ("snake", "A game, played with the arrow keys", &["snake"]),
    ("sshd", "Lets users log in from other computers with SSH, and copy files", &["sshd", "sftp"]),
    ("web", "A web server that can also pass requests on to others", &["web"]),
];

/// The folder that a program is in once it is installed
pub fn folder_of(program: &str) -> &'static str {
    let is_packaged = PACKAGES.iter().any(|(_, _, programs)| programs.contains(&program));
    if is_packaged {
        "usr/bin"
    } else {
        "bin"
    }
}

/// Where a program is in the files of the system or its package. `env` is also where scripts for other systems look for it.
pub fn paths_of(program: &str) -> Vec<String> {
    let mut paths = vec![format!("{}/{program}", folder_of(program))];
    if program == "env" {
        paths.push("usr/bin/env".into());
    }
    paths
}

/// The files of the packages in `PACKAGES`, made from what `programs` gives. Their paths are below `/usr`.
pub fn own_packages(programs: &[(String, Vec<u8>)], version: &str) -> Vec<packages::Package> {
    let package = |&(name, about, wanted): &(&str, &str, &[&str])| {
        let program = |p: &&str| {
            let wasm = &programs.iter().find(|(name, _)| name == p).expect("the program was made").1;
            (format!("bin/{p}"), wasm.clone())
        };
        let mut files: Vec<_> = wanted.iter().map(program).collect();
        if name == "muru" {
            files.extend(sources(&folder(), "src"));
        }
        packages::Package { name: name.into(), version: version.into(), about: about.into(), files }
    };
    PACKAGES.iter().map(package).collect()
}

/// The Murulang files in a folder and those below it, with their paths in another one
fn sources(folder: &Path, to: &str) -> Vec<(String, Vec<u8>)> {
    let mut entries: Vec<PathBuf> = fs::read_dir(folder).unwrap().flatten().map(|e| e.path()).collect();
    entries.sort();
    let mut out = Vec::new();
    for path in entries {
        let name = format!("{to}/{}", path.file_name().unwrap().to_string_lossy());
        if path.is_dir() {
            out.extend(sources(&path, &name));
        } else if name.ends_with(".muru") {
            out.push((name, fs::read(path).unwrap()));
        }
    }
    out
}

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

/// All programs: name and WebAssembly. `folder_of` says where each belongs. Err has the errors and warnings, to print.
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
