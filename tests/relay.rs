#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic
)]

#[path = "common/no_answer.rs"]
mod no_answer;

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use kino_donor::relay::{Limits, serve};
use no_answer::NoAnswer;
use socket2::SockRef;

const LIMITS: Limits = Limits {
    connections: 4,
    first_byte: Duration::from_secs(5),
    connect: Duration::from_secs(5),
    stuck: Duration::from_secs(20),
};

fn listener() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

fn relay_to(hub: u16, limits: Limits) -> u16 {
    let (listener, port) = listener();
    thread::spawn(move || serve(&listener, "127.0.0.1".to_owned(), hub, limits));
    port
}

fn connect(port: u16) -> TcpStream {
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    stream
}

fn pair(relay: u16, hub: &TcpListener) -> (TcpStream, TcpStream) {
    let mut client = connect(relay);
    client.write_all(b"?").unwrap();
    let (mut server, _) = hub.accept().unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut first = [0];
    server.read_exact(&mut first).unwrap();
    assert_eq!(&first, b"?");
    (client, server)
}

fn pattern(seed: usize) -> Vec<u8> {
    (0..5_000_003)
        .map(|index| ((index * 31 + index / 251 + seed) % 256) as u8)
        .collect()
}

fn ends(mut stream: TcpStream) -> bool {
    match stream.read(&mut [0; 16]) {
        Ok(count) => count == 0,
        Err(error) => !matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
    }
}

#[test]
fn bytes_pass_both_ways_at_the_same_time() {
    let (hub, port) = listener();
    let (client, server) = pair(relay_to(port, LIMITS), &hub);
    let sides = [(client, 1, 2), (server, 2, 1)].map(|(stream, own, other)| {
        thread::spawn(move || {
            let mut writer = stream.try_clone().unwrap();
            let sent = thread::spawn(move || {
                writer.write_all(&pattern(own)).unwrap();
                writer.shutdown(Shutdown::Write).unwrap();
            });
            let mut received = Vec::new();
            (&stream).read_to_end(&mut received).unwrap();
            sent.join().unwrap();
            assert!(received == pattern(other));
        })
    });
    for side in sides {
        side.join().unwrap();
    }
}

#[test]
fn each_side_can_finish_first_and_still_receive() {
    let (hub, port) = listener();
    let relay = relay_to(port, LIMITS);
    for client_first in [true, false] {
        let (client, server) = pair(relay, &hub);
        let (mut first, mut second) = if client_first {
            (client, server)
        } else {
            (server, client)
        };
        first.write_all(b"last words").unwrap();
        first.shutdown(Shutdown::Write).unwrap();
        let mut heard = Vec::new();
        second.read_to_end(&mut heard).unwrap();
        assert_eq!(heard, b"last words");
        let writer = thread::spawn(move || second.write_all(&pattern(3)).unwrap());
        let mut answer = Vec::new();
        first.read_to_end(&mut answer).unwrap();
        writer.join().unwrap();
        assert!(answer == pattern(3));
    }
}

#[test]
fn the_hub_is_called_only_after_the_first_byte() {
    let (hub, port) = listener();
    hub.set_nonblocking(true).unwrap();
    let relay = relay_to(
        port,
        Limits {
            first_byte: Duration::from_millis(300),
            ..LIMITS
        },
    );
    let probe = connect(relay);
    probe.shutdown(Shutdown::Write).unwrap();
    assert!(ends(probe));
    let started = Instant::now();
    assert!(ends(connect(relay)));
    assert!(started.elapsed() >= Duration::from_millis(250));
    assert_eq!(hub.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[test]
fn a_full_relay_refuses_and_takes_the_next_one_when_a_place_is_free() {
    let (hub, port) = listener();
    let relay = relay_to(
        port,
        Limits {
            connections: 2,
            first_byte: Duration::from_secs(60),
            ..LIMITS
        },
    );
    for _ in 0..20 {
        let held = [pair(relay, &hub), pair(relay, &hub)];
        assert!(ends(connect(relay)));
        for (client, server) in held {
            drop(client);
            assert!(ends(server));
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        for _ in 0..2 {
            loop {
                let probe = connect(relay);
                probe
                    .set_read_timeout(Some(Duration::from_millis(30)))
                    .unwrap();
                if !ends(probe) {
                    break;
                }
                assert!(Instant::now() < deadline, "the place stays taken");
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_relay_holds_little_when_one_side_does_not_read() {
    let (hub, port) = listener();
    SockRef::from(&hub).set_recv_buffer_size(32 * 1024).unwrap();
    let (mut client, server) = pair(relay_to(port, LIMITS), &hub);
    SockRef::from(&client)
        .set_send_buffer_size(32 * 1024)
        .unwrap();
    client
        .set_write_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let mut taken = 0;
    while let Ok(count) = client.write(&[7; 16 * 1024]) {
        taken += count;
    }
    assert!(taken < 1024 * 1024, "{taken}");
    drop(server);
}

#[test]
fn a_peer_that_takes_nothing_is_ended() {
    let (hub, port) = listener();
    let relay = relay_to(
        port,
        Limits {
            connections: 1,
            stuck: Duration::from_secs(3),
            ..LIMITS
        },
    );
    for client_is_stuck in [true, false] {
        let (client, server) = pair(relay, &hub);
        let (stuck, mut writer) = if client_is_stuck {
            (client, server)
        } else {
            (server, client)
        };
        writer
            .set_write_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let started = Instant::now();
        let error = loop {
            if let Err(error) = writer.write_all(&[7; 16 * 1024]) {
                break error;
            }
        };
        assert!(
            matches!(
                error.kind(),
                ErrorKind::ConnectionReset | ErrorKind::BrokenPipe
            ),
            "{error}"
        );
        let limit = Duration::from_millis(2900)..Duration::from_millis(5500);
        assert!(
            limit.contains(&started.elapsed()),
            "{:?}",
            started.elapsed()
        );
        drop(stuck);
        thread::sleep(Duration::from_millis(200));
    }
}

const SHORT: Limits = Limits {
    connections: 1,
    stuck: Duration::from_secs(2),
    ..LIMITS
};

#[test]
fn a_silent_side_is_ended_after_the_other_side_has_finished() {
    let (hub, port) = listener();
    let relay = relay_to(port, SHORT);
    for client_first in [true, false] {
        let (client, server) = pair(relay, &hub);
        let (first, mut silent) = if client_first {
            (client, server)
        } else {
            (server, client)
        };
        thread::sleep(SHORT.stuck * 2);
        first.shutdown(Shutdown::Write).unwrap();
        let finished = Instant::now();
        assert_eq!(silent.read(&mut [0]).unwrap(), 0);
        assert!(finished.elapsed() < Duration::from_secs(1));
        assert!(ends(first));
        let limit = SHORT.stuck.mul_f64(0.95)..SHORT.stuck * 2;
        assert!(
            limit.contains(&finished.elapsed()),
            "{:?}",
            finished.elapsed()
        );
        thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn a_slow_answer_goes_on_after_the_other_side_has_finished() {
    let (hub, port) = listener();
    let relay = relay_to(port, SHORT);
    for client_first in [true, false] {
        let (client, server) = pair(relay, &hub);
        let (mut first, mut slow) = if client_first {
            (client, server)
        } else {
            (server, client)
        };
        first.shutdown(Shutdown::Write).unwrap();
        for byte in 0..6 {
            thread::sleep(SHORT.stuck / 2);
            slow.write_all(&[byte]).unwrap();
        }
        drop(slow);
        let mut heard = Vec::new();
        first.read_to_end(&mut heard).unwrap();
        assert_eq!(heard, [0, 1, 2, 3, 4, 5]);
        thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn a_reader_may_pause_and_gets_every_byte() {
    let (hub, port) = listener();
    let (client, mut server) = pair(relay_to(port, LIMITS), &hub);
    let writer = thread::spawn(move || (&client).write_all(&pattern(4)).unwrap());
    thread::sleep(Duration::from_secs(4));
    assert!(!writer.is_finished());
    let mut received = Vec::new();
    server.read_to_end(&mut received).unwrap();
    writer.join().unwrap();
    assert!(received == pattern(4));
}

#[test]
fn a_reset_reaches_the_other_side() {
    let (hub, port) = listener();
    let relay = relay_to(port, LIMITS);
    for client_resets in [true, false] {
        let (client, server) = pair(relay, &hub);
        let (resets, other) = if client_resets {
            (client, server)
        } else {
            (server, client)
        };
        SockRef::from(&resets)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(resets);
        let started = Instant::now();
        assert!(ends(other));
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}

#[test]
fn the_relay_works_again_when_the_hub_comes_back() {
    let (hub, port) = listener();
    let relay = relay_to(port, LIMITS);
    drop(pair(relay, &hub));
    drop(hub);
    for _ in 0..10 {
        let mut client = connect(relay);
        client.write_all(b"?").unwrap();
        assert!(ends(client));
    }
    let hub = TcpListener::bind(("127.0.0.1", port)).unwrap();
    let (mut client, mut server) = pair(relay, &hub);
    server.write_all(b"back").unwrap();
    let mut heard = [0; 4];
    client.read_exact(&mut heard).unwrap();
    assert_eq!(&heard, b"back");
}

#[test]
fn the_relay_leaves_a_silent_client_and_a_hub_that_does_not_answer() {
    let hub = NoAnswer::start();
    let relay = relay_to(hub.port, Limits::DEFAULT);
    let waits = ["", "?"].map(|first| {
        thread::spawn(move || {
            let mut client = TcpStream::connect(("127.0.0.1", relay)).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(60)))
                .unwrap();
            let started = Instant::now();
            client.write_all(first.as_bytes()).unwrap();
            assert!(ends(client), "still open after {first:?}");
            started.elapsed()
        })
    });
    for wait in waits {
        let took = wait.join().unwrap();
        assert!(took >= Duration::from_secs(10), "{took:?}");
    }
}
