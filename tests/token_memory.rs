#![cfg(target_os = "linux")]
#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::indexing_slicing
)]

use std::ffi::OsString;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::FileExt;
use std::process::{Command, Stdio};

use kino_donor::config::{Config, Secret};
use kino_donor::hub::http::HubClient;
use kino_donor::hub::tunnel::{TlsSetup, connect};

const NO_SERVER: u16 = 1;
const CHUNK: usize = 1024 * 1024;

fn generated(mut seed: u32) -> String {
    let mut text = String::with_capacity(64);
    for _ in 0..64 {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        text.push(char::from(b'a' + (seed >> 24) as u8 % 26));
    }
    text
}

fn token() -> String {
    generated(1)
}

fn marker() -> String {
    generated(2)
}

fn count_in_memory(pid: u32, text: &str) -> usize {
    let wanted = &text.as_bytes()[32..];
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).unwrap();
    let memory = File::open(format!("/proc/{pid}/mem")).unwrap();
    let mut found = 0;
    for line in maps.lines().filter(|line| line.contains(" rw")) {
        let (start, end) = line.split_once(' ').unwrap().0.split_once('-').unwrap();
        let mut offset = u64::from_str_radix(start, 16).unwrap();
        let end = u64::from_str_radix(end, 16).unwrap();
        let mut tail = Vec::new();
        while offset < end {
            let length = CHUNK.min(usize::try_from(end - offset).unwrap());
            let kept = tail.len();
            tail.resize(kept + length, 0);
            if memory.read_exact_at(&mut tail[kept..], offset).is_err() {
                break;
            }
            found += tail
                .windows(wanted.len())
                .filter(|window| *window == wanted)
                .count();
            tail.drain(..tail.len() - (wanted.len() - 1));
            offset += length as u64;
        }
    }
    found
}

#[test]
#[ignore = "started by the tests in this file"]
fn token_memory_child() {
    let Some(port) = std::env::var_os("TOKEN_MEMORY_PORT") else {
        return;
    };
    let hub_url = format!("http://127.0.0.1:{}", port.to_str().unwrap());
    let (mut config, _) = Config::from_lookup(&|name| match name {
        "HUB_URL" => Some(OsString::from(&hub_url)),
        "ALLOW_INSECURE_HTTP" => Some(OsString::from("1")),
        "DONOR_TOKEN" => Some(OsString::from("replaced-below")),
        _ => None,
    })
    .unwrap();
    config.token = Secret::from(token());
    let tls = TlsSetup::new(&config).unwrap();
    let marker = marker();
    println!("prepared");
    if port.to_str() == Some(&NO_SERVER.to_string()) {
        drop(HubClient::new(&config, &tls));
    } else {
        drop(connect(&config, &tls).unwrap());
    }
    drop(config);
    println!("ready");
    let _ = std::io::stdin().read(&mut [0u8; 1]);
    assert_eq!(marker.len(), 64);
}

fn assert_no_token_left(port: u16) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "--nocapture",
            "--test-threads=1",
            "token_memory_child",
        ])
        .env("TOKEN_MEMORY_PORT", port.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let ready = lines.any(|line| line.unwrap().ends_with("ready"));
    let found = (
        count_in_memory(child.id(), &marker()),
        count_in_memory(child.id(), &token()),
    );
    drop(child.stdin.take());
    let _ = child.wait();
    assert!(ready);
    assert!(found.0 > 0, "the marker was not found");
    assert_eq!(found.1, 0, "copies of the token are left in memory");
}

#[test]
fn http_client_leaves_no_token_in_memory() {
    assert_no_token_left(NO_SERVER);
}

#[test]
fn tunnel_request_leaves_no_token_in_memory() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0u8; 1];
            stream.read_exact(&mut byte).unwrap();
            head.extend(byte);
        }
        stream
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
            .unwrap();
        head
    });
    assert_no_token_left(port);
    let head = String::from_utf8(server.join().unwrap()).unwrap();
    assert!(head.contains(&format!("X-Donor-Token: {}\r\n", token())));
}
