#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use kino_donor::serve::command::{Command, WireError, parse};
use kino_donor::serve::permits::Permits;
use kino_donor::serve::range::{RangeCtx, RangeOutcome, serve_file};
use kino_donor::serve::ratelimit::{RateLimiter, Throughput};
use kino_donor::shutdown::Stop;
use kino_donor::types::Kind;
use proptest::prelude::*;
use serde_json::Value;

static RATE_TEST_LOCK: Mutex<()> = Mutex::new(());

fn serve_bytes(data: &[u8], range: (u64, u64)) -> (Vec<u8>, RangeOutcome) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("movie.mkv");
    std::fs::write(&path, data).unwrap();
    let file = std::fs::File::open(path).unwrap();
    let limiter = RateLimiter::new(0.0, false);
    let throughput = Throughput::new();
    let stop = Stop::new();
    let is_blocked = || false;
    let on_bytes = |_| {};
    let ctx = RangeCtx {
        limiter: &limiter,
        throughput: &throughput,
        stop: &stop,
        is_blocked: &is_blocked,
        on_bytes: &on_bytes,
    };
    let mut output = Vec::new();
    let outcome = serve_file(&file, data.len() as u64, range, &mut output, &ctx).unwrap();
    (output, outcome)
}

fn split_header(output: &[u8]) -> (Value, &[u8]) {
    let newline = output.iter().position(|byte| *byte == b'\n').unwrap();
    let header = serde_json::from_slice(&output[..newline]).unwrap();
    (header, &output[newline + 1..])
}

fn range_error(line: &[u8]) -> WireError {
    match parse(line).unwrap() {
        Command::Range { range, .. } => range.unwrap_err(),
        other => panic!("unexpected command: {other:?}"),
    }
}

fn max_bytes_error(line: &[u8]) -> WireError {
    match parse(line).unwrap() {
        Command::ExtractSubs { max_bytes, .. } => max_bytes.unwrap_err(),
        other => panic!("unexpected command: {other:?}"),
    }
}

struct FailSecondChunkWriter {
    writes: usize,
}

impl Write for FailSecondChunkWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writes += 1;
        match self.writes {
            3 => Ok(buf.len() / 2),
            4 => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "injected write failure",
            )),
            _ => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct SlowWriter(Vec<u8>);

impl Write for SlowWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        thread::sleep(Duration::from_millis(60));
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn error_reply(error: WireError) -> String {
    format!("{{\"ok\": false, \"error\": \"{}\"}}", error.as_str())
}

fn parse_only_reply(line: &[u8]) -> Option<String> {
    match parse(line) {
        Err(error) => Some(error_reply(error)),
        Ok(Command::Ping) => Some("{\"ok\": true, \"pong\": true}".to_owned()),
        Ok(Command::Range {
            range: Err(error), ..
        }) => Some(error_reply(error)),
        Ok(Command::ExtractSubs {
            max_bytes: Err(error),
            ..
        }) => Some(error_reply(error)),
        Ok(Command::Range { .. }) | Ok(Command::ExtractSubs { .. }) => None,
    }
}

fn externally_decided(line: &str) -> bool {
    matches!(
        line,
        "{\"ok\": false, \"error\": \"not_allowed\"}"
            | "{\"ok\": false, \"error\": \"not_found\"}"
            | "{\"ok\": false, \"error\": \"empty_file\"}"
            | "{\"ok\": false, \"error\": \"range_out_of_bounds\"}"
            | "{\"ok\": false, \"error\": \"busy\"}"
    )
}

fn vector_command(input: &Value) -> Option<Vec<u8>> {
    if let Some(command) = input.get("command") {
        return Some(match command {
            Value::String(command) => command.as_bytes().to_vec(),
            _ => serde_json::to_vec(command).unwrap(),
        });
    }
    if let Some(command) = input.get("command_b64").and_then(Value::as_str) {
        return Some(STANDARD.decode(command).unwrap());
    }
    if let Some(command) = input.get("command_json") {
        return Some(serde_json::to_vec(command).unwrap());
    }
    None
}

#[test]
fn serve_parser_early_errors() {
    let cases: &[(&[u8], WireError)] = &[
        (b"", WireError::InvalidCommand),
        (b"not json", WireError::InvalidCommand),
        (b"\xff", WireError::InvalidCommand),
        (b"[]", WireError::InvalidCommand),
        (b"null", WireError::InvalidCommand),
        (b"\"ping\"", WireError::InvalidCommand),
        (b"{}", WireError::UnknownOp),
        (br#"{"op":"unknown"}"#, WireError::UnknownOp),
        (br#"{"op":"range"}"#, WireError::InvalidPath),
        (
            br#"{"op":"range","kind":" Movies","path":"movie.mkv"}"#,
            WireError::InvalidKind,
        ),
        (
            br#"{"op":"range","kind":null,"path":"movie.mkv"}"#,
            WireError::InvalidKind,
        ),
        (br#"{"op":"range","kind":"movies"}"#, WireError::InvalidPath),
        (
            br#"{"op":"range","kind":"movies","path":" "}"#,
            WireError::InvalidPath,
        ),
        (
            br#"{"op":"range","kind":"movies","path":"bad\u0000.mkv"}"#,
            WireError::InvalidPath,
        ),
        (
            br#"{"op":"range","kind":"movies","path":"../outside.mkv"}"#,
            WireError::NotAllowed,
        ),
        (
            br#"{"op":"range","kind":"movies","path":"movie.txt"}"#,
            WireError::NotAllowed,
        ),
    ];
    for (line, expected) in cases {
        assert_eq!(parse(line), Err(*expected), "line: {line:?}");
    }
    assert_eq!(
        parse(br#"{"op":"ping","kind":false,"path":null}"#).unwrap(),
        Command::Ping
    );
}

#[test]
fn serve_reply_vectors_match_parse_decisions() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/reply.json");
    let bytes = std::fs::read(path).unwrap();
    let cases: Vec<Value> = serde_json::from_slice(&bytes).unwrap();
    let mut checked = 0;
    for case in cases {
        let input = case.get("in").unwrap();
        let Some(command) = vector_command(input) else {
            continue;
        };
        let Some(expected) = case
            .get("out")
            .and_then(Value::as_array)
            .and_then(|lines| lines.first())
            .and_then(Value::as_str)
        else {
            continue;
        };
        let Some(actual) = parse_only_reply(&command) else {
            continue;
        };
        if actual.as_str() != expected && externally_decided(expected) {
            continue;
        }
        assert_eq!(
            actual.as_bytes(),
            expected.as_bytes(),
            "command: {command:?}"
        );
        checked += 1;
    }
    assert!(checked > 0);
}

#[test]
fn serve_parser_strict_integers_and_defaults() {
    let invalid_ranges: &[&[u8]] = &[
        br#"{"op":"range","path":"movie.mkv","start":true,"end":2}"#,
        br#"{"op":"range","path":"movie.mkv","start":1.0,"end":2}"#,
        br#"{"op":"range","path":"movie.mkv","start":"1","end":2}"#,
        br#"{"op":"range","path":"movie.mkv","start":-1,"end":2}"#,
        br#"{"op":"range","path":"movie.mkv","start":2,"end":1}"#,
        br#"{"op":"range","path":"movie.mkv","start":9223372036854775808,"end":9223372036854775808}"#,
        br#"{"op":"range","path":"movie.mkv","start":0}"#,
    ];
    for line in invalid_ranges {
        assert_eq!(range_error(line), WireError::InvalidRange, "line: {line:?}");
    }
    let invalid_max: &[&[u8]] = &[
        br#"{"op":"extract_subs","path":"movie.mkv","max_bytes":0}"#,
        br#"{"op":"extract_subs","path":"movie.mkv","max_bytes":-1}"#,
        br#"{"op":"extract_subs","path":"movie.mkv","max_bytes":true}"#,
        br#"{"op":"extract_subs","path":"movie.mkv","max_bytes":1.5}"#,
        br#"{"op":"extract_subs","path":"movie.mkv","max_bytes":"10"}"#,
    ];
    for line in invalid_max {
        assert_eq!(
            max_bytes_error(line),
            WireError::InvalidMaxBytes,
            "line: {line:?}"
        );
    }
    for line in [
        &br#"{"op":"extract_subs","path":"movie.mkv"}"#[..],
        &br#"{"op":"extract_subs","path":"movie.mkv","max_bytes":null}"#[..],
    ] {
        match parse(line).unwrap() {
            Command::ExtractSubs { max_bytes, .. } => {
                assert_eq!(max_bytes, Ok(5 * 1024 * 1024));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
    match parse(br#"{"op":"range","path":"nested\\allowed.mkv","start":2,"end":4}"#).unwrap() {
        Command::Range { kind, path, range } => {
            assert_eq!(kind, Kind::Movies);
            assert_eq!(path, "nested/allowed.mkv");
            assert_eq!(range, Ok((2, 4)));
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn serve_parser_enforces_line_limit() {
    let mut line = br#"{"op":"ping"}"#.to_vec();
    line.resize(8 * 1024, b' ');
    assert_eq!(parse(&line).unwrap(), Command::Ping);
    line.push(b' ');
    assert_eq!(parse(&line), Err(WireError::InvalidCommand));
}

#[test]
fn serve_range_boundaries_and_clamping() {
    let data = b"abcdef";
    for (range, expected) in [
        ((0, 0), &b"a"[..]),
        ((5, 5), &b"f"[..]),
        ((4, 100), &b"ef"[..]),
    ] {
        let (output, outcome) = serve_bytes(data, range);
        let (header, payload) = split_header(&output);
        assert_eq!(
            header.get("length").and_then(Value::as_u64),
            Some(expected.len() as u64)
        );
        assert_eq!(header.get("total").and_then(Value::as_u64), Some(6));
        assert_eq!(payload, expected);
        assert_eq!(outcome.sent, expected.len() as u64);
        assert!(outcome.complete);
    }
}

#[test]
fn serve_range_error_replies() {
    let (output, outcome) = serve_bytes(b"", (0, 0));
    assert_eq!(output, b"{\"ok\": false, \"error\": \"empty_file\"}\n");
    assert!(!outcome.complete);
    let (output, outcome) = serve_bytes(b"abc", (3, 3));
    assert_eq!(
        output,
        b"{\"ok\": false, \"error\": \"range_out_of_bounds\"}\n"
    );
    assert!(!outcome.complete);
    let (output, outcome) = serve_bytes(b"abc", (2, 1));
    assert_eq!(output, b"{\"ok\": false, \"error\": \"invalid_range\"}\n");
    assert!(!outcome.complete);
}

#[test]
fn serve_range_shrinking_file_has_no_padding() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("movie.mkv");
    let original = vec![0x5a; 1024 * 1024];
    std::fs::write(&path, &original).unwrap();
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    file.set_len(10).unwrap();
    let limiter = RateLimiter::new(0.0, false);
    let throughput = Throughput::new();
    let stop = Stop::new();
    let is_blocked = || false;
    let on_bytes = |_| {};
    let ctx = RangeCtx {
        limiter: &limiter,
        throughput: &throughput,
        stop: &stop,
        is_blocked: &is_blocked,
        on_bytes: &on_bytes,
    };
    let mut output = Vec::new();
    let outcome = serve_file(
        &file,
        original.len() as u64,
        (0, original.len() as u64 - 1),
        &mut output,
        &ctx,
    )
    .unwrap();
    let (header, payload) = split_header(&output);
    assert_eq!(
        header.get("length").and_then(Value::as_u64),
        Some(original.len() as u64)
    );
    assert_eq!(payload, &original[..10]);
    assert_eq!(outcome.sent, 10);
    assert!(!outcome.complete);
}

#[test]
fn serve_range_checks_blocked_before_first_chunk() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("movie.mkv");
    std::fs::write(&path, b"abc").unwrap();
    let file = std::fs::File::open(path).unwrap();
    let limiter = RateLimiter::new(0.0, false);
    let throughput = Throughput::new();
    let stop = Stop::new();
    let blocked = AtomicBool::new(true);
    let is_blocked = || blocked.load(Ordering::SeqCst);
    let on_bytes = |_| {};
    let ctx = RangeCtx {
        limiter: &limiter,
        throughput: &throughput,
        stop: &stop,
        is_blocked: &is_blocked,
        on_bytes: &on_bytes,
    };
    let mut output = Vec::new();
    let outcome = serve_file(&file, 3, (0, 2), &mut output, &ctx).unwrap();
    let (_, payload) = split_header(&output);
    assert!(payload.is_empty());
    assert_eq!(outcome.sent, 0);
    assert!(!outcome.complete);
}

#[test]
fn serve_range_blocked_from_on_bytes_sends_one_chunk() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("movie.mkv");
    let data = vec![0x5a; 3 * 256 * 1024];
    std::fs::write(&path, &data).unwrap();
    let file = std::fs::File::open(path).unwrap();
    let limiter = RateLimiter::new(0.0, false);
    let throughput = Throughput::new();
    let stop = Stop::new();
    let blocked = AtomicBool::new(false);
    let is_blocked = || blocked.load(Ordering::SeqCst);
    let counted = AtomicU64::new(0);
    let on_bytes = |bytes| {
        counted.fetch_add(bytes, Ordering::SeqCst);
        blocked.store(true, Ordering::SeqCst);
    };
    let ctx = RangeCtx {
        limiter: &limiter,
        throughput: &throughput,
        stop: &stop,
        is_blocked: &is_blocked,
        on_bytes: &on_bytes,
    };
    let mut output = Vec::new();
    let outcome = serve_file(
        &file,
        data.len() as u64,
        (0, data.len() as u64 - 1),
        &mut output,
        &ctx,
    )
    .unwrap();
    let (_, payload) = split_header(&output);
    assert_eq!(payload.len(), 256 * 1024);
    assert_eq!(outcome.sent, 256 * 1024);
    assert_eq!(counted.load(Ordering::SeqCst), 256 * 1024);
    assert!(!outcome.complete);
}

#[test]
fn serve_range_stop_from_on_bytes_sends_one_chunk() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("movie.mkv");
    let data = vec![0x5a; 3 * 256 * 1024];
    std::fs::write(&path, &data).unwrap();
    let file = std::fs::File::open(path).unwrap();
    let limiter = RateLimiter::new(0.0, false);
    let throughput = Throughput::new();
    let stop = Stop::new();
    let is_blocked = || false;
    let counted = AtomicU64::new(0);
    let on_bytes = |bytes| {
        counted.fetch_add(bytes, Ordering::SeqCst);
        stop.request();
    };
    let ctx = RangeCtx {
        limiter: &limiter,
        throughput: &throughput,
        stop: &stop,
        is_blocked: &is_blocked,
        on_bytes: &on_bytes,
    };
    let mut output = Vec::new();
    let outcome = serve_file(
        &file,
        data.len() as u64,
        (0, data.len() as u64 - 1),
        &mut output,
        &ctx,
    )
    .unwrap();
    let (_, payload) = split_header(&output);
    assert_eq!(payload.len(), 256 * 1024);
    assert_eq!(outcome.sent, 256 * 1024);
    assert_eq!(counted.load(Ordering::SeqCst), 256 * 1024);
    assert!(stop.is_set());
    assert!(!outcome.complete);
}

#[test]
fn serve_range_write_failure_counts_two_chunks() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("movie.mkv");
    let data = vec![0x5a; 3 * 256 * 1024];
    std::fs::write(&path, &data).unwrap();
    let file = std::fs::File::open(path).unwrap();
    let limiter = RateLimiter::new(0.0, false);
    let throughput = Throughput::new();
    let stop = Stop::new();
    let is_blocked = || false;
    let counted = AtomicU64::new(0);
    let on_bytes = |bytes| {
        counted.fetch_add(bytes, Ordering::SeqCst);
    };
    let ctx = RangeCtx {
        limiter: &limiter,
        throughput: &throughput,
        stop: &stop,
        is_blocked: &is_blocked,
        on_bytes: &on_bytes,
    };
    let mut output = FailSecondChunkWriter { writes: 0 };
    let result = serve_file(
        &file,
        data.len() as u64,
        (0, data.len() as u64 - 1),
        &mut output,
        &ctx,
    );
    let error = result.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(counted.load(Ordering::SeqCst), 2 * 256 * 1024);
    assert_eq!(output.writes, 4);
}

#[test]
fn serve_range_records_observed_throughput() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("movie.mkv");
    let data = vec![0x5a; 5 * 256 * 1024];
    std::fs::write(&path, &data).unwrap();
    let file = std::fs::File::open(path).unwrap();
    let limiter = RateLimiter::new(0.0, false);
    let throughput = Throughput::new();
    let stop = Stop::new();
    let is_blocked = || false;
    let on_bytes = |_| {};
    let ctx = RangeCtx {
        limiter: &limiter,
        throughput: &throughput,
        stop: &stop,
        is_blocked: &is_blocked,
        on_bytes: &on_bytes,
    };
    let mut output = SlowWriter(Vec::new());
    let outcome = serve_file(
        &file,
        data.len() as u64,
        (0, data.len() as u64 - 1),
        &mut output,
        &ctx,
    )
    .unwrap();
    assert!(outcome.complete);
    assert_eq!(outcome.sent, data.len() as u64);
    assert!(throughput.observed_mbps().is_some());
    assert!(output.0.len() > data.len());
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]

    #[test]
    fn serve_range_header_length_matches_payload(
        size in 1_u64..=600_000,
        start in 0_u64..=600_000,
        end in 0_u64..=700_000,
    ) {
        let start = start.min(size - 1);
        let end = end.max(start);
        let data = vec![0x5a; size as usize];
        let (output, outcome) = serve_bytes(&data, (start, end));
        let (header, payload) = split_header(&output);
        let length = header.get("length").and_then(Value::as_u64).unwrap();
        prop_assert_eq!(length, payload.len() as u64);
        prop_assert_eq!(outcome.sent, length);
        prop_assert!(outcome.complete);
    }
}

#[test]
fn serve_permits_timeout_and_raii_release() {
    let permits = Permits::new(1);
    let permit = permits.acquire(Duration::from_millis(10)).unwrap();
    assert_eq!(permits.in_use(), 1);
    assert!(permits.acquire(Duration::from_millis(5)).is_none());
    drop(permit);
    assert_eq!(permits.in_use(), 0);
    let permit = permits.acquire(Duration::ZERO).unwrap();
    drop(permit);
    assert_eq!(permits.in_use(), 0);
}

#[test]
fn serve_rate_stop_interrupts_wait() {
    let _guard = RATE_TEST_LOCK.lock().unwrap();
    let limiter = RateLimiter::new(1.0, true);
    let stop = Stop::new();
    limiter.consume(256 * 1024, &stop);
    let worker_limiter = limiter.clone();
    let worker_stop = stop.clone();
    let worker = thread::spawn(move || {
        worker_limiter.consume(256 * 1024, &worker_stop);
    });
    thread::sleep(Duration::from_millis(20));
    let started = Instant::now();
    stop.request();
    worker.join().unwrap();
    assert!(started.elapsed() < Duration::from_millis(50));
}

#[test]
fn serve_rate_high_rate_consume() {
    let _guard = RATE_TEST_LOCK.lock().unwrap();
    let limiter = RateLimiter::new(3000.0, true);
    let stop = Stop::new();
    let started = Instant::now();
    let mut sent = 0_u64;
    while started.elapsed() < Duration::from_secs(1) {
        limiter.consume(256 * 1024, &stop);
        sent += 256 * 1024;
    }
    let elapsed = started.elapsed().as_secs_f64();
    let mbps = sent as f64 * 8.0 / (elapsed * 1_000_000.0);
    assert!(mbps >= 2700.0, "observed {mbps} Mbps");
}

#[test]
fn serve_rate_eight_threads_share_80_mbps() {
    let _guard = RATE_TEST_LOCK.lock().unwrap();
    let limiter = RateLimiter::new(80.0, true);
    let stop = Stop::new();
    let started = Instant::now();
    let total = Arc::new(AtomicU64::new(0));
    let mut workers = Vec::new();
    for _ in 0..8 {
        let limiter = limiter.clone();
        let stop = stop.clone();
        let total = Arc::clone(&total);
        workers.push(thread::spawn(move || {
            while started.elapsed() < Duration::from_secs(2) {
                limiter.consume(32 * 1024, &stop);
                if !stop.is_set() {
                    total.fetch_add(32 * 1024, Ordering::SeqCst);
                }
            }
        }));
    }
    thread::sleep(Duration::from_secs(2));
    stop.request();
    for worker in workers {
        worker.join().unwrap();
    }
    let elapsed = started.elapsed().as_secs_f64();
    let sent = total.load(Ordering::SeqCst);
    let mbps = sent as f64 * 8.0 / (elapsed * 1_000_000.0);
    assert!((mbps - 80.0).abs() <= 4.0, "observed {mbps} Mbps");
}
