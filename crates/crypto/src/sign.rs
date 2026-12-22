//! Checksums of files (SHA-256), and signatures (Ed25519), which `pkg` checks before it installs a program

use alloc::string::String;
use core::fmt::Write;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

/// A SHA-256 checksum of data that comes in pieces
#[derive(Clone, Default)]
pub struct Checksum(Sha256);

impl Checksum {
    pub fn add(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    /// The checksum in hexadecimal digits
    pub fn text(&self) -> String {
        hex(&self.0.clone().finalize())
    }
}

pub fn hex(data: &[u8]) -> String {
    data.iter().fold(String::new(), |mut text, b| {
        let _ = write!(text, "{b:02x}");
        text
    })
}

/// Whether whoever has the secret part of `key` signed the data
pub fn is_signed(data: &[u8], signature: &[u8], key: &[u8]) -> bool {
    let key = key.try_into().ok().and_then(|key| VerifyingKey::from_bytes(key).ok());
    // The strict check also refuses keys for which one signature fits several texts.
    key.zip(Signature::from_slice(signature).ok()).is_some_and(|(key, s)| key.verify_strict(data, &s).is_ok())
}

pub fn sign(data: &[u8], secret: &[u8; 32]) -> [u8; 64] {
    SigningKey::from_bytes(secret).sign(data).to_bytes()
}

/// The part of a key that others need to check signatures
pub fn public(secret: &[u8; 32]) -> [u8; 32] {
    SigningKey::from_bytes(secret).verifying_key().to_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums() {
        let mut sum = Checksum::default();
        sum.add(b"a");
        sum.add(b"bc");
        assert_eq!(sum.text(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn signatures() {
        // The second test of RFC 8032
        let secret = [
            0x4c, 0xcd, 0x08, 0x9b, 0x28, 0xff, 0x96, 0xda, 0x9d, 0xb6, 0xc3, 0x46, 0xec, 0x11, 0x4e, 0x0f, 0x5b, 0x8a,
            0x31, 0x9f, 0x35, 0xab, 0xa6, 0x24, 0xda, 0x8c, 0xf6, 0xed, 0x4f, 0xb8, 0xa6, 0xfb,
        ];
        let key = public(&secret);
        assert_eq!(hex(&key), "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c");
        let signature = sign(&[0x72], &secret);
        assert!(hex(&signature).starts_with("92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da"));
        assert!(is_signed(&[0x72], &signature, &key));
        assert!(!is_signed(&[0x73], &signature, &key));
        assert!(!is_signed(&[0x72], &signature, &public(&[1; 32])));
        assert!(!is_signed(&[0x72], &signature[1..], &key));
        assert!(!is_signed(&[0x72], &signature, &[0; 32]));
    }
}
