//! TLS 1.3 for a connection. It doesn't send anything itself: it turns what arrived into what the program reads, and what the
//! program writes into what has to be sent.

use crate::{arithmetic, random};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::time::Duration;
use p256::ecdsa::signature::{SignatureEncoding, Signer as _};
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs8::{DecodePrivateKey, EncodePublicKey};
use rsa::signature::Keypair;
use rustls::client::UnbufferedClientConnection;
use rustls::crypto::KeyProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{alg_id, CertificateDer, PrivateKeyDer, ServerName, SubjectPublicKeyInfoDer, UnixTime};
use rustls::server::UnbufferedServerConnection;
use rustls::sign::{public_key_to_spki, Signer, SigningKey};
use rustls::time_provider::TimeProvider;
use rustls::unbuffered::{ConnectionState, EncodeError, EncryptError, UnbufferedStatus, WriteTraffic};
use rustls::version::TLS13;
use rustls::{
    AlertDescription, CertificateError, ClientConfig, Error, PeerIncompatible, RootCertStore, ServerConfig,
    SignatureAlgorithm, SignatureScheme,
};
use sha2::Sha256;
use spin::Mutex;

/// Seconds since 1970, which certificates are compared with
static NOW: Mutex<u64> = Mutex::new(0);

pub fn set_time(seconds: u64) {
    *NOW.lock() = seconds;
}

#[derive(Debug)]
struct Clock;

impl TimeProvider for Clock {
    fn current_time(&self) -> Option<UnixTime> {
        Some(UnixTime::since_unix_epoch(Duration::from_secs(*NOW.lock())))
    }
}

/// The certificate and the key that a server shows
#[derive(Clone)]
pub struct Identity(Arc<ServerConfig>);

impl Identity {
    /// Both in the form of `.pem` files
    pub fn new(certificates: &[u8], key: &[u8]) -> Result<Identity, String> {
        let chain = authorities(certificates)?;
        let key = PrivateKeyDer::from_pem_slice(key).map_err(|_| "There is no private key in the file")?;
        let config = ServerConfig::builder_with_details(Arc::new(arithmetic::provider()), Arc::new(Clock))
            .with_protocol_versions(&[&TLS13])
            .and_then(|c| c.with_no_client_auth().with_single_cert(chain, key))
            .map_err(|e| describe(&e))?;
        Ok(Identity(Arc::new(config)))
    }
}

fn authorities(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    let all: Result<Vec<_>, _> = CertificateDer::pem_slice_iter(pem).collect();
    all.ok().filter(|all| !all.is_empty()).ok_or_else(|| "There is no certificate in the file".to_string())
}

enum Side {
    Client(UnbufferedClientConnection),
    Server(UnbufferedServerConnection),
}

pub struct Session {
    side: Side,
    arrived: Vec<u8>,
    to_send: Vec<u8>,
    to_read: VecDeque<u8>,
    /// Both sides have shown who they are.
    ready: bool,
    /// The other side said that nothing more comes.
    ended: bool,
    closed: bool,
    problem: Option<String>,
}

/// What reading gives
#[derive(Debug, PartialEq, Eq)]
pub enum Read {
    Bytes(usize),
    End,
    /// Nothing yet
    Later,
    Failed,
}

/// How much text of the program goes into one message
const MOST: usize = 16384;

impl Session {
    /// Connects to the server with this name. `more` has certificates in the form of `.pem` files that are trusted too.
    pub fn client(name: &str, more: &[u8]) -> Result<Session, String> {
        let mut roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        if !more.is_empty() {
            roots.add_parsable_certificates(authorities(more)?);
        }
        let config = ClientConfig::builder_with_details(Arc::new(arithmetic::provider()), Arc::new(Clock))
            .with_protocol_versions(&[&TLS13])
            .map_err(|e| describe(&e))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = ServerName::try_from(name).map_err(|_| "That isn't the name of a server")?.to_owned();
        let side = UnbufferedClientConnection::new(Arc::new(config), name).map_err(|e| describe(&e))?;
        Ok(Session::new(Side::Client(side)))
    }

    pub fn server(identity: &Identity) -> Result<Session, String> {
        let side = UnbufferedServerConnection::new(identity.0.clone()).map_err(|e| describe(&e))?;
        Ok(Session::new(Side::Server(side)))
    }

    fn new(side: Side) -> Session {
        let mut session = Session {
            side,
            arrived: Vec::new(),
            to_send: Vec::new(),
            to_read: VecDeque::new(),
            ready: false,
            ended: false,
            closed: false,
            problem: None,
        };
        session.go_on(None);
        session
    }

    pub fn is_ready(&self) -> bool {
        self.ready && self.problem.is_none()
    }

    /// Why the connection can't be used
    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    /// How much the program hasn't read yet. More doesn't have to be taken from the network then.
    pub fn unread(&self) -> usize {
        self.to_read.len()
    }

    /// Whether nothing more can be read than `unread`
    pub fn has_ended(&self) -> bool {
        self.ended || self.problem.is_some()
    }

    /// Takes what came from the other computer.
    pub fn receive(&mut self, data: &[u8]) {
        if self.problem.is_none() {
            self.arrived.extend_from_slice(data);
            self.go_on(None);
        }
    }

    /// What has to be sent now. The caller removes what it has sent.
    pub fn to_send(&mut self) -> &mut Vec<u8> {
        &mut self.to_send
    }

    pub fn read(&mut self, out: &mut [u8]) -> Read {
        let n = out.len().min(self.to_read.len());
        for (to, byte) in out.iter_mut().zip(self.to_read.drain(..n)) {
            *to = byte;
        }
        match () {
            _ if n > 0 || out.is_empty() => Read::Bytes(n),
            _ if self.ended => Read::End,
            _ if self.problem.is_some() => Read::Failed,
            _ => Read::Later,
        }
    }

    /// Encrypts a part of what the program writes, and says how much.
    pub fn write(&mut self, data: &[u8]) -> usize {
        if data.is_empty() || !self.is_ready() || self.closed {
            return 0;
        }
        let n = data.len().min(MOST);
        self.go_on(Some(&data[..n]));
        n
    }

    /// Tells the other side that nothing more comes.
    pub fn close(&mut self) {
        if self.is_ready() && !self.closed {
            self.closed = true;
            self.go_on(Some(&[]));
        }
    }

    /// Works on what has arrived until more is needed. `write` is encrypted at the end; if it is empty, that is the end.
    fn go_on(&mut self, write: Option<&[u8]>) {
        let mut last = false;
        macro_rules! steps {
            ($connection:expr) => {
                while self.problem.is_none() || last {
                    let UnbufferedStatus { discard, state } = $connection.process_tls_records(&mut self.arrived);
                    let mut done = last;
                    match state {
                        Ok(ConnectionState::ReadTraffic(mut more)) => {
                            while let Some(Ok(record)) = more.next_record() {
                                self.to_read.extend(record.payload);
                            }
                        }
                        Ok(ConnectionState::EncodeTlsData(mut data)) => {
                            append(&mut self.to_send, |out| match data.encode(out) {
                                Err(EncodeError::InsufficientSize(e)) => Err(e.required_size),
                                other => Ok(other.unwrap_or(0)),
                            })
                        }
                        Ok(ConnectionState::TransmitTlsData(data)) => data.done(),
                        Ok(ConnectionState::WriteTraffic(mut traffic)) => {
                            self.ready = true;
                            if let Some(data) = write {
                                encrypt(&mut traffic, data, &mut self.to_send);
                            }
                            done = true;
                        }
                        Ok(ConnectionState::PeerClosed) => self.ended = true,
                        Ok(ConnectionState::Closed) => {
                            self.ended = true;
                            done = true;
                        }
                        Ok(_) => done = true,
                        Err(e) => {
                            // The other side is told why, with the next message.
                            last = !done;
                            self.problem.get_or_insert_with(|| describe(&e));
                        }
                    }
                    self.arrived.drain(..discard);
                    if done {
                        break;
                    }
                }
            };
        }
        match &mut self.side {
            Side::Client(c) => steps!(c),
            Side::Server(s) => steps!(s),
        }
    }
}

fn encrypt<D>(traffic: &mut WriteTraffic<'_, D>, data: &[u8], out: &mut Vec<u8>) {
    append(out, |out| {
        let result = if data.is_empty() { traffic.queue_close_notify(out) } else { traffic.encrypt(data, out) };
        match result {
            Err(EncryptError::InsufficientSize(e)) => Err(e.required_size),
            other => Ok(other.unwrap_or(0)),
        }
    })
}

/// Adds something at the end. `put` says how much it wrote or, if that didn't fit, how much room it needs.
fn append(out: &mut Vec<u8>, mut put: impl FnMut(&mut [u8]) -> Result<usize, usize>) {
    let at = out.len();
    let mut room = 0;
    loop {
        out.resize(at + room, 0);
        match put(&mut out[at..]) {
            Err(needed) if needed > room => room = needed,
            result => return out.truncate(at + result.unwrap_or(0)),
        }
    }
}

fn describe(e: &Error) -> String {
    use CertificateError as C;
    let text = match e {
        Error::InvalidCertificate(why) => match why {
            C::Expired | C::ExpiredContext { .. } => "The certificate of the server is too old",
            C::NotValidYet | C::NotValidYetContext { .. } => {
                "The certificate of the server is for a later time than this computer has"
            }
            C::UnknownIssuer => "The certificate of the server isn't from an authority that is known here",
            C::NotValidForName | C::NotValidForNameContext { .. } => {
                "The certificate of the server is for another name"
            }
            other => return format!("The certificate of the server can't be used: {other:?}"),
        },
        Error::PeerIncompatible(PeerIncompatible::ServerDoesNotSupportTls12Or13)
        | Error::AlertReceived(AlertDescription::ProtocolVersion) => "The server doesn't know TLS 1.3",
        Error::AlertReceived(AlertDescription::UnknownCA) => {
            "The other side doesn't know the authority of the certificate"
        }
        Error::AlertReceived(why) => return format!("The other side ended the connection: {why:?}"),
        Error::InvalidMessage(_) => "The other side doesn't speak TLS",
        Error::DecryptError => "What arrived was changed on the way",
        Error::InconsistentKeys(_) => "The key isn't the one of the certificate",
        other => return format!("The connection can't be encrypted: {other}"),
    };
    text.to_string()
}

// --- the key of a server --------------------------------------------------

#[derive(Debug)]
pub(crate) struct Keys;

#[derive(Debug, Clone)]
enum Key {
    P256(Box<p256::ecdsa::SigningKey>),
    Ed25519(Box<ed25519_dalek::SigningKey>),
    Rsa(Box<rsa::pss::SigningKey<Sha256>>),
}

impl KeyProvider for Keys {
    fn load_private_key(&self, key: PrivateKeyDer<'static>) -> Result<Arc<dyn SigningKey>, Error> {
        let rsa = |key: rsa::PrivateKey| Key::Rsa(Box::new(rsa::pss::SigningKey::new(key)));
        let found = match &key {
            PrivateKeyDer::Pkcs1(der) => rsa::PrivateKey::from_pkcs1_der(der.secret_pkcs1_der()).ok().map(rsa),
            PrivateKeyDer::Sec1(der) => {
                p256::SecretKey::from_sec1_der(der.secret_sec1_der()).ok().map(|key| Key::P256(Box::new(key.into())))
            }
            PrivateKeyDer::Pkcs8(der) => {
                let der = der.secret_pkcs8_der();
                let p256 = p256::ecdsa::SigningKey::from_pkcs8_der(der).ok().map(|k| Key::P256(Box::new(k)));
                p256.or_else(|| ed25519_dalek::SigningKey::from_pkcs8_der(der).ok().map(|k| Key::Ed25519(Box::new(k))))
                    .or_else(|| rsa::PrivateKey::from_pkcs8_der(der).ok().map(rsa))
            }
            _ => None,
        };
        let key = found.ok_or_else(|| Error::General("the key has to be P-256, Ed25519 or RSA".into()))?;
        Ok(Arc::new(key))
    }
}

impl SigningKey for Key {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        offered.contains(&self.scheme()).then(|| Box::new(self.clone()) as _)
    }
    /// It is compared with the one in the certificate.
    fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
        Some(match self {
            Key::P256(key) => {
                public_key_to_spki(&alg_id::ECDSA_P256, key.verifying_key().to_sec1_point(false).as_bytes())
            }
            Key::Ed25519(key) => public_key_to_spki(&alg_id::ED25519, key.verifying_key().as_bytes()),
            Key::Rsa(key) => key.verifying_key().to_public_key_der().ok()?.into_vec().into(),
        })
    }
    fn algorithm(&self) -> SignatureAlgorithm {
        match self {
            Key::P256(_) => SignatureAlgorithm::ECDSA,
            Key::Ed25519(_) => SignatureAlgorithm::ED25519,
            Key::Rsa(_) => SignatureAlgorithm::RSA,
        }
    }
}

impl Signer for Key {
    fn sign(&self, text: &[u8]) -> Result<Vec<u8>, Error> {
        Ok(match self {
            Key::P256(key) => {
                let signature: p256::ecdsa::DerSignature = key.sign(text);
                signature.as_bytes().to_vec()
            }
            Key::Ed25519(key) => key.sign(text).to_vec(),
            Key::Rsa(key) => {
                use rsa::signature::RandomizedSigner;
                key.try_sign_with_rng(&mut Numbers, text).map_err(|_| Error::General("signing failed".into()))?.to_vec()
            }
        })
    }
    fn scheme(&self) -> SignatureScheme {
        match self {
            Key::P256(_) => SignatureScheme::ECDSA_NISTP256_SHA256,
            Key::Ed25519(_) => SignatureScheme::ED25519,
            Key::Rsa(_) => SignatureScheme::RSA_PSS_SHA256,
        }
    }
}

/// `random`, in the form that `rsa` asks for
struct Numbers;

impl rsa::rand_core::TryRng for Numbers {
    type Error = core::convert::Infallible;
    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        Ok(u32::from_le_bytes(random::bytes()))
    }
    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        Ok(u64::from_le_bytes(random::bytes()))
    }
    fn try_fill_bytes(&mut self, out: &mut [u8]) -> Result<(), Self::Error> {
        random::fill(out);
        Ok(())
    }
}

impl rsa::rand_core::TryCryptoRng for Numbers {}
