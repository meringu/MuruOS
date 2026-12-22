//! What `rustls` needs to encrypt, to agree on keys and to check signatures

use crate::random;
use aes_gcm::aead::{consts::U12, AeadInOut, KeyInit, KeySizeUser, Nonce as AeadNonce};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::fmt;
use core::marker::PhantomData;
use hmac::{Hmac, Mac};
use ml_kem::{Decapsulate, KeyExport, MlKem768};
use p256::elliptic_curve::sec1::ToSec1Point;
use rsa::pkcs1::DecodeRsaPublicKey;
use rustls::crypto::cipher::*;
use rustls::crypto::tls13::HkdfUsingHmac;
use rustls::crypto::{
    hash, hmac as sums, ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, GetRandomFailed, SecureRandom,
    SharedSecret, SupportedKxGroup, WebPkiSupportedAlgorithms,
};
use rustls::ffdhe_groups::FfdheGroup;
use rustls::pki_types::{alg_id, AlgorithmIdentifier, InvalidSignature, SignatureVerificationAlgorithm};
use rustls::{
    CipherSuite, CipherSuiteCommon, ConnectionTrafficSecrets, ContentType, Error, NamedGroup, PeerMisbehaved,
    ProtocolVersion, SignatureScheme, SupportedCipherSuite, Tls13CipherSuite,
};
use sha2::{Digest, Sha256, Sha384, Sha512};

pub fn provider() -> CryptoProvider {
    CryptoProvider {
        // Without the AES instructions of the processor, ChaCha20 is several times as fast.
        cipher_suites: alloc::vec![
            SupportedCipherSuite::Tls13(&CHACHA20_SHA256),
            SupportedCipherSuite::Tls13(&AES_128_SHA256),
            SupportedCipherSuite::Tls13(&AES_256_SHA384),
        ],
        kx_groups: alloc::vec![&Hybrid, &X25519, &P256],
        signature_verification_algorithms: CHECKS,
        secure_random: &Random,
        key_provider: &super::tls::Keys,
    }
}

#[derive(Debug)]
struct Random;

impl SecureRandom for Random {
    fn fill(&self, out: &mut [u8]) -> Result<(), GetRandomFailed> {
        random::fill(out);
        Ok(())
    }
}

// --- checksums ------------------------------------------------------------

struct Sum<D>(PhantomData<D>, hash::HashAlgorithm);
struct Summing<D>(D);

impl<D: Digest + Clone + Send + Sync + 'static> hash::Hash for Sum<D> {
    fn start(&self) -> Box<dyn hash::Context> {
        Box::new(Summing(D::new()))
    }
    fn hash(&self, data: &[u8]) -> hash::Output {
        hash::Output::new(&D::digest(data))
    }
    fn output_len(&self) -> usize {
        <D as Digest>::output_size()
    }
    fn algorithm(&self) -> hash::HashAlgorithm {
        self.1
    }
}

impl<D: Digest + Clone + Send + Sync + 'static> hash::Context for Summing<D> {
    fn fork_finish(&self) -> hash::Output {
        hash::Output::new(&self.0.clone().finalize())
    }
    fn fork(&self) -> Box<dyn hash::Context> {
        Box::new(Summing(self.0.clone()))
    }
    fn finish(self: Box<Self>) -> hash::Output {
        hash::Output::new(&self.0.finalize())
    }
    fn update(&mut self, data: &[u8]) {
        self.0.update(data)
    }
}

static SHA256: Sum<Sha256> = Sum(PhantomData, hash::HashAlgorithm::SHA256);
static SHA384: Sum<Sha384> = Sum(PhantomData, hash::HashAlgorithm::SHA384);

struct KeyedSum<M>(PhantomData<M>, usize);
struct SumKey<M>(M, usize);

impl<M: Mac + KeyInit + Clone + Send + Sync + 'static> sums::Hmac for KeyedSum<M> {
    fn with_key(&self, key: &[u8]) -> Box<dyn sums::Key> {
        Box::new(SumKey(<M as KeyInit>::new_from_slice(key).expect("any length will do"), self.1))
    }
    fn hash_output_len(&self) -> usize {
        self.1
    }
}

impl<M: Mac + Clone + Send + Sync + 'static> sums::Key for SumKey<M> {
    fn sign_concat(&self, first: &[u8], middle: &[&[u8]], last: &[u8]) -> sums::Tag {
        let mut sum = self.0.clone();
        sum.update(first);
        middle.iter().for_each(|part| sum.update(part));
        sum.update(last);
        sums::Tag::new(&sum.finalize().into_bytes())
    }
    fn tag_len(&self) -> usize {
        self.1
    }
}

static HMAC_SHA256: KeyedSum<Hmac<Sha256>> = KeyedSum(PhantomData, 32);
static HMAC_SHA384: KeyedSum<Hmac<Sha384>> = KeyedSum(PhantomData, 48);

// --- ciphers --------------------------------------------------------------

type Secrets = fn(AeadKey, Iv) -> ConnectionTrafficSecrets;

struct Cipher<A>(PhantomData<A>, Secrets);
struct Keyed<A>(A, Iv);

const TAG: usize = 16;

impl<A: AeadInOut<NonceSize = U12> + KeyInit + KeySizeUser + Send + Sync + 'static> Tls13AeadAlgorithm for Cipher<A> {
    fn encrypter(&self, key: AeadKey, iv: Iv) -> Box<dyn MessageEncrypter> {
        Box::new(Keyed(A::new_from_slice(key.as_ref()).expect("the length is `key_len`"), iv))
    }
    fn decrypter(&self, key: AeadKey, iv: Iv) -> Box<dyn MessageDecrypter> {
        Box::new(Keyed(A::new_from_slice(key.as_ref()).expect("the length is `key_len`"), iv))
    }
    fn key_len(&self) -> usize {
        A::key_size()
    }
    fn extract_keys(&self, key: AeadKey, iv: Iv) -> Result<ConnectionTrafficSecrets, UnsupportedOperationError> {
        Ok((self.1)(key, iv))
    }
}

fn nonce<A: AeadInOut<NonceSize = U12>>(iv: &Iv, seq: u64) -> AeadNonce<A> {
    Nonce::new(iv, seq).0.into()
}

impl<A: AeadInOut<NonceSize = U12> + Send + Sync> MessageEncrypter for Keyed<A> {
    fn encrypt(&mut self, m: OutboundPlainMessage<'_>, seq: u64) -> Result<OutboundOpaqueMessage, Error> {
        let len = self.encrypted_payload_len(m.payload.len());
        let mut data = PrefixedPayload::with_capacity(len);
        data.extend_from_chunks(&m.payload);
        data.extend_from_slice(&m.typ.to_array());
        let tag = self
            .0
            .encrypt_inout_detached(&nonce::<A>(&self.1, seq), &make_tls13_aad(len), data.as_mut().into())
            .map_err(|_| Error::EncryptError)?;
        data.extend_from_slice(&tag);
        Ok(OutboundOpaqueMessage::new(ContentType::ApplicationData, ProtocolVersion::TLSv1_2, data))
    }
    fn encrypted_payload_len(&self, len: usize) -> usize {
        len + 1 + TAG
    }
}

impl<A: AeadInOut<NonceSize = U12> + Send + Sync> MessageDecrypter for Keyed<A> {
    fn decrypt<'a>(&mut self, mut m: InboundOpaqueMessage<'a>, seq: u64) -> Result<InboundPlainMessage<'a>, Error> {
        let about = make_tls13_aad(m.payload.len());
        let end = m.payload.len().checked_sub(TAG).ok_or(Error::DecryptError)?;
        let (data, tag) = m.payload.split_at_mut(end);
        let tag = (&*tag).try_into().map_err(|_| Error::DecryptError)?;
        self.0
            .decrypt_inout_detached(&nonce::<A>(&self.1, seq), &about, data.into(), &tag)
            .map_err(|_| Error::DecryptError)?;
        m.payload.truncate(end);
        m.into_tls13_unpadded_message()
    }
}

static CHACHA20_SHA256: Tls13CipherSuite = Tls13CipherSuite {
    common: CipherSuiteCommon {
        suite: CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
        hash_provider: &SHA256,
        confidentiality_limit: u64::MAX,
    },
    hkdf_provider: &HkdfUsingHmac(&HMAC_SHA256),
    aead_alg: &Cipher::<chacha20poly1305::ChaCha20Poly1305>(PhantomData, |key, iv| {
        ConnectionTrafficSecrets::Chacha20Poly1305 { key, iv }
    }),
    quic: None,
};

static AES_128_SHA256: Tls13CipherSuite = Tls13CipherSuite {
    common: CipherSuiteCommon {
        suite: CipherSuite::TLS13_AES_128_GCM_SHA256,
        hash_provider: &SHA256,
        confidentiality_limit: 1 << 24,
    },
    hkdf_provider: &HkdfUsingHmac(&HMAC_SHA256),
    aead_alg: &Cipher::<aes_gcm::Aes128Gcm>(PhantomData, |key, iv| ConnectionTrafficSecrets::Aes128Gcm { key, iv }),
    quic: None,
};

static AES_256_SHA384: Tls13CipherSuite = Tls13CipherSuite {
    common: CipherSuiteCommon {
        suite: CipherSuite::TLS13_AES_256_GCM_SHA384,
        hash_provider: &SHA384,
        confidentiality_limit: 1 << 24,
    },
    hkdf_provider: &HkdfUsingHmac(&HMAC_SHA384),
    aead_alg: &Cipher::<aes_gcm::Aes256Gcm>(PhantomData, |key, iv| ConnectionTrafficSecrets::Aes256Gcm { key, iv }),
    quic: None,
};

// --- agreeing on a key ----------------------------------------------------

const BAD_SHARE: Error = Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare);

#[derive(Debug)]
struct X25519;

struct X25519Key(x25519_dalek::StaticSecret, [u8; 32]);

impl X25519Key {
    fn new() -> X25519Key {
        let secret = x25519_dalek::StaticSecret::from(random::bytes::<32>());
        let public = x25519_dalek::PublicKey::from(&secret).to_bytes();
        X25519Key(secret, public)
    }
    fn agree(&self, other: &[u8]) -> Result<[u8; 32], Error> {
        let other: [u8; 32] = other.try_into().map_err(|_| BAD_SHARE)?;
        let shared = self.0.diffie_hellman(&other.into());
        if shared.was_contributory() {
            Ok(shared.to_bytes())
        } else {
            Err(BAD_SHARE)
        }
    }
}

impl SupportedKxGroup for X25519 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        Ok(Box::new(X25519Key::new()))
    }
    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }
    fn name(&self) -> NamedGroup {
        NamedGroup::X25519
    }
}

impl ActiveKeyExchange for X25519Key {
    fn complete(self: Box<Self>, other: &[u8]) -> Result<SharedSecret, Error> {
        Ok(self.agree(other)?[..].into())
    }
    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }
    fn pub_key(&self) -> &[u8] {
        &self.1
    }
    fn group(&self) -> NamedGroup {
        NamedGroup::X25519
    }
}

#[derive(Debug)]
struct P256;

struct P256Key(p256::SecretKey, Box<[u8]>);

impl SupportedKxGroup for P256 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        // Almost every number is a key.
        let secret = loop {
            if let Ok(key) = p256::SecretKey::from_slice(&random::bytes::<32>()) {
                break key;
            }
        };
        let public = secret.public_key().to_sec1_point(false).as_bytes().into();
        Ok(Box::new(P256Key(secret, public)))
    }
    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }
    fn name(&self) -> NamedGroup {
        NamedGroup::secp256r1
    }
}

impl ActiveKeyExchange for P256Key {
    fn complete(self: Box<Self>, other: &[u8]) -> Result<SharedSecret, Error> {
        // Only the long form is allowed.
        if other.first() != Some(&4) {
            return Err(BAD_SHARE);
        }
        let other = p256::PublicKey::from_sec1_bytes(other).map_err(|_| BAD_SHARE)?;
        let shared = p256::ecdh::diffie_hellman(self.0.to_nonzero_scalar(), other.as_affine());
        Ok(shared.raw_secret_bytes()[..].into())
    }
    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }
    fn pub_key(&self) -> &[u8] {
        &self.1
    }
    fn group(&self) -> NamedGroup {
        NamedGroup::secp256r1
    }
}

/// X25519 together with ML-KEM-768. Who records a connection today can't read it with a quantum computer later.
#[derive(Debug)]
struct Hybrid;

struct HybridKey {
    kem: ml_kem::DecapsulationKey<MlKem768>,
    curve: X25519Key,
    public: Vec<u8>,
}

const KEM_KEY: usize = 1184;
const KEM_ANSWER: usize = 1088;

impl SupportedKxGroup for Hybrid {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let kem = ml_kem::DecapsulationKey::<MlKem768>::from_seed(random::bytes::<64>().into());
        let curve = X25519Key::new();
        let public = [&kem.encapsulation_key().to_bytes()[..], &curve.1].concat();
        Ok(Box::new(HybridKey { kem, curve, public }))
    }
    fn start_and_complete(&self, other: &[u8]) -> Result<CompletedKeyExchange, Error> {
        let (key, other) = other.split_at_checked(KEM_KEY).ok_or(BAD_SHARE)?;
        let key = key.try_into().map_err(|_| BAD_SHARE)?;
        let key = ml_kem::EncapsulationKey::<MlKem768>::new(&key).map_err(|_| BAD_SHARE)?;
        let (answer, first) = key.encapsulate_deterministic(&random::bytes::<32>().into());
        let curve = X25519Key::new();
        let second = curve.agree(other)?;
        Ok(CompletedKeyExchange {
            group: self.name(),
            pub_key: [&answer[..], &curve.1].concat(),
            secret: SharedSecret::from([&first[..], &second].concat()),
        })
    }
    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }
    fn name(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }
    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

impl ActiveKeyExchange for HybridKey {
    fn complete(self: Box<Self>, other: &[u8]) -> Result<SharedSecret, Error> {
        let (answer, other) = other.split_at_checked(KEM_ANSWER).ok_or(BAD_SHARE)?;
        let first = self.kem.decapsulate(&answer.try_into().map_err(|_| BAD_SHARE)?);
        let second = self.curve.agree(other)?;
        Ok(SharedSecret::from([&first[..], &second].concat()))
    }
    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        Some((NamedGroup::X25519, &self.curve.1))
    }
    fn complete_hybrid_component(self: Box<Self>, other: &[u8]) -> Result<SharedSecret, Error> {
        Ok(self.curve.agree(other)?[..].into())
    }
    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }
    fn pub_key(&self) -> &[u8] {
        &self.public
    }
    fn group(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }
}

// --- signatures -----------------------------------------------------------

/// How to check one kind of signature: the key, the text and the signature
type Checking = fn(&[u8], &[u8], &[u8]) -> Option<()>;

struct Check(AlgorithmIdentifier, AlgorithmIdentifier, Checking);

impl fmt::Debug for Check {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.1)
    }
}

impl SignatureVerificationAlgorithm for Check {
    fn verify_signature(&self, key: &[u8], text: &[u8], signature: &[u8]) -> Result<(), InvalidSignature> {
        (self.2)(key, text, signature).ok_or(InvalidSignature)
    }
    fn public_key_alg_id(&self) -> AlgorithmIdentifier {
        self.0
    }
    fn signature_alg_id(&self) -> AlgorithmIdentifier {
        self.1
    }
}

macro_rules! ecdsa {
    ($curve:ident, $sum:ident) => {
        |key, text, signature| {
            use p256::ecdsa::signature::hazmat::PrehashVerifier;
            let key = $curve::ecdsa::VerifyingKey::from_sec1_bytes(key).ok()?;
            let signature = $curve::ecdsa::Signature::from_der(signature).ok()?;
            key.verify_prehash(&$sum::digest(text), &signature).ok()
        }
    };
}

/// Keys of at least 2048 bits, as browsers have it
fn rsa_key(key: &[u8]) -> Option<rsa::PublicKey> {
    use rsa::traits::PublicKeyParts;
    rsa::PublicKey::from_pkcs1_der(key).ok().filter(|k| k.size() >= 256)
}

macro_rules! rsa_old {
    ($sum:ident) => {
        |key, text, signature| {
            rsa_key(key)?.verify(rsa::Pkcs1v15Sign::new::<$sum>(), &$sum::digest(text), signature).ok()
        }
    };
}

macro_rules! rsa_pss {
    ($sum:ident) => {
        |key, text, signature| rsa_key(key)?.verify(rsa::Pss::<$sum>::new(), &$sum::digest(text), signature).ok()
    };
}

fn ed25519(key: &[u8], text: &[u8], signature: &[u8]) -> Option<()> {
    let key = ed25519_dalek::VerifyingKey::from_bytes(key.try_into().ok()?).ok()?;
    key.verify_strict(text, &ed25519_dalek::Signature::from_slice(signature).ok()?).ok()
}

static P256_SHA256: Check = Check(alg_id::ECDSA_P256, alg_id::ECDSA_SHA256, ecdsa!(p256, Sha256));
static P256_SHA384: Check = Check(alg_id::ECDSA_P256, alg_id::ECDSA_SHA384, ecdsa!(p256, Sha384));
static P384_SHA256: Check = Check(alg_id::ECDSA_P384, alg_id::ECDSA_SHA256, ecdsa!(p384, Sha256));
static P384_SHA384: Check = Check(alg_id::ECDSA_P384, alg_id::ECDSA_SHA384, ecdsa!(p384, Sha384));
static RSA_SHA256: Check = Check(alg_id::RSA_ENCRYPTION, alg_id::RSA_PKCS1_SHA256, rsa_old!(Sha256));
static RSA_SHA384: Check = Check(alg_id::RSA_ENCRYPTION, alg_id::RSA_PKCS1_SHA384, rsa_old!(Sha384));
static RSA_SHA512: Check = Check(alg_id::RSA_ENCRYPTION, alg_id::RSA_PKCS1_SHA512, rsa_old!(Sha512));
static PSS_SHA256: Check = Check(alg_id::RSA_ENCRYPTION, alg_id::RSA_PSS_SHA256, rsa_pss!(Sha256));
static PSS_SHA384: Check = Check(alg_id::RSA_ENCRYPTION, alg_id::RSA_PSS_SHA384, rsa_pss!(Sha384));
static PSS_SHA512: Check = Check(alg_id::RSA_ENCRYPTION, alg_id::RSA_PSS_SHA512, rsa_pss!(Sha512));
static ED25519: Check = Check(alg_id::ED25519, alg_id::ED25519, ed25519);

static CHECKS: WebPkiSupportedAlgorithms = WebPkiSupportedAlgorithms {
    all: &[
        &P256_SHA256,
        &P256_SHA384,
        &P384_SHA256,
        &P384_SHA384,
        &RSA_SHA256,
        &RSA_SHA384,
        &RSA_SHA512,
        &PSS_SHA256,
        &PSS_SHA384,
        &PSS_SHA512,
        &ED25519,
    ],
    mapping: &[
        (SignatureScheme::ECDSA_NISTP256_SHA256, &[&P256_SHA256]),
        (SignatureScheme::ECDSA_NISTP384_SHA384, &[&P384_SHA384]),
        (SignatureScheme::ED25519, &[&ED25519]),
        (SignatureScheme::RSA_PSS_SHA256, &[&PSS_SHA256]),
        (SignatureScheme::RSA_PSS_SHA384, &[&PSS_SHA384]),
        (SignatureScheme::RSA_PSS_SHA512, &[&PSS_SHA512]),
        (SignatureScheme::RSA_PKCS1_SHA256, &[&RSA_SHA256]),
        (SignatureScheme::RSA_PKCS1_SHA384, &[&RSA_SHA384]),
        (SignatureScheme::RSA_PKCS1_SHA512, &[&RSA_SHA512]),
    ],
};
