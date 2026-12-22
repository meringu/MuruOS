//! Two sides in one program. The keys in `tests/keys` are for this only.

use muru_crypto::random;
use muru_crypto::tls::{set_time, Identity, Read, Session};
use std::sync::Mutex;

/// The tests share the clock.
static CLOCK: Mutex<()> = Mutex::new(());
const NOW: u64 = 1_800_000_000;

fn key(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/tests/keys/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

fn server(name: &str) -> Session {
    Session::server(&Identity::new(&key(&format!("{name}.pem")), &key(&format!("{name}.key"))).unwrap()).unwrap()
}

/// Carries what each side sends to the other, a few bytes at a time, until there is nothing more.
fn talk(a: &mut Session, b: &mut Session, step: usize) {
    loop {
        let (from_a, from_b) = (std::mem::take(a.to_send()), std::mem::take(b.to_send()));
        if from_a.is_empty() && from_b.is_empty() {
            return;
        }
        from_a.chunks(step).for_each(|part| b.receive(part));
        from_b.chunks(step).for_each(|part| a.receive(part));
    }
}

fn read_all(s: &mut Session) -> (Vec<u8>, Read) {
    let (mut all, mut part) = (vec![], [0; 1000]);
    loop {
        match s.read(&mut part) {
            Read::Bytes(n) => all.extend_from_slice(&part[..n]),
            end => return (all, end),
        }
    }
}

#[test]
fn both_ways() {
    let _clock = CLOCK.lock().unwrap();
    set_time(NOW);
    random::mix(b"test");
    for (name, step) in [("p256", 1), ("ed25519", 1000), ("rsa", 77), ("p256", 100_000)] {
        let (mut a, mut b) = (Session::client("muru.test", &key("ca.pem")).unwrap(), server(name));
        assert_eq!(a.write(b"too early"), 0);
        talk(&mut a, &mut b, step);
        assert!(a.is_ready() && b.is_ready(), "{name}: {:?} {:?}", a.problem(), b.problem());
        let data: Vec<u8> = (0..100_000u32).map(|n| (n.wrapping_mul(n) >> 5) as u8).collect();
        let mut rest = &data[..];
        while !rest.is_empty() {
            rest = &rest[a.write(rest)..];
            talk(&mut a, &mut b, step);
        }
        assert!(read_all(&mut b) == (data, Read::Later));
        assert_eq!(b.write(b"thanks"), 6);
        b.close();
        assert_eq!(b.write(b"more"), 0);
        talk(&mut a, &mut b, step);
        assert_eq!(read_all(&mut a), (b"thanks".to_vec(), Read::End));
        // The other direction is still open.
        assert_eq!(a.write(b"bye"), 3);
        a.close();
        talk(&mut a, &mut b, step);
        assert_eq!(read_all(&mut b), (b"bye".to_vec(), Read::End));
    }
}

#[test]
fn who_the_server_is() {
    let _clock = CLOCK.lock().unwrap();
    let ca = key("ca.pem");
    for (name, more, time, want) in [
        ("other.test", &ca[..], NOW, "The certificate of the server is for another name"),
        ("muru.test", b"", NOW, "The certificate of the server isn't from an authority that is known here"),
        ("muru.test", &ca, 9_000_000_000, "The certificate of the server is too old"),
        ("muru.test", &ca, 0, "The certificate of the server is for a later time than this computer has"),
    ] {
        set_time(time);
        let (mut a, mut b) = (Session::client(name, more).unwrap(), server("p256"));
        talk(&mut a, &mut b, 500);
        assert_eq!(a.problem(), Some(want));
        assert_eq!((a.is_ready(), a.write(b"secret")), (false, 0));
        assert_eq!(a.read(&mut [0; 9]), Read::Failed);
        assert!(b.problem().unwrap().starts_with("The other side"), "{:?}", b.problem());
    }
}

#[test]
fn changed_on_the_way() {
    let _clock = CLOCK.lock().unwrap();
    set_time(NOW);
    let (mut a, mut b) = (Session::client("muru.test", &key("ca.pem")).unwrap(), server("p256"));
    talk(&mut a, &mut b, 500);
    a.write(b"pay 10");
    let mut data = std::mem::take(a.to_send());
    data[7] ^= 1;
    b.receive(&data);
    assert_eq!(b.read(&mut [0; 9]), Read::Failed);
    assert_eq!(b.problem(), Some("What arrived was changed on the way"));
    let mut web = Session::client("muru.test", b"").unwrap();
    web.receive(b"HTTP/1.1 400 Bad Request\r\n\r\n");
    assert_eq!(web.problem(), Some("The other side doesn't speak TLS"));
    assert!(Session::client("not a name", b"").is_err());
    assert!(Identity::new(&key("p256.pem"), &key("rsa.key")).is_err());
}
