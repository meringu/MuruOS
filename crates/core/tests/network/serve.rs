//! A web server that is written in Rust, for the test of the network: `serve PORT ANSWERS`

use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpListener};
use std::os::fd::FromRawFd;

#[link(wasm_import_module = "muruos")]
unsafe extern "C" {
    /// WASI has no function that opens a port.
    fn listen(port: i32) -> i32;
}

fn main() -> std::io::Result<()> {
    let numbers: Vec<i32> = std::env::args().skip(1).map(|a| a.parse().expect("a number")).collect();
    let port = unsafe { listen(numbers[0]) };
    assert!(port >= 0, "the port can't be opened: {port}");
    let port = unsafe { TcpListener::from_raw_fd(port) };
    // Nobody is there yet.
    port.set_nonblocking(true)?;
    assert_eq!(port.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    port.set_nonblocking(false)?;
    println!("ready");
    for _ in 0..numbers[1] {
        let mut stream = port.accept()?.0;
        let mut lines = BufReader::new(&stream).lines();
        let first = lines.next().unwrap()?;
        while !lines.next().unwrap()?.is_empty() {}
        let path = first.split(' ').nth(1).unwrap();
        write!(stream, "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")?;
        for word in ["Rust", " has ", path, "\n"] {
            write!(stream, "{:x}\r\n{word}\r\n", word.len())?;
        }
        write!(stream, "0\r\n\r\n")?;
        stream.shutdown(Shutdown::Write)?;
    }
    Ok(())
}
