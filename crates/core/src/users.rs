//! Who can use this computer, from the files `/etc/users` and `/etc/passwords`

use crate::files::Files;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use muru_crypto::random;
use muru_crypto::seal::{hash, Work};

/// May do everything
pub const ROOT: u32 = 0;
/// The one that is there at the start
pub const FIRST: u32 = 1000;

/// A line for each: name, number and folder, with `:` between them
const USERS: &str = "/etc/users";
/// A line for each user with a password: name, salt and hash. Only root can read it.
const PASSWORDS: &str = "/etc/passwords";

/// What it takes to try one password or passphrase: 19 MB of memory, and 0.1 seconds or less on a PC. OWASP recommends this
/// for Argon2id.
pub const WORK: Work = Work { kilobytes: 19456, passes: 2 };

#[derive(Debug, PartialEq)]
pub enum Problem {
    NoUser,
    Wrong,
    /// The file with the passwords can't be read or written.
    Files,
}

fn lines(fs: &mut Files, path: &str) -> Vec<String> {
    let data = fs.as_root(|fs| fs.read_all(path)).unwrap_or_default();
    String::from_utf8_lossy(&data).lines().map(String::from).collect()
}

/// The number of a user
pub fn find(fs: &mut Files, name: &str) -> Option<u32> {
    lines(fs, USERS).iter().find_map(|line| {
        let mut parts = line.split(':');
        let number = (parts.next() == Some(name)).then(|| parts.next())??;
        number.parse().ok()
    })
}

/// Whether this is the password of a user. One without a password needs none.
pub fn check(fs: &mut Files, name: &str, password: &str) -> Result<(), Problem> {
    // A user has one if the file can't be read.
    if fs.as_root(|fs| fs.read_all(PASSWORDS)).is_err_and(|e| e != crate::files::NOT_FOUND) {
        return Err(Problem::Files);
    }
    let all = lines(fs, PASSWORDS);
    let Some(line) = all.iter().find(|l| l.split(':').next() == Some(name)) else { return Ok(()) };
    if password.is_empty() {
        return Err(Problem::Wrong);
    }
    let mut parts = line.split(':').skip(1);
    let salt = parts.next().and_then(from_hex::<16>).ok_or(Problem::Files)?;
    let right = parts.next().and_then(from_hex::<32>).ok_or(Problem::Files)?;
    let given = hash(password.as_bytes(), &salt, WORK).ok_or(Problem::Files)?;
    // How long this takes doesn't tell where the first difference is.
    let differences = given.iter().zip(right).fold(0, |all, (a, b)| all | (a ^ b));
    if differences == 0 {
        Ok(())
    } else {
        Err(Problem::Wrong)
    }
}

/// The same for somebody at another computer: a user without a password can't log in with one. It takes as long if there is
/// no such user, so that it doesn't tell who there is.
pub fn check_strictly(fs: &mut Files, name: &str, password: &str) -> bool {
    let has_one = lines(fs, PASSWORDS).iter().any(|l| l.split(':').next() == Some(name));
    if find(fs, name).is_none() || !has_one {
        let _ = hash(password.as_bytes(), &[0; 16], WORK);
        return false;
    }
    check(fs, name, password) == Ok(())
}

/// Whether a user has put this public key into the file `.ssh/authorized_keys`. Others must not be able to change it.
pub fn has_key(fs: &mut Files, name: &str, key: &[u8]) -> bool {
    let all = lines(fs, USERS);
    let Some(line) = all.iter().find(|l| l.split(':').next() == Some(name)) else { return false };
    let mut parts = line.split(':').skip(1);
    let number = parts.next().and_then(|n| n.parse::<u32>().ok());
    let (Some(number), Some(folder)) = (number, parts.next()) else { return false };
    let path = format!("{}/.ssh/authorized_keys", folder.trim_end_matches('/'));
    fs.as_root(|fs| {
        for part in [folder, &path[..path.len() - "/authorized_keys".len()], &path] {
            let about = fs.resolve(fs.root(), part, true).and_then(|node| fs.attributes(node));
            if !about.is_ok_and(|a| (a.user == number || a.user == ROOT) && a.mode & 0o022 == 0) {
                return false;
            }
        }
        let text = fs.read_all(&path).unwrap_or_default();
        muru_crypto::ssh::has_key(&String::from_utf8_lossy(&text), key)
    })
}

/// Gives a user another password, or none if it is empty.
pub fn set(fs: &mut Files, name: &str, password: &str) -> Result<(), Problem> {
    find(fs, name).ok_or(Problem::NoUser)?;
    let mut all = lines(fs, PASSWORDS);
    all.retain(|l| l.split(':').next() != Some(name));
    if !password.is_empty() {
        let salt = random::bytes::<16>();
        let hash = hash(password.as_bytes(), &salt, WORK).ok_or(Problem::Files)?;
        all.push(format!("{name}:{}:{}", hex(&salt), hex(&hash)));
    }
    let text = all.iter().fold(String::new(), |text, line| text + line + "\n");
    fs.as_root(|fs| fs.write_secret(PASSWORDS, text.as_bytes())).map_err(|_| Problem::Files)
}

fn hex(data: &[u8]) -> String {
    data.iter().fold(String::new(), |text, b| text + &format!("{b:02x}"))
}

fn from_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let mut out = [0; N];
    if text.len() != 2 * N || !text.is_ascii() {
        return None;
    }
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}
