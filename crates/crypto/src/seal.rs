//! Encryption of blocks, with XChaCha20-Poly1305, and keys from passphrases, with Argon2id

use crate::random;
use alloc::vec::Vec;
use chacha20poly1305::aead::{AeadInOut, KeyInit};
use chacha20poly1305::XChaCha20Poly1305;

/// What is needed besides the key to decrypt something. It isn't secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Seal {
    /// Random, and long enough that two are never the same
    pub nonce: [u8; 24],
    /// Fits only this key and these contents
    pub tag: [u8; 16],
}

pub struct Key(XChaCha20Poly1305);

impl Key {
    pub fn new(key: &[u8; 32]) -> Key {
        Key(XChaCha20Poly1305::new(key.into()))
    }

    /// Encrypts something. `with` isn't encrypted, but has to be the same when it is decrypted.
    pub fn seal(&self, with: &[u8], data: &mut [u8]) -> Seal {
        let nonce = random::bytes();
        let tag = self.0.encrypt_inout_detached(&nonce.into(), with, data.into());
        Seal { nonce, tag: tag.expect("blocks are shorter than 256 GB").into() }
    }

    /// Decrypts it. False if anything about it was changed, or if this is another key.
    #[must_use]
    pub fn open(&self, seal: &Seal, with: &[u8], data: &mut [u8]) -> bool {
        self.0.decrypt_inout_detached(&seal.nonce.into(), with, data.into(), &seal.tag.into()).is_ok()
    }
}

/// How much work it is to try one passphrase
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Work {
    pub kilobytes: u32,
    pub passes: u32,
}

/// The key for a passphrase. `None` if there isn't enough memory, or the numbers make no sense.
pub fn from_passphrase(passphrase: &[u8], salt: &[u8; 16], work: Work) -> Option<Key> {
    hash(passphrase, salt, work).map(|key| Key::new(&key))
}

/// A number for a passphrase that doesn't tell what it is
pub fn hash(passphrase: &[u8], salt: &[u8; 16], work: Work) -> Option<[u8; 32]> {
    use argon2::{Algorithm, Argon2, Block, Params, Version};
    let params = Params::new(work.kilobytes, work.passes, 1, Some(32)).ok()?;
    let mut memory: Vec<Block> = Vec::new();
    memory.try_reserve_exact(params.block_count()).ok()?;
    memory.resize(params.block_count(), Block::default());
    let mut key = [0; 32];
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    argon.hash_password_into_with_memory(passphrase, salt, &mut key, &mut memory).ok()?;
    Some(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_same_opens() {
        let work = Work { kilobytes: 64, passes: 1 };
        let key = from_passphrase(b"kia ora", &[1; 16], work).unwrap();
        let mut data = *b"some text";
        let seal = key.seal(b"with", &mut data);
        assert_ne!(&data, b"some text");
        let other = from_passphrase(b"kia orb", &[1; 16], work).unwrap();
        assert!(!other.open(&seal, b"with", &mut data.clone()) && !key.open(&seal, b"wit", &mut data.clone()));
        let again = from_passphrase(b"kia ora", &[1; 16], work).unwrap();
        assert!(again.open(&seal, b"with", &mut data));
        assert_eq!(&data, b"some text");
    }

    /// From the draft for XChaCha20-Poly1305, appendix A.3.1
    #[test]
    fn it_is_the_standard() {
        let key: [u8; 32] = core::array::from_fn(|i| 0x80 + i as u8);
        let nonce: [u8; 24] = core::array::from_fn(|i| 0x40 + i as u8);
        let with = [0x50, 0x51, 0x52, 0x53, 0xc0, 0xc1, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7];
        let tag = [0xc0, 0x87, 0x59, 0x24, 0xc1, 0xc7, 0x98, 0x79, 0x47, 0xde, 0xaf, 0xd8, 0x78, 0x0a, 0xcf, 0x49];
        let text = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let mut data = text.to_vec();
        let found = Key::new(&key).0.encrypt_inout_detached(&nonce.into(), &with, (&mut data[..]).into()).unwrap();
        assert_eq!(<[u8; 16]>::from(found), tag);
        assert_eq!(data[..4], [0xbd, 0x6d, 0x17, 0x9d]);
    }
}
