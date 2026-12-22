//! The files that `pkg` installs programs from: a list, its signature, and the programs

pub use muru_crypto::sign::public;
use muru_crypto::sign::{sign, Checksum};

pub struct Package {
    pub name: String,
    pub version: String,
    /// What it does, in a few words
    pub about: String,
    pub wasm: Vec<u8>,
}

/// The files with their names. `date` has to be larger than the last time: `pkg` refuses a list that is older than one it
/// has seen. The list has a line for each program, with tabs between the name, the version, the file, its size, its
/// checksum, and what it does.
pub fn list(packages: Vec<Package>, date: u64, secret: &[u8; 32]) -> Vec<(String, Vec<u8>)> {
    let mut index = format!("MuruOS packages 1 {date}\n");
    let mut files = Vec::new();
    for Package { name, version, about, wasm } in packages {
        let mut sum = Checksum::default();
        sum.add(&wasm);
        let file = format!("{name}-{version}.wasm");
        index += &format!("{name}\t{version}\t{file}\t{}\t{}\t{about}\n", wasm.len(), sum.text());
        files.push((file, wasm));
    }
    files.push(("index.signature".into(), sign(index.as_bytes(), secret).into()));
    files.push(("index".into(), index.into()));
    files
}
