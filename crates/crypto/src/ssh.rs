//! The server side of SSH, for logging in from another computer. Like `tls`, it doesn't send anything itself: it turns what
//! arrived into events, and what the programs write into what has to be sent.
//!
//! It has one way to do each thing: ChaCha20-Poly1305, an Ed25519 key for the server, and X25519 to agree on keys, together
//! with ML-KEM-768 if the client knows it. A connection has one session, with a shell or a command.

use crate::random;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use chacha20::cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
use chacha20::ChaCha20;
use ed25519_dalek::Signer as _;
use poly1305::universal_hash::KeyInit;
use poly1305::Poly1305;
use sha2::{Digest, Sha256, Sha512};

const NAME: &[u8] = b"SSH-2.0-MuruOS";
/// The longest message: data has at most 32 KB, and the rest is less than this.
const LONGEST: usize = 40_000;
/// How much of one stream goes into a message
const PIECE: usize = 32_768;
/// How much the client may send before a program has read it
const WINDOW: u32 = 1 << 18;

const HYBRID: &str = "mlkem768x25519-sha256";
const EXCHANGES: &str =
    "mlkem768x25519-sha256,curve25519-sha256,curve25519-sha256@libssh.org,ext-info-s,kex-strict-s-v00@openssh.com";
const SIGNATURES: &str = "ssh-ed25519,ecdsa-sha2-nistp256,rsa-sha2-512,rsa-sha2-256";
const CIPHER: &str = "chacha20-poly1305@openssh.com";

mod message {
    pub const DISCONNECT: u8 = 1;
    pub const IGNORE: u8 = 2;
    pub const UNKNOWN: u8 = 3;
    pub const DEBUG: u8 = 4;
    pub const SERVICE: u8 = 5;
    pub const SERVICE_OK: u8 = 6;
    pub const EXTENSIONS: u8 = 7;
    pub const KEX_START: u8 = 20;
    pub const NEW_KEYS: u8 = 21;
    pub const KEX_ASK: u8 = 30;
    pub const KEX_ANSWER: u8 = 31;
    pub const LOG_IN: u8 = 50;
    pub const LOG_IN_FAILED: u8 = 51;
    pub const LOG_IN_OK: u8 = 52;
    pub const KEY_OK: u8 = 60;
    pub const GLOBAL: u8 = 80;
    pub const GLOBAL_OK: u8 = 81;
    pub const GLOBAL_FAILED: u8 = 82;
    pub const OPEN: u8 = 90;
    pub const OPEN_OK: u8 = 91;
    pub const OPEN_FAILED: u8 = 92;
    pub const ROOM: u8 = 93;
    pub const DATA: u8 = 94;
    pub const MORE_DATA: u8 = 95;
    pub const END: u8 = 96;
    pub const CLOSE: u8 = 97;
    pub const ASK: u8 = 98;
    pub const ASK_OK: u8 = 99;
    pub const ASK_FAILED: u8 = 100;
}

/// The key that shows clients that this is the same computer as last time
#[derive(Clone)]
pub struct HostKey(ed25519_dalek::SigningKey);

impl HostKey {
    pub fn new(secret: &[u8; 32]) -> HostKey {
        HostKey(ed25519_dalek::SigningKey::from_bytes(secret))
    }

    fn public(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.string(b"ssh-ed25519");
        out.string(self.0.verifying_key().as_bytes());
        out
    }

    /// The public part, as it is in a file such as `known_hosts`
    pub fn line(&self) -> String {
        format!("ssh-ed25519 {}", to_base64(&self.public()))
    }

    /// What a client shows when it connects for the first time
    pub fn fingerprint(&self) -> String {
        format!("SHA256:{}", to_base64(&Sha256::digest(self.public())).trim_end_matches('='))
    }
}

/// What the client wants to run
#[derive(Debug, Clone, PartialEq)]
pub enum Run {
    Shell,
    Command(Vec<u8>),
    /// A service with a name, such as `sftp`
    Service(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Screen {
    /// What kind of terminal it is, such as `xterm-256color`
    pub kind: String,
    pub columns: u32,
    pub rows: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Somebody wants to log in with a password. `answer` has to be called.
    Password {
        user: String,
        password: String,
    },
    /// The same with a public key, in the form that it has in a file. The client has shown that it has the secret one, if
    /// `proven`. If not, it only asks whether it could log in with this one.
    Key {
        user: String,
        key: Vec<u8>,
        proven: bool,
    },
    /// The user is logged in, and wants this. Without a screen, a program reads and writes plain data.
    Start {
        run: Run,
        screen: Option<Screen>,
    },
    Size {
        columns: u32,
        rows: u32,
    },
    /// The name of a signal without `SIG`
    Signal(String),
}

/// What the keys of one direction are for
struct Keys {
    text: [u8; 32],
    length: [u8; 32],
}

impl Keys {
    fn new(key: &[u8]) -> Keys {
        Keys { text: key[..32].try_into().expect("32 bytes"), length: key[32..].try_into().expect("32 bytes") }
    }

    fn numbers(key: &[u8; 32], number: u32) -> ChaCha20 {
        let mut nonce = [0; 12];
        nonce[8..].copy_from_slice(&number.to_be_bytes());
        ChaCha20::new(&(*key).into(), &nonce.into())
    }

    fn length(&self, number: u32, bytes: &[u8]) -> usize {
        let mut length: [u8; 4] = bytes[..4].try_into().expect("4 bytes");
        Keys::numbers(&self.length, number).apply_keystream(&mut length);
        u32::from_be_bytes(length) as usize
    }

    /// The numbers for the text, and the sum of what is sent
    fn sum(&self, number: u32, sent: &[u8]) -> (ChaCha20, [u8; 16]) {
        let mut numbers = Keys::numbers(&self.text, number);
        let mut key = [0; 32];
        numbers.apply_keystream(&mut key);
        numbers.seek(64u32);
        (numbers, Poly1305::new(&key.into()).compute_unpadded(sent).into())
    }
}

/// An exchange of keys that has begun
#[derive(Default)]
struct Exchange {
    ours: Vec<u8>,
    theirs: Option<Vec<u8>>,
    hybrid: bool,
    /// The next message is one that the client sent on a guess, and which has to be ignored.
    skip: bool,
    /// What is used once the client says so
    next: Option<Keys>,
}

struct Channel {
    /// Its number at the client
    id: u32,
    /// How much the client takes
    room: u32,
    piece: usize,
    /// How much it may still send
    window: u32,
    screen: Option<Screen>,
    started: bool,
    /// Nothing more comes.
    ended: bool,
    closing: bool,
}

pub struct Server {
    key: HostKey,
    arrived: Vec<u8>,
    to_send: Vec<u8>,
    /// Messages that wait until the keys are exchanged
    held: Vec<Vec<u8>>,
    client: Option<Vec<u8>>,
    exchange: Option<Exchange>,
    session: Option<[u8; 32]>,
    receiving: Option<Keys>,
    sending: Option<Keys>,
    received: u32,
    sent: u32,
    /// How many bytes these keys were used for
    used: u64,
    /// Both sides count messages anew with each key, and allow nothing else during the first exchange.
    strict: bool,
    wants_extensions: bool,
    service: bool,
    /// The user and what was asked for, until there is an answer
    asked: Option<(String, Option<Vec<u8>>)>,
    logged_in: bool,
    events: VecDeque<Event>,
    channel: Option<Channel>,
    to_read: VecDeque<u8>,
    ended: bool,
    problem: Option<String>,
}

type Done<T = ()> = Result<T, &'static str>;

const SHORT: &str = "The client sent a message that is too short";
const ORDER: &str = "The client sent a message that isn't expected here";

impl Server {
    pub fn new(key: HostKey) -> Server {
        let mut server = Server {
            key,
            arrived: Vec::new(),
            to_send: [NAME, b"\r\n"].concat(),
            held: Vec::new(),
            client: None,
            exchange: None,
            session: None,
            receiving: None,
            sending: None,
            received: 0,
            sent: 0,
            used: 0,
            strict: false,
            wants_extensions: false,
            service: false,
            asked: None,
            logged_in: false,
            events: VecDeque::new(),
            channel: None,
            to_read: VecDeque::new(),
            ended: false,
            problem: None,
        };
        server.start_exchange();
        server
    }

    pub fn event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    /// Why the connection ended, if that wasn't as it should be
    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    /// Nothing more happens, once `to_send` has been sent.
    pub fn has_ended(&self) -> bool {
        self.ended
    }

    pub fn to_send(&mut self) -> &mut Vec<u8> {
        &mut self.to_send
    }

    pub fn receive(&mut self, data: &[u8]) {
        if self.ended {
            return;
        }
        self.arrived.extend_from_slice(data);
        loop {
            match self.next_message() {
                Ok(false) => break,
                Ok(true) if self.ended => break,
                Ok(true) => {}
                Err(why) => {
                    self.disconnect(why);
                    self.problem = Some(why.to_string());
                    break;
                }
            }
        }
    }

    /// Ends the connection, and tells the client why.
    pub fn disconnect(&mut self, why: &str) {
        if !self.ended {
            let mut m = alloc::vec![message::DISCONNECT];
            m.number(11);
            m.string(why.as_bytes());
            m.string(b"");
            self.send_now(&m);
            self.ended = true;
        }
    }

    // --- messages ---------------------------------------------------------

    /// Works on one message. False if it isn't there as a whole.
    fn next_message(&mut self) -> Done<bool> {
        if self.client.is_none() {
            let Some(end) = self.arrived.iter().position(|&b| b == b'\n') else {
                return if self.arrived.len() > 255 { Err("The client doesn't speak SSH") } else { Ok(false) };
            };
            let line: Vec<u8> = self.arrived.drain(..=end).collect();
            let line = line.trim_ascii_end();
            if !line.starts_with(b"SSH-2.0-") {
                return Err("The client doesn't speak SSH 2");
            }
            self.client = Some(line.to_vec());
            return Ok(true);
        }
        if self.arrived.len() < 4 {
            return Ok(false);
        }
        let (length, sum) = match &self.receiving {
            Some(keys) => (keys.length(self.received, &self.arrived), 16),
            None => (u32::from_be_bytes(self.arrived[..4].try_into().expect("4 bytes")) as usize, 0),
        };
        if !(8..=LONGEST).contains(&length) {
            return Err("The client sent a message with an impossible length");
        }
        let end = 4 + length;
        if self.arrived.len() < end + sum {
            return Ok(false);
        }
        let mut all: Vec<u8> = self.arrived.drain(..end + sum).collect();
        if let Some(keys) = &self.receiving {
            let (mut numbers, right) = keys.sum(self.received, &all[..end]);
            // How long this takes doesn't tell where the first difference is.
            if all[end..].iter().zip(right).fold(0, |d, (a, b)| d | (a ^ b)) != 0 {
                return Err("What arrived was changed on the way");
            }
            numbers.apply_keystream(&mut all[4..end]);
        }
        let padding = all[4] as usize;
        let text = all.get(5..end.saturating_sub(padding)).filter(|t| !t.is_empty()).ok_or(SHORT)?.to_vec();
        let number = self.received;
        self.received = self.received.wrapping_add(1);
        self.used += all.len() as u64;
        self.handle(&text, number)?;
        // One key is used for 1 GB at most, as RFC 4253 has it.
        if self.used > 1 << 30 && self.exchange.is_none() {
            self.start_exchange();
        }
        Ok(true)
    }

    /// Sends a message, or keeps it until the new keys are there.
    fn send(&mut self, message: Vec<u8>) {
        if self.exchange.is_some() {
            self.held.push(message);
        } else {
            self.send_now(&message);
        }
    }

    fn send_now(&mut self, message: &[u8]) {
        if self.ended {
            return;
        }
        // The length isn't part of what has to be a multiple of 8, if it is encrypted by itself.
        let extra = if self.sending.is_some() { 1 } else { 5 };
        let padding = 4 + (8 - (extra + message.len() + 4) % 8) % 8;
        let at = self.to_send.len();
        self.to_send.number((1 + message.len() + padding) as u32);
        self.to_send.push(padding as u8);
        self.to_send.extend_from_slice(message);
        let end = self.to_send.len();
        self.to_send.resize(end + padding, 0);
        random::fill(&mut self.to_send[end..]);
        if let Some(keys) = &self.sending {
            let (length, text) = self.to_send[at..].split_at_mut(4);
            Keys::numbers(&keys.length, self.sent).apply_keystream(length);
            keys.sum(self.sent, &[]).0.apply_keystream(text);
            let (_, sum) = keys.sum(self.sent, &self.to_send[at..]);
            self.to_send.extend_from_slice(&sum);
        }
        self.sent = self.sent.wrapping_add(1);
        self.used += (self.to_send.len() - at) as u64;
    }

    fn handle(&mut self, text: &[u8], number: u32) -> Done {
        let mut m = Reader(&text[1..]);
        let kind = text[0];
        if let Some(exchange) = &mut self.exchange {
            let first = self.session.is_none();
            let strict = self.strict && first;
            match kind {
                message::KEX_START if exchange.theirs.is_none() => return self.agree(text, number),
                message::KEX_ASK if exchange.theirs.is_some() && exchange.next.is_none() => {
                    if core::mem::take(&mut exchange.skip) {
                        return Ok(());
                    }
                    return self.exchange_keys(m.string()?);
                }
                message::NEW_KEYS if exchange.next.is_some() => return self.use_keys(),
                message::DISCONNECT => {}
                message::IGNORE | message::DEBUG | message::UNKNOWN if !strict => {}
                // Before the client knows that keys are exchanged again, it can send anything.
                _ if !first && exchange.theirs.is_none() => {}
                _ => return Err(ORDER),
            }
        }
        match kind {
            message::DISCONNECT => self.ended = true,
            message::IGNORE | message::DEBUG | message::UNKNOWN | message::EXTENSIONS => {}
            message::KEX_START => {
                self.start_exchange();
                return self.agree(text, number);
            }
            message::SERVICE => {
                let name = m.string()?;
                if name != b"ssh-userauth" {
                    return Err("The client asked for an unknown service");
                }
                self.service = true;
                let mut out = alloc::vec![message::SERVICE_OK];
                out.string(name);
                self.send(out);
            }
            message::LOG_IN if self.logged_in => {}
            message::LOG_IN if self.service && self.asked.is_none() => return self.log_in(m),
            message::GLOBAL if self.logged_in => {
                // Such as forwarding ports, which isn't possible, or asking whether the server is still there
                m.string()?;
                if m.byte()? != 0 {
                    self.send(alloc::vec![message::GLOBAL_FAILED]);
                }
            }
            message::GLOBAL_OK | message::GLOBAL_FAILED if self.logged_in => {}
            message::OPEN if self.logged_in => return self.open(m),
            message::ROOM..=message::ASK_FAILED if self.logged_in => return self.about_channel(kind, m),
            50..=100 => return Err(ORDER),
            _ => {
                let mut out = alloc::vec![message::UNKNOWN];
                out.number(number);
                self.send(out);
            }
        }
        Ok(())
    }

    // --- keys -------------------------------------------------------------

    fn start_exchange(&mut self) {
        let mut ours = alloc::vec![message::KEX_START];
        ours.extend_from_slice(&random::bytes::<16>());
        for names in
            [EXCHANGES, "ssh-ed25519", CIPHER, CIPHER, "hmac-sha2-256", "hmac-sha2-256", "none", "none", "", ""]
        {
            ours.string(names.as_bytes());
        }
        ours.extend_from_slice(&[0; 5]);
        self.send_now(&ours);
        self.exchange = Some(Exchange { ours, ..Exchange::default() });
    }

    /// Finds what both sides know.
    fn agree(&mut self, text: &[u8], number: u32) -> Done {
        let mut m = Reader(text.get(17..).ok_or(SHORT)?);
        let mut lists = [&[][..]; 10];
        for list in &mut lists {
            *list = m.string()?;
        }
        let guessed = m.byte()? != 0;
        let has = |list: usize, name: &str| lists[list].split(|&b| b == b',').any(|n| n == name.as_bytes());
        let ours = || EXCHANGES.split(',').take(3);
        let mut theirs = lists[0].split(|&b| b == b',');
        let method = theirs.find_map(|name| ours().find(|n| n.as_bytes() == name));
        let method = method.ok_or("The client knows neither mlkem768x25519-sha256 nor curve25519-sha256")?;
        if !has(1, "ssh-ed25519") {
            return Err("The client doesn't take Ed25519 keys");
        }
        if !has(2, CIPHER) || !has(3, CIPHER) {
            return Err("The client doesn't know chacha20-poly1305@openssh.com");
        }
        if !has(6, "none") || !has(7, "none") {
            return Err("The client insists on compression");
        }
        if self.session.is_none() {
            self.strict = has(0, "kex-strict-c-v00@openssh.com");
            self.wants_extensions = has(0, "ext-info-c");
            if self.strict && number != 0 {
                return Err(ORDER);
            }
        }
        let first = |list: usize| lists[list].split(|&b| b == b',').next();
        let wrong = first(0) != Some(method.as_bytes()) || first(1) != Some(b"ssh-ed25519");
        let exchange = self.exchange.as_mut().ok_or(ORDER)?;
        exchange.skip = guessed && wrong;
        exchange.hybrid = method == HYBRID;
        exchange.theirs = Some(text.to_vec());
        Ok(())
    }

    fn exchange_keys(&mut self, share: &[u8]) -> Done {
        const BAD: &str = "The client sent a key that can't be used";
        let exchange = self.exchange.as_mut().ok_or(ORDER)?;
        let secret = x25519_dalek::StaticSecret::from(random::bytes::<32>());
        let public = x25519_dalek::PublicKey::from(&secret).to_bytes();
        let curve = |other: &[u8]| {
            let other: [u8; 32] = other.try_into().map_err(|_| BAD)?;
            let shared = secret.diffie_hellman(&other.into());
            if shared.was_contributory() {
                Ok(shared.to_bytes())
            } else {
                Err(BAD)
            }
        };
        let mut shared = Vec::new();
        let answer = if exchange.hybrid {
            let (key, other) = share.split_at_checked(1184).ok_or(BAD)?;
            let key = key.try_into().map_err(|_| BAD)?;
            let key = ml_kem::EncapsulationKey::<ml_kem::MlKem768>::new(&key).map_err(|_| BAD)?;
            let (answer, first) = key.encapsulate_deterministic(&random::bytes::<32>().into());
            shared.string(&Sha256::new().chain_update(&first[..]).chain_update(curve(other)?).finalize());
            [&answer[..], &public].concat()
        } else {
            shared.big_number(&curve(share)?);
            public.to_vec()
        };
        let mut about = Vec::new();
        about.string(self.client.as_deref().unwrap_or_default());
        about.string(NAME);
        about.string(exchange.theirs.as_deref().unwrap_or_default());
        about.string(&exchange.ours);
        about.string(&self.key.public());
        about.string(share);
        about.string(&answer);
        about.extend_from_slice(&shared);
        let hash: [u8; 32] = Sha256::digest(&about).into();
        let session = *self.session.get_or_insert(hash);
        let key = |letter: u8| {
            let start = Sha256::new().chain_update(&shared).chain_update(hash);
            let first = start.clone().chain_update([letter]).chain_update(session).finalize();
            let second = start.chain_update(first).finalize();
            Keys::new(&[&first[..], &second[..]].concat())
        };
        exchange.next = Some(key(b'C'));
        let sending = key(b'D');

        let mut signature = Vec::new();
        signature.string(b"ssh-ed25519");
        signature.string(&self.key.0.sign(&hash).to_bytes());
        let mut out = alloc::vec![message::KEX_ANSWER];
        out.string(&self.key.public());
        out.string(&answer);
        out.string(&signature);
        self.send_now(&out);
        self.send_now(&[message::NEW_KEYS]);
        self.sending = Some(sending);
        if self.strict {
            self.sent = 0;
        }
        if core::mem::take(&mut self.wants_extensions) {
            let mut out = alloc::vec![message::EXTENSIONS];
            out.number(1);
            out.string(b"server-sig-algs");
            out.string(SIGNATURES.as_bytes());
            self.send_now(&out);
        }
        Ok(())
    }

    fn use_keys(&mut self) -> Done {
        self.receiving = self.exchange.take().and_then(|e| e.next);
        if self.strict {
            self.received = 0;
        }
        self.used = 0;
        for message in core::mem::take(&mut self.held) {
            self.send_now(&message);
        }
        Ok(())
    }

    // --- who it is --------------------------------------------------------

    fn log_in(&mut self, mut m: Reader) -> Done {
        let (user, service, method) = (m.text()?, m.string()?, m.string()?);
        if service != b"ssh-connection" {
            return Err("The client asked for an unknown service");
        }
        match method {
            b"password" => {
                let change = m.byte()? != 0;
                let password = m.text()?;
                self.asked = Some((user.clone(), None));
                if change {
                    self.answer(false);
                } else {
                    self.events.push_back(Event::Password { user, password });
                }
            }
            b"publickey" => {
                let signs = m.byte()? != 0;
                let (method, key) = (m.string()?, m.string()?);
                self.asked = Some((user.clone(), None));
                if signs {
                    let signature = m.string()?;
                    let mut text = Vec::new();
                    text.string(&self.session.ok_or(ORDER)?);
                    text.push(message::LOG_IN);
                    text.string(user.as_bytes());
                    text.string(service);
                    text.string(b"publickey");
                    text.push(1);
                    text.string(method);
                    text.string(key);
                    if verify(method, key, &text, signature).is_none() {
                        self.answer(false);
                        return Ok(());
                    }
                } else if !is_key_for(method, key) {
                    self.answer(false);
                    return Ok(());
                } else {
                    let mut ok = alloc::vec![message::KEY_OK];
                    ok.string(method);
                    ok.string(key);
                    self.asked = Some((user.clone(), Some(ok)));
                }
                self.events.push_back(Event::Key { user, key: key.to_vec(), proven: signs });
            }
            // The first question of a client is which ways there are.
            _ => {
                self.asked = Some((user, None));
                self.answer(false);
            }
        }
        Ok(())
    }

    /// Whether the user may log in with what the last event has
    pub fn answer(&mut self, yes: bool) {
        match self.asked.take() {
            None => {}
            Some((_, Some(ok))) if yes => self.send(ok),
            Some((_, None)) if yes => {
                self.logged_in = true;
                self.send(alloc::vec![message::LOG_IN_OK]);
            }
            Some(_) => {
                let mut out = alloc::vec![message::LOG_IN_FAILED];
                out.string(b"publickey,password");
                out.push(0);
                self.send(out);
            }
        }
    }

    // --- the session ------------------------------------------------------

    fn open(&mut self, mut m: Reader) -> Done {
        let kind = m.string()?;
        let (id, room, piece) = (m.number()?, m.number()?, m.number()?);
        let refusal = match kind {
            b"session" if self.channel.is_none() => None,
            b"session" => Some((4, "A connection can have one session")),
            _ => Some((1, "Ports can't be forwarded")),
        };
        let mut out = alloc::vec![if refusal.is_some() { message::OPEN_FAILED } else { message::OPEN_OK }];
        out.number(id);
        if let Some((code, why)) = refusal {
            out.number(code);
            out.string(why.as_bytes());
            out.string(b"");
        } else {
            out.number(0);
            out.number(WINDOW);
            out.number(PIECE as u32);
            self.channel = Some(Channel {
                id,
                room,
                piece: (piece as usize).clamp(1, PIECE),
                window: WINDOW,
                screen: None,
                started: false,
                ended: false,
                closing: false,
            });
        }
        self.send(out);
        Ok(())
    }

    fn about_channel(&mut self, kind: u8, mut m: Reader) -> Done {
        let own = m.number()?;
        let channel = self.channel.as_mut().filter(|_| own == 0).ok_or("The client used a session that isn't open")?;
        match kind {
            message::ROOM => channel.room = channel.room.saturating_add(m.number()?),
            message::DATA | message::MORE_DATA => {
                if kind == message::MORE_DATA {
                    m.number()?;
                }
                let data = m.string()?;
                channel.window = channel.window.checked_sub(data.len() as u32).ok_or("The client sent too much")?;
                if !channel.ended {
                    self.to_read.extend(data);
                }
            }
            message::END => channel.ended = true,
            message::CLOSE => {
                channel.ended = true;
                if !channel.closing {
                    let id = channel.id;
                    channel.closing = true;
                    let mut out = alloc::vec![message::CLOSE];
                    out.number(id);
                    self.send(out);
                }
                self.ended = true;
            }
            message::ASK => return self.ask(m),
            message::ASK_OK | message::ASK_FAILED => {}
            _ => return Err(ORDER),
        }
        Ok(())
    }

    fn ask(&mut self, mut m: Reader) -> Done {
        let Some(channel) = &mut self.channel else { return Err(ORDER) };
        let what = m.string()?;
        let wants_answer = m.byte()? != 0;
        let run = match what {
            b"shell" => Some(Run::Shell),
            b"exec" => Some(Run::Command(m.string()?.to_vec())),
            b"subsystem" => Some(Run::Service(m.text()?)),
            _ => None,
        };
        let ok = match (run, what) {
            (Some(run), _) if !channel.started => {
                channel.started = true;
                self.events.push_back(Event::Start { run, screen: channel.screen.clone() });
                true
            }
            (_, b"pty-req") if !channel.started => {
                channel.screen = Some(Screen { kind: m.text()?, columns: m.number()?, rows: m.number()? });
                true
            }
            (_, b"window-change") => {
                self.events.push_back(Event::Size { columns: m.number()?, rows: m.number()? });
                true
            }
            (_, b"signal") => {
                self.events.push_back(Event::Signal(m.text()?));
                true
            }
            _ => false,
        };
        if wants_answer {
            let mut out = alloc::vec![if ok { message::ASK_OK } else { message::ASK_FAILED }];
            out.number(channel.id);
            self.send(out);
        }
        Ok(())
    }

    /// How much there is to read
    pub fn unread(&self) -> usize {
        self.to_read.len()
    }

    /// The client said that nothing more comes, or isn't there any more.
    pub fn input_has_ended(&self) -> bool {
        self.ended || self.channel.as_ref().is_some_and(|c| c.ended)
    }

    pub fn read(&mut self, out: &mut [u8]) -> usize {
        let n = out.len().min(self.to_read.len());
        for (to, byte) in out.iter_mut().zip(self.to_read.drain(..n)) {
            *to = byte;
        }
        let left = self.to_read.len() as u32;
        if let Some(channel) = self.channel.as_mut().filter(|c| !c.ended && c.window + left < WINDOW / 2) {
            let more = WINDOW - channel.window - left;
            channel.window += more;
            let mut message = alloc::vec![message::ROOM];
            message.number(channel.id);
            message.number(more);
            self.send(message);
        }
        n
    }

    /// How much the client takes now
    pub fn room(&self) -> usize {
        match &self.channel {
            Some(c) if !self.ended && !c.closing && self.exchange.is_none() => c.room as usize,
            _ => 0,
        }
    }

    /// Sends a part of what a program writes, as an error message or not, and says how much.
    pub fn write(&mut self, data: &[u8], error: bool) -> usize {
        let n = data.len().min(self.room());
        let Some(channel) = &mut self.channel else { return 0 };
        channel.room -= n as u32;
        let (id, piece) = (channel.id, channel.piece);
        for part in data[..n].chunks(piece) {
            let mut out = alloc::vec![if error { message::MORE_DATA } else { message::DATA }];
            out.number(id);
            if error {
                out.number(1);
            }
            out.string(part);
            self.send(out);
        }
        n
    }

    /// The program has ended with this status. Nothing can be written after that.
    pub fn finish(&mut self, status: u32) {
        let Some(channel) = self.channel.as_mut().filter(|c| !c.closing) else { return };
        channel.closing = true;
        let id = channel.id;
        let mut out = alloc::vec![message::ASK];
        out.number(id);
        out.string(b"exit-status");
        out.push(0);
        out.number(status);
        self.send(out);
        for kind in [message::END, message::CLOSE] {
            let mut out = alloc::vec![kind];
            out.number(id);
            self.send(out);
        }
    }
}

// --- the keys of users ----------------------------------------------------

/// Whether a method of signing is for this kind of key
fn is_key_for(method: &[u8], key: &[u8]) -> bool {
    let kind = Reader(key).string().unwrap_or_default();
    match method {
        b"ssh-ed25519" | b"ecdsa-sha2-nistp256" => kind == method,
        b"rsa-sha2-256" | b"rsa-sha2-512" => kind == b"ssh-rsa",
        _ => false,
    }
}

fn verify(method: &[u8], key: &[u8], text: &[u8], signature: &[u8]) -> Option<()> {
    if !is_key_for(method, key) {
        return None;
    }
    let (mut key, mut signature) = (Reader(key), Reader(signature));
    key.string().ok()?;
    if signature.string().ok()? != method {
        return None;
    }
    let signature = signature.string().ok()?;
    match method {
        b"ssh-ed25519" => {
            let key = ed25519_dalek::VerifyingKey::from_bytes(key.string().ok()?.try_into().ok()?).ok()?;
            key.verify_strict(text, &ed25519_dalek::Signature::from_slice(signature).ok()?).ok()
        }
        b"ecdsa-sha2-nistp256" => {
            use p256::ecdsa::signature::Verifier;
            if key.string().ok()? != b"nistp256" {
                return None;
            }
            let key = p256::ecdsa::VerifyingKey::from_sec1_bytes(key.string().ok()?).ok()?;
            let mut parts = Reader(signature);
            let (r, s) = (fixed(parts.string().ok()?)?, fixed(parts.string().ok()?)?);
            key.verify(text, &p256::ecdsa::Signature::from_scalars(r, s).ok()?).ok()
        }
        _ => {
            use rsa::traits::PublicKeyParts;
            let (e, n) = (key.string().ok()?, key.string().ok()?);
            let number = rsa::BoxedUint::from_be_slice_vartime;
            let key = rsa::PublicKey::new(number(n), number(e)).ok().filter(|k| k.size() >= 256)?;
            if method == b"rsa-sha2-256" {
                key.verify(rsa::Pkcs1v15Sign::new::<Sha256>(), &Sha256::digest(text), signature).ok()
            } else {
                key.verify(rsa::Pkcs1v15Sign::new::<Sha512>(), &Sha512::digest(text), signature).ok()
            }
        }
    }
}

/// A number of any length as one with 32 bytes
fn fixed(number: &[u8]) -> Option<[u8; 32]> {
    let start = number.iter().position(|&b| b != 0).unwrap_or(number.len());
    let number = &number[start..];
    let mut out = [0; 32];
    out.get_mut(32usize.checked_sub(number.len())?..)?.copy_from_slice(number);
    Some(out)
}

/// Whether a file such as `authorized_keys` has a key. Each line is the kind of a key, the key, and any text. Lines that
/// start with options are left out, since this doesn't know what they would forbid.
pub fn has_key(file: &str, key: &[u8]) -> bool {
    file.lines().any(|line| {
        let mut words = line.split_ascii_whitespace();
        let kind = words.next().unwrap_or("");
        let there = words.next().and_then(from_base64);
        !kind.starts_with('#')
            && there.is_some_and(|k| k == key && Reader(&k).string().is_ok_and(|name| name == kind.as_bytes()))
    })
}

const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn to_base64(data: &[u8]) -> String {
    let mut out = String::new();
    for part in data.chunks(3) {
        let bits = part.iter().fold(0u32, |all, &b| all << 8 | b as u32) << (8 * (3 - part.len()));
        for i in 0..4 {
            let letter = LETTERS[(bits >> (18 - 6 * i) & 63) as usize] as char;
            out.push(if i <= part.len() { letter } else { '=' });
        }
    }
    out
}

fn from_base64(text: &str) -> Option<Vec<u8>> {
    let (mut out, mut bits, mut n) = (Vec::new(), 0u32, 0);
    for letter in text.trim_end_matches('=').bytes() {
        bits = bits << 6 | LETTERS.iter().position(|&l| l == letter)? as u32;
        n += 6;
        if n >= 8 {
            n -= 8;
            out.push((bits >> n) as u8);
        }
    }
    Some(out)
}

// --- the parts of a message -----------------------------------------------

trait Put {
    fn number(&mut self, n: u32);
    fn string(&mut self, data: &[u8]);
    fn big_number(&mut self, data: &[u8]);
}

impl Put for Vec<u8> {
    fn number(&mut self, n: u32) {
        self.extend_from_slice(&n.to_be_bytes());
    }
    fn string(&mut self, data: &[u8]) {
        self.number(data.len() as u32);
        self.extend_from_slice(data);
    }
    /// Without zeros at the start, but with one if it would look like a negative number
    fn big_number(&mut self, data: &[u8]) {
        let start = data.iter().position(|&b| b != 0).unwrap_or(data.len());
        let data = &data[start..];
        let zero = data.first().is_some_and(|b| b & 0x80 != 0);
        self.number((data.len() + zero as usize) as u32);
        if zero {
            self.push(0);
        }
        self.extend_from_slice(data);
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Done<&'a [u8]> {
        let (first, rest) = self.0.split_at_checked(n).ok_or(SHORT)?;
        self.0 = rest;
        Ok(first)
    }
    fn byte(&mut self) -> Done<u8> {
        Ok(self.take(1)?[0])
    }
    fn number(&mut self) -> Done<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().expect("4 bytes")))
    }
    fn string(&mut self) -> Done<&'a [u8]> {
        let n = self.number()? as usize;
        self.take(n)
    }
    fn text(&mut self) -> Done<String> {
        String::from_utf8(self.string()?.to_vec()).map_err(|_| "The client sent a text that isn't UTF-8")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_and_bytes() {
        for text in [&b""[..], b"a", b"ab", b"abc", b"abcd"] {
            assert_eq!(from_base64(&to_base64(text)).unwrap(), text);
        }
        assert_eq!(to_base64(b"kiwi"), "a2l3aQ==");
        assert_eq!(from_base64("a b"), None);
    }

    #[test]
    fn keys_in_a_file() {
        let key = HostKey::new(&[7; 32]);
        let line = key.line();
        assert!(has_key(&format!("# mine\n{line} me@here\n"), &key.public()));
        for file in ["", &format!("#{line}"), &format!("no-pty {line}"), &line.replace("ssh-ed25519 ", "ssh-rsa ")] {
            assert!(!has_key(file, &key.public()), "{file}");
        }
    }

    /// Whatever arrives, the server answers or ends the connection.
    #[test]
    fn nonsense_ends_the_connection() {
        for start in [
            &b"GET / HTTP/1.1\r\n"[..],
            &[0; 300],
            b"SSH-2.0-x\r\n\xff\xff\xff\xff\xff",
            b"SSH-2.0-x\r\n\0\0\0\x0c\xff\x14123456789012",
        ] {
            let mut server = Server::new(HostKey::new(&[1; 32]));
            server.receive(start);
            assert!(server.has_ended() && server.problem().is_some(), "{start:?}");
        }
    }

    #[test]
    fn nothing_before_the_login() {
        let mut server = Server::new(HostKey::new(&[1; 32]));
        server.exchange = None;
        for kind in [message::OPEN, message::DATA, message::ASK, message::GLOBAL, message::LOG_IN] {
            assert_eq!(server.handle(&[kind, 0, 0, 0, 0], 0), Err(ORDER));
        }
    }
}
