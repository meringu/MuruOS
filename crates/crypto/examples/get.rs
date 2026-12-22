//! `cargo run -p muru-crypto --example get -- HOST [PORT]`: asks a real server for its page.

use muru_crypto::{random, tls};
use std::io::{Read, Write};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    tls::set_time(time.as_secs());
    random::mix(&time.as_nanos().to_le_bytes());
    let port = args.get(1).map_or(443, |p| p.parse().unwrap());
    let mut wire = std::net::TcpStream::connect((&args[0][..], port)).unwrap();
    let mut session = tls::Session::client(&args[0], b"").unwrap();
    let (mut asked, mut part) = (false, [0; 4096]);
    loop {
        if session.is_ready() && !asked {
            asked = true;
            session.write(format!("GET / HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n", args[0]).as_bytes());
        }
        wire.write_all(&std::mem::take(session.to_send())).unwrap();
        match session.read(&mut part) {
            tls::Read::Bytes(n) => std::io::stdout().write_all(&part[..n]).unwrap(),
            tls::Read::End => return,
            tls::Read::Failed => panic!("{}", session.problem().unwrap()),
            tls::Read::Later => match wire.read(&mut part).unwrap() {
                0 => return,
                n => session.receive(&part[..n]),
            },
        }
    }
}
