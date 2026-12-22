//! Logs in with the `ssh` program of this computer.

use muru_crypto::random;
use muru_crypto::ssh::{has_key, Event, HostKey, Run, Screen, Server};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::Duration;

/// Accepts one connection. What runs there writes back what it reads, and then ends with status 7.
fn serve(listener: TcpListener, keys: String) -> Vec<Event> {
    let (mut stream, _) = listener.accept().unwrap();
    stream.set_read_timeout(Some(Duration::from_millis(5))).unwrap();
    let mut server = Server::new(HostKey::new(&[9; 32]));
    let (mut events, mut data, mut echo) = (Vec::new(), [0; 50_000], Vec::new());
    let mut started = false;
    loop {
        let out = std::mem::take(server.to_send());
        if stream.write_all(&out).is_err() || server.has_ended() {
            assert_eq!(server.problem(), None);
            return events;
        }
        match stream.read(&mut data) {
            Ok(0) => return events,
            Ok(n) => server.receive(&data[..n]),
            Err(_) => {}
        }
        while let Some(event) = server.event() {
            match &event {
                Event::Password { user, password } => server.answer(user == "muru" && password == "kia ora"),
                Event::Key { user, key, .. } => server.answer(user == "muru" && has_key(&keys, key)),
                Event::Start { .. } => {
                    started = true;
                    server.write(b"a warning\n", true);
                }
                _ => {}
            }
            events.push(event);
        }
        let n = server.read(&mut data);
        echo.extend_from_slice(&data[..n]);
        let n = server.write(&echo, false);
        echo.drain(..n);
        if started && server.input_has_ended() && server.unread() == 0 && echo.is_empty() {
            server.finish(7);
        }
    }
}

fn folder(name: &str) -> PathBuf {
    let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

fn new_key(folder: &std::path::Path, kind: &[&str]) -> (String, String) {
    let file = folder.join("key");
    let done = Command::new("ssh-keygen").args(["-q", "-N", "", "-f"]).arg(&file).arg("-t").args(kind).status();
    assert!(done.unwrap().success());
    (file.to_str().unwrap().into(), std::fs::read_to_string(folder.join("key.pub")).unwrap())
}

fn ssh(name: &str, keys: &str, options: &[&str], input: &[u8], ask: &str) -> (Output, Vec<Event>) {
    random::mix(b"for the test");
    let folder = folder(&format!("ssh-{name}-client"));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let keys = keys.to_string();
    let server = thread::spawn(move || serve(listener, keys));
    let known = folder.join("known");
    std::fs::write(&known, format!("[127.0.0.1]:{port} {}\n", HostKey::new(&[9; 32]).line())).unwrap();
    let answers = folder.join("answers");
    std::fs::write(&answers, format!("#!/bin/sh\necho '{ask}'\n")).unwrap();
    std::fs::set_permissions(&answers, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let mut client = Command::new("ssh")
        .args(["-F", "none", "-p", &port, "-o", "StrictHostKeyChecking=yes", "-o", "IdentityAgent=none"])
        .args(["-o", "NumberOfPasswordPrompts=1", "-o", "IdentitiesOnly=yes", "-o"])
        .arg(format!("UserKnownHostsFile={}", known.display()))
        .args(options)
        .env("SSH_ASKPASS", &answers)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut to = client.stdin.take().unwrap();
    let input = input.to_vec();
    let writer = thread::spawn(move || drop(to.write_all(&input)));
    let output = client.wait_with_output().unwrap();
    writer.join().unwrap();
    (output, server.join().unwrap())
}

#[test]
fn a_command_with_each_kind_of_key() {
    for kind in [&["ed25519"][..], &["ecdsa", "-b", "256"], &["rsa", "-b", "2048"]] {
        let (file, public) = new_key(&folder(&format!("ssh-{}", kind[0])), kind);
        let (out, events) = ssh(kind[0], &public, &["-i", &file, "muru@127.0.0.1", "wc -c"], b"some text", "");
        let errors = String::from_utf8_lossy(&out.stderr);
        assert_eq!((out.status.code(), &out.stdout[..], &*errors), (Some(7), &b"some text"[..], "a warning\n"));
        let last = events.last().unwrap();
        assert_eq!(last, &Event::Start { run: Run::Command(b"wc -c".to_vec()), screen: None });
    }
}

/// 5 MB in each direction, with new keys after every megabyte, and each way to agree on them
#[test]
fn much_data_and_new_keys() {
    let input: Vec<u8> = (0..5_000_000u32).map(|i| (i.wrapping_mul(i) >> 7) as u8).collect();
    for method in ["mlkem768x25519-sha256", "curve25519-sha256"] {
        let method = format!("KexAlgorithms={method}");
        let options = ["-o", "RekeyLimit=1M", "-o", &method, "muru@127.0.0.1", "cat"];
        let (out, _) = ssh(&method[14..], "", &options, &input, "kia ora");
        assert_eq!(out.status.code(), Some(7), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(out.stdout == input);
    }
}

#[test]
fn a_shell_with_a_terminal() {
    let (out, events) = ssh("shell", "", &["-tt", "muru@127.0.0.1"], b"", "kia ora");
    assert_eq!(out.status.code(), Some(7), "{}", String::from_utf8_lossy(&out.stderr));
    let Some(Event::Start { run: Run::Shell, screen: Some(Screen { .. }) }) = events.last() else {
        panic!("{events:?}")
    };
}

#[test]
fn others_stay_outside() {
    let (file, _) = new_key(&folder("ssh-other"), &["ed25519"]);
    let (out, events) = ssh("outside", "", &["-i", &file, "muru@127.0.0.1", "true"], b"", "wrong");
    assert_eq!(out.status.code(), Some(255));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Permission denied"));
    assert!(!events.iter().any(|e| matches!(e, Event::Start { .. })) && events.len() == 2, "{events:?}");
}
