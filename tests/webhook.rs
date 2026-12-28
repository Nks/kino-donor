#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use kino_donor::config::Secret;
use kino_donor::webhook;

const TOKEN: &str = "right-token-0123456789";
const REFUSED: &str = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const ACCEPTED: &str = "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n";

struct Receiver {
    address: SocketAddr,
    calls: Arc<AtomicUsize>,
}

impl Receiver {
    fn start() -> Self {
        let listener = webhook::open(0).unwrap();
        let port = listener.local_addr().unwrap().port();
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        thread::spawn(move || {
            webhook::serve(&listener, &Secret::from(TOKEN), || {
                counted.fetch_add(1, Ordering::SeqCst);
            });
        });
        Self {
            address: SocketAddr::from(([127, 0, 0, 1], port)),
            calls,
        }
    }

    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(self.address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        stream
    }

    fn send(&self, request: &[u8]) -> String {
        let mut stream = self.connect();
        stream.write_all(request).unwrap();
        answer(&mut stream)
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

fn answer(stream: &mut TcpStream) -> String {
    let mut text = String::new();
    stream.read_to_string(&mut text).unwrap();
    text
}

fn call(headers: &str) -> String {
    format!("POST /webhook/{TOKEN} HTTP/1.1\r\nHost: agent\r\n{headers}\r\n")
}

#[test]
fn only_a_post_with_the_right_token_counts() {
    let receiver = Receiver::start();
    let other = "x".repeat(TOKEN.len());
    let refused = [
        format!("GET /webhook/{TOKEN} HTTP/1.1\r\n\r\n"),
        format!("PUT /webhook/{TOKEN} HTTP/1.1\r\n\r\n"),
        format!("post /webhook/{TOKEN} HTTP/1.1\r\n\r\n"),
        format!("POST /webhook/{other} HTTP/1.1\r\n\r\n"),
        format!("POST /webhook/{TOKEN}0 HTTP/1.1\r\n\r\n"),
        format!("POST /webhook/{} HTTP/1.1\r\n\r\n", TOKEN.split_at(21).0),
        format!("POST /webhook/{TOKEN}/ HTTP/1.1\r\n\r\n"),
        format!("POST /{TOKEN} HTTP/1.1\r\n\r\n"),
        format!("POST /webhook/{TOKEN}\r\n\r\n"),
        format!("POST /webhook/{TOKEN} RTSP/1.0\r\n\r\n"),
        format!("POST / HTTP/1.1\r\nX: /webhook/{TOKEN} HTTP/1.1\r\n\r\n"),
        "POST /webhook/ HTTP/1.1\r\n\r\n".to_owned(),
        "POST /webhook HTTP/1.1\r\n\r\n".to_owned(),
        "\r\n\r\n".to_owned(),
        "\0\u{fffd}\r\n\r\n".to_owned(),
    ];
    for request in refused {
        assert_eq!(receiver.send(request.as_bytes()), REFUSED, "{request:?}");
    }
    assert_eq!(receiver.calls(), 0);
    assert_eq!(receiver.send(call("").as_bytes()), ACCEPTED);
    let old = format!("POST /webhook/{TOKEN} HTTP/1.0\r\n\r\n");
    assert_eq!(receiver.send(old.as_bytes()), ACCEPTED);
    assert_eq!(receiver.calls(), 2);
}

#[test]
fn content_is_read_to_its_end_before_the_answer() {
    let receiver = Receiver::start();
    let picture = vec![b'p'; 3_000_000];
    let mut stream = receiver.connect();
    stream
        .write_all(call(&format!("content-LENGTH: {}\r\n", picture.len())).as_bytes())
        .unwrap();
    stream.write_all(&picture[..1_500_000]).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let early = stream.read(&mut [0; 1]).unwrap_err();
    assert!(matches!(
        early.kind(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut
    ));
    stream.write_all(&picture[1_500_000..]).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    assert_eq!(answer(&mut stream), ACCEPTED);
    assert_eq!(receiver.calls(), 1);
}

#[test]
fn content_without_a_length_does_not_break_the_connection() {
    let receiver = Receiver::start();
    let mut stream = receiver.connect();
    stream
        .write_all(call("Transfer-Encoding: chunked\r\n").as_bytes())
        .unwrap();
    for _ in 0..20 {
        stream.write_all(b"5\r\nhello\r\n").unwrap();
        thread::sleep(Duration::from_millis(10));
    }
    stream.write_all(b"0\r\n\r\n").unwrap();
    assert_eq!(answer(&mut stream), ACCEPTED);
}

#[test]
fn an_oversized_header_gets_the_same_refusal() {
    let receiver = Receiver::start();
    let request = call(&format!("X-Long: {}\r\n", "x".repeat(200_000)));
    let mut stream = receiver.connect();
    for part in request.as_bytes().chunks(10_000) {
        stream
            .write_all(part)
            .expect("connection broken while sending");
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(answer(&mut stream), REFUSED);
    assert_eq!(receiver.calls(), 0);
}

#[test]
fn oversized_content_is_cut_off_and_the_next_call_works() {
    let receiver = Receiver::start();
    let mut stream = receiver.connect();
    stream
        .write_all(call("Content-Length: 999999999999\r\n").as_bytes())
        .unwrap();
    let block = vec![b'x'; 65_536];
    let started = Instant::now();
    let mut sent = 0;
    while stream.write_all(&block).is_ok() {
        sent += block.len();
        assert!(started.elapsed() < Duration::from_secs(8), "never cut off");
    }
    assert!(sent < 40_000_000, "read on after the limit: {sent}");
    assert_eq!(receiver.send(call("").as_bytes()), ACCEPTED);
    assert_eq!(receiver.calls(), 2);
}

#[test]
fn a_slow_sender_delays_the_next_call_by_a_few_seconds_only() {
    for (start, counted, limit) in [
        (String::new(), 0, 3_500),
        (call("Content-Length: 50\r\n"), 1, 8_000),
    ] {
        let receiver = Receiver::start();
        let mut slow = receiver.connect();
        slow.write_all(start.as_bytes()).unwrap();
        let started = Instant::now();
        let writer = thread::spawn(move || {
            while slow.write_all(b"P").is_ok() && started.elapsed() < Duration::from_secs(15) {
                thread::sleep(Duration::from_secs(1));
            }
        });
        thread::sleep(Duration::from_millis(200));
        assert_eq!(receiver.send(call("").as_bytes()), ACCEPTED);
        let waited = started.elapsed();
        assert!(waited > Duration::from_secs(1), "{waited:?}");
        assert!(waited < Duration::from_millis(limit), "{waited:?}");
        assert_eq!(receiver.calls(), counted + 1);
        writer.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}

#[test]
fn a_silent_connection_delays_the_next_call_by_about_two_seconds() {
    let receiver = Receiver::start();
    let silent = receiver.connect();
    let started = Instant::now();
    assert_eq!(receiver.send(call("").as_bytes()), ACCEPTED);
    let waited = started.elapsed();
    assert!(waited < Duration::from_millis(3_500), "{waited:?}");
    drop(silent);
}

#[test]
fn a_port_in_use_is_an_error() {
    let first = webhook::open(0).unwrap();
    assert!(webhook::open(first.local_addr().unwrap().port()).is_err());
}
