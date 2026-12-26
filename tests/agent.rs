#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

mod common;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use common::{TestCert, make_cert, server_config};

const TOKEN: &str = "agent-proof-token";
const FILE_SIZE: usize = 1_048_576 + 16;

struct AgentShared {
    stop: AtomicBool,
    next_id: AtomicU64,
    sockets: Mutex<HashMap<u64, Arc<TcpStream>>>,
    command_index: AtomicUsize,
    range_response: Mutex<Option<Vec<u8>>>,
    error_responses: Mutex<Vec<Vec<u8>>>,
    heartbeat_body: Mutex<Option<Vec<u8>>>,
    catalog_seen: AtomicBool,
}

struct AgentHub {
    port: u16,
    shared: Arc<AgentShared>,
    listener_thread: Option<JoinHandle<()>>,
}

impl AgentHub {
    fn start(cert: &TestCert) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0u16)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let shared = Arc::new(AgentShared {
            stop: AtomicBool::new(false),
            next_id: AtomicU64::new(0),
            sockets: Mutex::new(HashMap::new()),
            command_index: AtomicUsize::new(0),
            range_response: Mutex::new(None),
            error_responses: Mutex::new(Vec::new()),
            heartbeat_body: Mutex::new(None),
            catalog_seen: AtomicBool::new(false),
        });
        let config = server_config(cert);
        let listener_shared = Arc::clone(&shared);
        let listener_thread = thread::spawn(move || {
            while !listener_shared.stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let id = listener_shared.next_id.fetch_add(1, Ordering::AcqRel);
                        let connection_shared = Arc::clone(&listener_shared);
                        let connection_config = Arc::clone(&config);
                        thread::spawn(move || {
                            handle_connection(stream, id, connection_shared, connection_config);
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            shared,
            listener_thread: Some(listener_thread),
        }
    }

    fn catalog_seen(&self) -> bool {
        self.shared.catalog_seen.load(Ordering::Acquire)
    }

    fn range_response(&self) -> Option<Vec<u8>> {
        lock(&self.shared.range_response).clone()
    }

    fn error_responses(&self) -> Vec<Vec<u8>> {
        lock(&self.shared.error_responses).clone()
    }

    fn heartbeat_body(&self) -> Option<Vec<u8>> {
        lock(&self.shared.heartbeat_body).clone()
    }

    fn drop_all(&self) {
        let sockets = lock(&self.shared.sockets)
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for socket in sockets {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Drop for AgentHub {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.drop_all();
        if let Some(thread) = self.listener_thread.take() {
            let _ = thread.join();
        }
    }
}

fn handle_connection(
    stream: TcpStream,
    id: u64,
    shared: Arc<AgentShared>,
    config: Arc<rustls::ServerConfig>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));
    let raw = match stream.try_clone() {
        Ok(raw) => Arc::new(raw),
        Err(_) => return,
    };
    lock(&shared.sockets).insert(id, Arc::clone(&raw));
    let connection = match rustls::ServerConnection::new(config) {
        Ok(connection) => connection,
        Err(_) => {
            lock(&shared.sockets).remove(&id);
            return;
        }
    };
    let mut tls = rustls::StreamOwned::new(connection, stream);
    let head = read_head(&mut tls);
    if head.is_empty() {
        lock(&shared.sockets).remove(&id);
        return;
    }
    let request = String::from_utf8_lossy(&head);
    if request.starts_with("GET /bridge/health ") {
        write_response(&mut tls, b"{}");
        lock(&shared.sockets).remove(&id);
        return;
    }
    if request.starts_with("POST /bridge/api/heartbeat ") {
        let length = content_length(&head).unwrap_or(0).min(1024 * 1024);
        let mut body = vec![0u8; length];
        if tls.read_exact(&mut body).is_err() {
            lock(&shared.sockets).remove(&id);
            return;
        }
        if contains(&body, b"movie.mkv") && contains(&body, b"\"items\"") {
            shared.catalog_seen.store(true, Ordering::Release);
        }
        *lock(&shared.heartbeat_body) = Some(body);
        write_response(&mut tls, br#"{"paused":false}"#);
        lock(&shared.sockets).remove(&id);
        return;
    }
    if !request.starts_with("GET /bridge/tunnel ") {
        lock(&shared.sockets).remove(&id);
        return;
    }
    let _ = tls.write_all(
        b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: vas3k-donor\r\nConnection: Upgrade\r\n\r\n",
    );
    let _ = tls.flush();
    match shared.command_index.fetch_add(1, Ordering::AcqRel) {
        0 => {
            let _ = tls.write_all(
                b"{\"op\":\"range\",\"kind\":\"movies\",\"path\":\"movie.mkv\",\"start\":2,\"end\":5}\n",
            );
            let _ = tls.flush();
            let response = read_range_response(&mut tls);
            *lock(&shared.range_response) = Some(response);
        }
        1 => {
            let _ = tls.write_all(
                b"{\"op\":\"range\",\"kind\":\"movies\",\"path\":\"../\",\"start\":0,\"end\":1}\n",
            );
            let _ = tls.flush();
            let response = read_line(&mut tls);
            lock(&shared.error_responses).push(response);
        }
        2 => {
            let _ = tls.write_all(
                b"{\"op\":\"range\",\"kind\":\"movies\",\"path\":\"missing.mkv\",\"start\":0,\"end\":1}\n",
            );
            let _ = tls.flush();
            let response = read_line(&mut tls);
            lock(&shared.error_responses).push(response);
        }
        _ => drain(&mut tls),
    }
    lock(&shared.sockets).remove(&id);
}

fn write_response(stream: &mut impl Write, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn content_length(head: &[u8]) -> Option<usize> {
    let text = String::from_utf8_lossy(head);
    for line in text.split("\r\n") {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("content-length") {
            return value.trim().parse().ok();
        }
    }
    None
}

fn read_head(stream: &mut impl Read) -> Vec<u8> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(0) | Err(_) => break,
            Ok(_) => head.push(byte[0]),
        }
    }
    head
}

fn read_line(stream: &mut impl Read) -> Vec<u8> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                line.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
            }
        }
    }
    line
}

fn read_range_response(stream: &mut impl Read) -> Vec<u8> {
    let header = read_line(stream);
    let parsed: serde_json::Value = serde_json::from_slice(&header).unwrap();
    let length = parsed
        .get("length")
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(0);
    let mut payload = vec![0u8; length];
    stream.read_exact(&mut payload).unwrap();
    let mut response = header;
    response.extend_from_slice(&payload);
    response
}

fn drain(stream: &mut impl Read) {
    let mut buffer = [0u8; 1024];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|window| window == needle)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        match self.child.try_wait() {
            Ok(Some(_)) => {}
            _ => {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }
}

fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    predicate()
}

fn wait_for_child(child: &mut Child, timeout: Duration) -> ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("agent did not exit within {timeout:?}");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn real_agent_serves_catalog_ranges_and_stops_cleanly() {
    let cert = make_cert();
    let hub = AgentHub::start(&cert);
    let temp = tempfile::tempdir().unwrap();
    let movies = temp.path().join("movies");
    let tv = temp.path().join("tv");
    let state = temp.path().join("state");
    let scratch = temp.path().join("scratch");
    for directory in [&movies, &tv, &state, &scratch] {
        std::fs::create_dir_all(directory).unwrap();
    }
    let mut data = vec![b'x'; FILE_SIZE];
    data[..16].copy_from_slice(b"0123456789abcdef");
    std::fs::write(movies.join("movie.mkv"), &data).unwrap();

    let binary = env!("CARGO_BIN_EXE_kino-donor");
    let mut command = Command::new(binary);
    command
        .arg("run")
        .env_clear()
        .env("DONOR_TOKEN", TOKEN)
        .env("HUB_URL", format!("https://127.0.0.1:{}", hub.port))
        .env("HUB_CA_FILE", &cert.ca_file)
        .env("MOVIES_DIR", &movies)
        .env("TV_DIR", &tv)
        .env("STATE_DIR", &state)
        .env("TMPDIR", &scratch)
        .env("ALLOW_ROOT", "1")
        .env("LANDLOCK", "off")
        .env("POOL_SIZE", "1")
        .env("HEARTBEAT_INTERVAL_SEC", "10")
        .env("PROBE_TIMEOUT_SEC", "1")
        .env("FFMPEG_PATH", "/bin/false")
        .env("FFPROBE_PATH", "/bin/false")
        .env("SCAN_YIELD_TO_STREAMS", "0")
        .env("RATE_LIMIT_ENABLED", "0")
        .env("ACCESS_LOG", "0")
        .env("LOG_LEVEL", "off")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = ChildGuard::new(command.spawn().unwrap());

    assert!(
        wait_until(|| scratch.join("status.json").exists(), Duration::from_secs(10)),
        "health status was not written"
    );
    let health = Command::new(binary)
        .arg("healthcheck")
        .env_clear()
        .env("TMPDIR", &scratch)
        .output()
        .unwrap();
    assert!(
        health.status.success(),
        "healthcheck failed: {}",
        String::from_utf8_lossy(&health.stderr)
    );
    assert!(!String::from_utf8_lossy(&health.stdout).contains(TOKEN));
    assert!(!String::from_utf8_lossy(&health.stderr).contains(TOKEN));

    assert!(
        wait_until(|| hub.catalog_seen(), Duration::from_secs(25)),
        "catalog was not sent to the hub"
    );
    let heartbeat = hub.heartbeat_body().unwrap();
    assert!(contains(&heartbeat, b"movie.mkv"));
    assert!(contains(&heartbeat, b"\"items\""));

    assert!(
        wait_until(
            || hub.range_response().is_some() && hub.error_responses().len() >= 2,
            Duration::from_secs(20)
        ),
        "range responses did not arrive"
    );
    let response = hub.range_response().unwrap();
    let newline = response.iter().position(|byte| *byte == b'\n').unwrap();
    let header: serde_json::Value = serde_json::from_slice(&response[..newline]).unwrap();
    assert_eq!(header.get("ok").and_then(serde_json::Value::as_bool), Some(true));
    assert_eq!(header.get("length").and_then(serde_json::Value::as_u64), Some(4));
    assert_eq!(
        header.get("total").and_then(serde_json::Value::as_u64),
        Some(FILE_SIZE as u64)
    );
    assert_eq!(&response[newline + 1..], b"2345");
    let errors = hub.error_responses();
    assert_eq!(errors.len(), 2);
    for error in errors {
        assert!(String::from_utf8_lossy(&error).contains("\"error\": \"not_allowed\""));
    }

    let pid = rustix::process::Pid::from_raw(i32::try_from(child.child.id()).unwrap()).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    let status = wait_for_child(&mut child.child, Duration::from_secs(10));
    assert!(status.success(), "agent exit status was {status}");
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    child
        .child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut stdout)
        .unwrap();
    child
        .child
        .stderr
        .take()
        .unwrap()
        .read_to_end(&mut stderr)
        .unwrap();
    assert!(!String::from_utf8_lossy(&stdout).contains(TOKEN));
    assert!(!String::from_utf8_lossy(&stderr).contains(TOKEN));
}
