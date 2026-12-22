//! The files that `pkg` installs programs from: a list, its signature, and an archive for each package

pub use muru_crypto::sign::public;
use muru_crypto::sign::{sign, Checksum};

pub struct Package {
    pub name: String,
    pub version: String,
    /// What it does, in a few words
    pub about: String,
    /// Paths below `/usr`, such as `bin/rg`, and contents
    pub files: Vec<(String, Vec<u8>)>,
}

/// The files with their names. `date` has to be larger than the last time: `pkg` refuses a list that is older than one it
/// has seen. The list has a line for each package, with tabs between the name, the version, the file, its size, its
/// checksum, and what it does.
///
/// The start of the checksum is in the name of the file. So a new list never comes with an old file that something between
/// the server and `pkg` has kept.
pub fn list(packages: Vec<Package>, date: u64, secret: &[u8; 32]) -> Vec<(String, Vec<u8>)> {
    let mut index = format!("MuruOS packages 2 {date}\n");
    let mut out = Vec::new();
    for Package { name, version, about, files } in packages {
        let mut tar = Vec::new();
        files.iter().for_each(|(path, data)| tar_entry(&mut tar, path, data, false));
        tar.extend([0; 1024]);
        let mut sum = Checksum::default();
        sum.add(&tar);
        let sum = sum.text();
        let file = format!("{name}-{version}-{}.tar", &sum[..8]);
        index += &format!("{name}\t{version}\t{file}\t{}\t{sum}\t{about}\n", tar.len());
        out.push((file, tar));
    }
    out.push(("index.signature".into(), sign(index.as_bytes(), secret).into()));
    out.push(("index".into(), index.into()));
    out
}

/// Adds a file or a folder to a `tar` archive.
pub fn tar_entry(out: &mut Vec<u8>, path: &str, data: &[u8], dir: bool) {
    let mut h = [0u8; 512];
    let name = if dir { format!("{path}/") } else { path.to_string() };
    assert!(name.len() < 100, "path too long for the simple tar writer: {name}");
    h[..name.len()].copy_from_slice(name.as_bytes());
    let mode = if dir { "0000755" } else { "0000644" };
    h[100..107].copy_from_slice(mode.as_bytes());
    h[108..115].copy_from_slice(b"0000000");
    h[116..123].copy_from_slice(b"0000000");
    let size = if dir { 0 } else { data.len() };
    h[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
    h[136..147].copy_from_slice(b"00000000000");
    h[148..156].fill(b' ');
    h[156] = if dir { b'5' } else { b'0' };
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    let sum: u32 = h.iter().map(|&b| b as u32).sum();
    h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
    h[155] = b' ';
    out.extend_from_slice(&h);
    if !dir {
        out.extend_from_slice(data);
        out.resize(out.len().div_ceil(512) * 512, 0);
    }
}
