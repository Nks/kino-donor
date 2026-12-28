#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

mod common;

use std::cell::OnceCell;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use common::{TestCert, landlock, make_cert, server_config};

const TOKEN: &str = "agent-proof-token";
const FILE_SIZE: usize = 1_048_576 + 16;
const STALLED_FILE_SIZE: u64 = 64 * 1024 * 1024;

struct AgentShared {
    stop: AtomicBool,
    next_id: AtomicU64,
    sockets: Mutex<HashMap<u64, Arc<TcpStream>>>,
    command_index: AtomicUsize,
    range_response: Mutex<Option<Vec<u8>>>,
    error_responses: Mutex<Vec<Vec<u8>>>,
    heartbeat_bodies: Mutex<Vec<(Instant, Vec<u8>)>>,
    reject_heartbeats: AtomicBool,
    catalog_seen: AtomicBool,
    hold: AtomicBool,
    stall: AtomicBool,
    heartbeats: AtomicUsize,
    tunnels: AtomicUsize,
    transfer_bytes: AtomicU64,
}

struct AgentHub {
    port: u16,
    shared: Arc<AgentShared>,
    listener_thread: Option<JoinHandle<()>>,
}

impl AgentHub {
    fn start(cert: &TestCert) -> Self {
        Self::start_with_hold(cert, false)
    }

    fn start_hold(cert: &TestCert) -> Self {
        Self::start_with_hold(cert, true)
    }

    fn start_with_hold(cert: &TestCert, hold: bool) -> Self {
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
            heartbeat_bodies: Mutex::new(Vec::new()),
            reject_heartbeats: AtomicBool::new(false),
            catalog_seen: AtomicBool::new(false),
            hold: AtomicBool::new(hold),
            stall: AtomicBool::new(false),
            heartbeats: AtomicUsize::new(0),
            tunnels: AtomicUsize::new(0),
            transfer_bytes: AtomicU64::new(0),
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
        lock(&self.shared.heartbeat_bodies)
            .last()
            .map(|(_, body)| body.clone())
    }

    fn heartbeats(&self) -> Vec<(Instant, serde_json::Value)> {
        lock(&self.shared.heartbeat_bodies)
            .iter()
            .map(|(at, body)| (*at, serde_json::from_slice(body).unwrap()))
            .collect()
    }

    fn reject_heartbeats(&self) {
        self.shared.reject_heartbeats.store(true, Ordering::Release);
    }

    fn heartbeat_count(&self) -> usize {
        self.shared.heartbeats.load(Ordering::Acquire)
    }

    fn tunnel_count(&self) -> usize {
        self.shared.tunnels.load(Ordering::Acquire)
    }

    fn transfer_bytes(&self) -> u64 {
        self.shared.transfer_bytes.load(Ordering::Acquire)
    }

    fn active_sockets(&self) -> usize {
        lock(&self.shared.sockets).len()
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
        shared.heartbeats.fetch_add(1, Ordering::AcqRel);
        let length = content_length(&head).unwrap_or(0).min(1024 * 1024);
        let mut body = vec![0u8; length];
        if tls.read_exact(&mut body).is_err() {
            lock(&shared.sockets).remove(&id);
            return;
        }
        if contains(&body, b"movie.mkv") && contains(&body, b"\"items\"") {
            shared.catalog_seen.store(true, Ordering::Release);
        }
        lock(&shared.heartbeat_bodies).push((Instant::now(), body));
        if shared.reject_heartbeats.load(Ordering::Acquire) {
            let _ = tls.write_all(
                b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            let _ = tls.flush();
        } else {
            write_response(&mut tls, br#"{"paused":false}"#);
        }
        lock(&shared.sockets).remove(&id);
        return;
    }
    if !request.starts_with("GET /bridge/tunnel ") {
        lock(&shared.sockets).remove(&id);
        return;
    }
    shared.tunnels.fetch_add(1, Ordering::AcqRel);
    let _ = tls.write_all(
        b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: vas3k-donor\r\nConnection: Upgrade\r\n\r\n",
    );
    let _ = tls.flush();
    if shared.hold.load(Ordering::Acquire) {
        let command = format!(
            "{{\"op\":\"range\",\"kind\":\"movies\",\"path\":\"movie.mkv\",\"start\":0,\"end\":{}}}\n",
            if shared.stall.load(Ordering::Acquire) {
                STALLED_FILE_SIZE - 1
            } else {
                FILE_SIZE as u64 - 1
            }
        );
        let _ = tls.write_all(command.as_bytes());
        let _ = tls.flush();
        let header = read_line(&mut tls);
        *lock(&shared.range_response) = Some(header);
        while shared.stall.load(Ordering::Acquire) && !shared.stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(20));
        }
        drain_counted(&mut tls, &shared);
        lock(&shared.sockets).remove(&id);
        return;
    }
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

fn drain_counted(stream: &mut impl Read, shared: &AgentShared) {
    let mut buffer = [0u8; 4096];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                shared
                    .transfer_bytes
                    .fetch_add(count as u64, Ordering::AcqRel);
            }
        }
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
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

struct AgentDirs {
    _temp: tempfile::TempDir,
    movies: PathBuf,
    tv: PathBuf,
    state: PathBuf,
    scratch: PathBuf,
}

impl AgentDirs {
    fn new() -> Self {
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
        Self {
            _temp: temp,
            movies,
            tv,
            state,
            scratch,
        }
    }
}

fn spawn_agent(
    dirs: &AgentDirs,
    hub: &AgentHub,
    cert: &TestCert,
    extra: &[(&str, &str)],
) -> ChildGuard {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kino-donor"));
    command
        .arg("run")
        .env_clear()
        .env("DONOR_TOKEN", TOKEN)
        .env("HUB_URL", format!("https://127.0.0.1:{}", hub.port))
        .env("HUB_CA_FILE", &cert.ca_file)
        .env("MOVIES_DIR", &dirs.movies)
        .env("TV_DIR", &dirs.tv)
        .env("STATE_DIR", &dirs.state)
        .env("TMPDIR", &dirs.scratch)
        .env("ALLOW_ROOT", "1")
        .env("POOL_SIZE", "1")
        .env("HEARTBEAT_INTERVAL_SEC", "10")
        .env("PROBE_TIMEOUT_SEC", "1")
        .env("FFMPEG_PATH", "/bin/false")
        .env("FFPROBE_PATH", "/bin/false")
        .env("SCAN_YIELD_TO_STREAMS", "0")
        .env("RATE_LIMIT_ENABLED", "0")
        .env("ACCESS_LOG", "0")
        .env("LOG_LEVEL", "off");
    if !extra.iter().any(|(name, _)| *name == "LANDLOCK") {
        command.env("LANDLOCK", landlock::mode());
    }
    for &(name, value) in extra {
        command.env(name, value);
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    ChildGuard::new(command.spawn().unwrap())
}

fn child_output(child: &mut ChildGuard) -> (String, String) {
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
    (
        String::from_utf8_lossy(&stdout).into_owned(),
        String::from_utf8_lossy(&stderr).into_owned(),
    )
}

fn stop_agent(child: &mut ChildGuard) -> (ExitStatus, String, String) {
    let pid = rustix::process::Pid::from_raw(i32::try_from(child.child.id()).unwrap()).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    let status = wait_for_child(&mut child.child, Duration::from_secs(10));
    let (stdout, stderr) = child_output(child);
    (status, stdout, stderr)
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
        .env("LANDLOCK", landlock::mode())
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
        wait_until(
            || scratch.join("status.json").exists(),
            Duration::from_secs(10)
        ),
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
    assert_eq!(
        header.get("ok").and_then(serde_json::Value::as_bool),
        Some(true)
    );
    assert_eq!(
        header.get("length").and_then(serde_json::Value::as_u64),
        Some(4)
    );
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

#[test]
fn active_hours_block_tunnels_and_heartbeats_but_healthcheck_stays_zero() {
    let cert = make_cert();
    let hub = AgentHub::start(&cert);
    let dirs = AgentDirs::new();
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let hour = seconds / 3_600 % 24;
    let closed = format!("{:02}:00-{:02}:00", (hour + 11) % 24, (hour + 12) % 24);
    let mut child = spawn_agent(
        &dirs,
        &hub,
        &cert,
        &[("ACTIVE_HOURS", closed.as_str()), ("TZ", "UTC")],
    );
    assert!(
        wait_until(
            || std::fs::read_to_string(dirs.scratch.join("status.json"))
                .is_ok_and(|status| status.contains("\"outside_hours\"")),
            Duration::from_secs(10)
        ),
        "outside-hours status was not written"
    );
    let health = Command::new(env!("CARGO_BIN_EXE_kino-donor"))
        .arg("healthcheck")
        .env_clear()
        .env("TMPDIR", &dirs.scratch)
        .output()
        .unwrap();
    assert!(health.status.success(), "healthcheck failed");
    assert!(
        !wait_until(
            || hub.tunnel_count() > 0 || hub.heartbeat_count() > 0,
            Duration::from_millis(750)
        ),
        "outside-hours agent contacted the hub"
    );
    let (status, _, _) = stop_agent(&mut child);
    assert!(status.success(), "agent exit status was {status}");
}

#[test]
fn scan_command_lists_exactly_what_the_hub_receives() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let cert = make_cert();
    let hub = AgentHub::start(&cert);
    let dirs = AgentDirs::new();
    let video = |path: &str, size: usize| {
        let path = dirs.movies.parent().unwrap().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::File::create(path)
            .unwrap()
            .set_len(size as u64)
            .unwrap();
    };
    for path in [
        "tv/Show/S01E01.mkv",
        "tv/Show/Extras/cut.mkv",
        "movies/new\nline.mkv",
        "movies/back\\slash.mkv",
        "movies/locked.mkv",
        "movies/.hidden.mkv",
        "movies/.private/film.mkv",
        "movies/Film/film-sample.mkv",
        "movies/Private/film.mkv",
        "movies/Kids/open.mkv",
        "movies/Kids/secret.mkv",
        "movies/Whole/film.mkv",
        "movies/Film/poster.jpg",
        "outside.mkv",
    ] {
        video(path, FILE_SIZE);
    }
    video("movies/small.mkv", 1_048_575);
    std::fs::write(dirs.movies.join("Kids/.kinoignore"), "secret*\n").unwrap();
    std::fs::write(dirs.movies.join("Whole/.kinoignore"), "").unwrap();
    std::fs::set_permissions(
        dirs.movies.join("locked.mkv"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    for (target, link) in [
        ("movie.mkv", "link.mkv"),
        ("Private/film.mkv", "link-private.mkv"),
        ("Kids/secret.mkv", "link-secret.mkv"),
        ("../outside.mkv", "link-outside.mkv"),
        ("missing.mkv", "link-broken.mkv"),
        ("Kids", "link-folder"),
    ] {
        symlink(target, dirs.movies.join(link)).unwrap();
    }
    symlink(
        dirs.movies.join("movie.mkv"),
        dirs.movies.join("link-absolute.mkv"),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_kino-donor"))
        .arg("scan")
        .env_clear()
        .env("MOVIES_DIR", &dirs.movies)
        .env("TV_DIR", &dirs.tv)
        .env("STATE_DIR", &dirs.state)
        .env("EXCLUDE_DIRS", "Private")
        .output()
        .unwrap();
    assert_eq!(std::fs::read_dir(&dirs.state).unwrap().count(), 0);
    let mut child = spawn_agent(&dirs, &hub, &cert, &[("EXCLUDE_DIRS", "Private")]);
    assert!(
        wait_until(|| hub.catalog_seen(), Duration::from_secs(25)),
        "catalog was not sent to the hub"
    );
    let body: serde_json::Value = serde_json::from_slice(&hub.heartbeat_body().unwrap()).unwrap();
    let (status, _, _) = stop_agent(&mut child);
    assert!(status.success(), "agent exit status was {status}");

    let mut received = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            format!(
                "publish\t{}\t{}\t{}",
                item["kind"].as_str().unwrap(),
                item["size"],
                item["rel_path"].as_str().unwrap().replace('\n', "\\n")
            )
        })
        .collect::<Vec<_>>();
    received.sort();
    let printed = String::from_utf8(output.stdout).unwrap();
    let mut listed = printed
        .lines()
        .filter(|line| line.starts_with("publish\t"))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    listed.sort();
    assert_eq!(listed, received);
    assert_eq!(
        listed,
        [
            "movies\t1048592\tKids/open.mkv",
            "movies\t1048592\tlink.mkv",
            "movies\t1048592\tmovie.mkv",
            "movies\t1048592\tnew\\nline.mkv",
            "tv\t1048592\tShow/S01E01.mkv",
        ]
        .map(|line| format!("publish\t{line}"))
    );
    let link = "link is broken, absolute, leaves the library or leads to an unusable name";
    for (kind, reason, path) in [
        (
            "tv",
            "hidden, sample, extras or system name",
            "Show/Extras/",
        ),
        (
            "movies",
            "hidden, sample, extras or system name",
            ".hidden.mkv",
        ),
        (
            "movies",
            "hidden, sample, extras or system name",
            ".private/",
        ),
        (
            "movies",
            "hidden, sample, extras or system name",
            "Film/film-sample.mkv",
        ),
        ("movies", "EXCLUDE_DIRS", "Private/"),
        ("movies", ".kinoignore", "Kids/secret.mkv"),
        ("movies", ".kinoignore", "Whole/"),
        ("movies", "smaller than 1 MiB", "small.mkv"),
        ("movies", "not a video file", "Film/poster.jpg"),
        ("movies", "cannot be opened", "locked.mkv"),
        ("movies", "name contains a backslash", "back\\slash.mkv"),
        ("movies", "link to an excluded file", "link-private.mkv"),
        ("movies", "link to an excluded file", "link-secret.mkv"),
        ("movies", "link to a folder", "link-folder"),
        ("movies", link, "link-outside.mkv"),
        ("movies", link, "link-broken.mkv"),
        ("movies", link, "link-absolute.mkv"),
    ] {
        let line = format!("exclude\t{kind}\t{reason}\t{path}");
        assert!(
            printed.lines().any(|printed| printed == line),
            "{line}: {printed}"
        );
    }
    assert_eq!(
        output.status.code(),
        Some(1),
        "unreadable files were not reported"
    );
}

#[test]
fn unwritable_state_with_a_limit_exits_with_the_reason() {
    let cert = make_cert();
    let hub = AgentHub::start(&cert);
    let dirs = AgentDirs::new();
    std::fs::remove_dir(&dirs.state).unwrap();
    std::fs::write(&dirs.state, b"not a directory").unwrap();
    let mut child = spawn_agent(
        &dirs,
        &hub,
        &cert,
        &[("DAILY_LIMIT_GB", "1"), ("HUB_CA_FILE", "")],
    );
    let status = wait_for_child(&mut child.child, Duration::from_secs(10));
    let (_, stderr) = child_output(&mut child);
    assert!(!status.success(), "agent unexpectedly started");
    assert!(
        stderr.contains(dirs.state.to_string_lossy().as_ref()),
        "startup error did not name the state directory: {stderr}"
    );
    assert!(
        stderr.contains("usage"),
        "startup error lacked the cause: {stderr}"
    );
}

#[test]
fn access_log_is_independent_and_controls_path_output() {
    let cert = make_cert();
    let hub = AgentHub::start(&cert);
    let dirs = AgentDirs::new();
    let mut child = spawn_agent(
        &dirs,
        &hub,
        &cert,
        &[("ACCESS_LOG", "1"), ("LOG_LEVEL", "off")],
    );
    assert!(
        wait_until(
            || hub.range_response().is_some() && hub.error_responses().len() >= 2,
            Duration::from_secs(20)
        ),
        "range responses did not arrive"
    );
    let (status, stdout, stderr) = stop_agent(&mut child);
    assert!(status.success(), "agent exit status was {status}");
    let access = stdout
        .lines()
        .filter(|line| line.contains("access ") && line.contains("path="))
        .collect::<Vec<_>>();
    assert!(
        !access.is_empty(),
        "access log was empty: {stdout} {stderr}"
    );
    assert!(
        access.iter().any(|line| {
            line.contains("movie.mkv") && line.contains("bytes=") && line.contains("result=ok")
        }),
        "access log lacked transfer details: {access:?}"
    );
    for line in &access {
        let (time, rest) = line.split_once(' ').unwrap();
        assert!(time.parse::<jiff::Timestamp>().is_ok(), "no time: {line}");
        assert!(rest.starts_with("[donor] INFO access kind="), "{line}");
    }

    let quiet_hub = AgentHub::start(&cert);
    let quiet_dirs = AgentDirs::new();
    let mut quiet_child = spawn_agent(
        &quiet_dirs,
        &quiet_hub,
        &cert,
        &[("ACCESS_LOG", "0"), ("LOG_LEVEL", "info")],
    );
    assert!(
        wait_until(
            || quiet_hub.range_response().is_some() && quiet_hub.error_responses().len() >= 2,
            Duration::from_secs(20)
        ),
        "quiet range responses did not arrive"
    );
    let (status, stdout, stderr) = stop_agent(&mut quiet_child);
    assert!(status.success(), "quiet agent exit status was {status}");
    assert!(
        !stdout.contains("path="),
        "path logged without access log: {stdout}"
    );
    assert!(
        !stderr.contains("path="),
        "path logged without access log: {stderr}"
    );
}

#[test]
fn paused_file_closes_tunnels_and_removal_resumes() {
    let cert = make_cert();
    let hub = AgentHub::start_hold(&cert);
    let dirs = AgentDirs::new();
    let mut child = spawn_agent(
        &dirs,
        &hub,
        &cert,
        &[("RATE_LIMIT_ENABLED", "1"), ("PLEDGED_MBPS", "0.01")],
    );
    assert!(
        wait_until(
            || hub.transfer_bytes() >= 256 * 1024,
            Duration::from_secs(10)
        ),
        "transfer did not start"
    );
    assert!(
        wait_until(|| hub.heartbeat_count() > 0, Duration::from_secs(10)),
        "initial heartbeat did not arrive"
    );
    std::fs::write(dirs.state.join("paused"), b"paused").unwrap();
    assert!(
        wait_until(|| hub.active_sockets() == 0, Duration::from_secs(10)),
        "paused transfer remained open"
    );
    let paused_tunnels = hub.tunnel_count();
    let paused_heartbeats = hub.heartbeat_count();
    assert!(
        !wait_until(
            || hub.tunnel_count() > paused_tunnels || hub.heartbeat_count() > paused_heartbeats,
            Duration::from_secs(11)
        ),
        "paused agent contacted the hub"
    );
    std::fs::remove_file(dirs.state.join("paused")).unwrap();
    assert!(
        wait_until(
            || hub.tunnel_count() > paused_tunnels,
            Duration::from_secs(10)
        ),
        "tunnel did not resume"
    );
    assert!(
        wait_until(
            || hub.heartbeat_count() > paused_heartbeats,
            Duration::from_secs(12)
        ),
        "heartbeat did not resume"
    );
    let (status, _, _) = stop_agent(&mut child);
    assert!(status.success(), "agent exit status was {status}");
}

#[test]
fn stop_does_not_wait_for_a_transfer_that_nobody_reads() {
    let cert = make_cert();
    let hub = AgentHub::start_hold(&cert);
    hub.shared.stall.store(true, Ordering::Release);
    let dirs = AgentDirs::new();
    std::fs::File::options()
        .write(true)
        .open(dirs.movies.join("movie.mkv"))
        .unwrap()
        .set_len(STALLED_FILE_SIZE)
        .unwrap();
    let mut child = spawn_agent(&dirs, &hub, &cert, &[("LOG_LEVEL", "info")]);
    assert!(
        wait_until(|| hub.range_response().is_some(), Duration::from_secs(10)),
        "transfer did not start"
    );
    thread::sleep(Duration::from_secs(1));
    let stopping = Instant::now();
    let (status, stdout, stderr) = stop_agent(&mut child);
    let elapsed = stopping.elapsed();
    let output = format!("{stdout}{stderr}");
    assert!(status.success(), "agent exit status was {status}");
    assert!(elapsed < Duration::from_secs(5), "stop took {elapsed:?}");
    assert!(output.contains("stopped cleanly"), "{output}");
    assert!(!output.contains("did not stop"), "{output}");
}

#[test]
fn stop_does_not_wait_for_a_hub_that_does_not_answer() {
    let cert = make_cert();
    let hub = AgentHub::start_hold(&cert);
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}", silent.local_addr().unwrap());
    let dirs = AgentDirs::new();
    let extra = [("LOG_LEVEL", "info"), ("HUB_URL", url.as_str())];
    let mut child = spawn_agent(&dirs, &hub, &cert, &extra);
    let _status_and_tunnels = [(); 3].map(|()| silent.accept().unwrap());
    let stopping = Instant::now();
    let (status, stdout, stderr) = stop_agent(&mut child);
    let elapsed = stopping.elapsed();
    let output = format!("{stdout}{stderr}");
    assert!(status.success(), "agent exit status was {status}");
    assert!(elapsed < Duration::from_secs(5), "stop took {elapsed:?}");
    assert!(output.contains("stopped cleanly"), "{output}");
}

#[test]
fn daily_limit_cuts_transfer_and_survives_restart() {
    let cert = make_cert();
    let hub = AgentHub::start_hold(&cert);
    let dirs = AgentDirs::new();
    let extra = [
        ("DAILY_LIMIT_GB", "0.000262144"),
        ("RATE_LIMIT_ENABLED", "1"),
        ("PLEDGED_MBPS", "0.01"),
    ];
    let mut child = spawn_agent(&dirs, &hub, &cert, &extra);
    assert!(
        wait_until(|| hub.transfer_bytes() > 0, Duration::from_secs(10)),
        "limited transfer did not start"
    );
    assert!(
        wait_until(|| hub.active_sockets() == 0, Duration::from_secs(10)),
        "daily limit did not close the transfer"
    );
    let sent = hub.transfer_bytes();
    assert!(
        sent >= 262_144 && sent < FILE_SIZE as u64,
        "transfer was not cut at the daily limit: {sent}"
    );
    let (status, _, _) = stop_agent(&mut child);
    assert!(status.success(), "agent exit status was {status}");
    let stored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dirs.state.join("usage.json")).unwrap()).unwrap();
    let recorded = stored
        .as_object()
        .unwrap()
        .values()
        .filter_map(serde_json::Value::as_u64)
        .sum::<u64>();
    assert!(recorded >= 262_144, "usage count was not saved: {recorded}");

    let tunnels = hub.tunnel_count();
    let heartbeats = hub.heartbeat_count();
    let _ = std::fs::remove_file(dirs.scratch.join("status.json"));
    let mut restarted = spawn_agent(&dirs, &hub, &cert, &extra);
    assert!(
        wait_until(
            || std::fs::read_to_string(dirs.scratch.join("status.json"))
                .is_ok_and(|status| status.contains("\"daily_quota\"")),
            Duration::from_secs(10)
        ),
        "restart did not restore the daily limit"
    );
    assert!(
        !wait_until(
            || hub.tunnel_count() > tunnels || hub.heartbeat_count() > heartbeats,
            Duration::from_millis(750)
        ),
        "restart reset the daily count"
    );
    let (status, _, _) = stop_agent(&mut restarted);
    assert!(status.success(), "restarted agent exit status was {status}");
}

#[test]
fn saved_index_serves_while_the_first_rescan_is_blocked() {
    let cert = make_cert();
    let first_hub = AgentHub::start(&cert);
    let dirs = AgentDirs::new();
    let mut first = spawn_agent(&dirs, &first_hub, &cert, &[]);
    assert!(
        wait_until(|| first_hub.catalog_seen(), Duration::from_secs(25)),
        "initial catalog was not saved"
    );
    let (status, _, _) = stop_agent(&mut first);
    assert!(status.success(), "initial agent exit status was {status}");

    std::fs::write(dirs.movies.join("slow.mkv"), vec![b'y'; FILE_SIZE]).unwrap();
    let probe = GatedProbe::new(&dirs);
    let second_hub = AgentHub::start(&cert);
    let mut second = spawn_agent(
        &dirs,
        &second_hub,
        &cert,
        &[
            ("FFPROBE_PATH", probe.script.to_str().unwrap()),
            // The probe is a shell script; the policy lets the probe run, but not its interpreter.
            ("LANDLOCK", "off"),
            ("PROBE_TIMEOUT_SEC", "60"),
        ],
    );
    assert!(probe.wait_started(1), "rescan did not invoke the probe");
    let served = wait_until(
        || second_hub.range_response().is_some(),
        Duration::from_secs(10),
    );
    assert!(served, "saved index was not served during the rescan");
    assert!(probe.is_blocked(1), "rescan ended before the range arrived");
    probe.release(1);
    let (status, _, _) = stop_agent(&mut second);
    assert!(status.success(), "restarted agent exit status was {status}");
}

struct GatedProbe {
    script: PathBuf,
    gates: [(PathBuf, OnceCell<std::fs::File>); 2],
}

impl GatedProbe {
    fn new(dirs: &AgentDirs) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let root = dirs.movies.parent().unwrap();
        let script = root.join("gated-probe.sh");
        let gates = [1, 2].map(|run| (root.join(format!("gate.{run}")), OnceCell::new()));
        for (gate, _) in &gates {
            let created = Command::new("mkfifo").arg(gate).status().unwrap();
            assert!(created.success());
        }
        let text = format!(
            "#!/bin/sh\ngate='{}'\n[ -e \"$gate\" ] || gate='{}'\nread -r _ < \"$gate\"\nexit 1\n",
            gates[0].0.display(),
            gates[1].0.display()
        );
        std::fs::write(&script, text).unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();
        Self { script, gates }
    }

    fn open_if_blocked(&self, run: usize) -> Option<std::fs::File> {
        use std::os::unix::fs::OpenOptionsExt;

        std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
            .open(&self.gates[run - 1].0)
            .ok()
    }

    fn is_blocked(&self, run: usize) -> bool {
        self.open_if_blocked(run).is_some()
    }

    fn wait_started(&self, run: usize) -> bool {
        wait_until(
            || {
                self.open_if_blocked(run)
                    .is_some_and(|writer| self.gates[run - 1].1.set(writer).is_ok())
            },
            Duration::from_secs(10),
        )
    }

    fn release(&self, run: usize) {
        let (gate, writer) = &self.gates[run - 1];
        std::fs::remove_file(gate).unwrap();
        writer.get().unwrap().write_all(b"\n").unwrap();
    }
}

fn item_paths(heartbeat: &serde_json::Value) -> Option<String> {
    heartbeat.get("items").map(serde_json::Value::to_string)
}

fn is_scanning(heartbeat: &serde_json::Value) -> bool {
    heartbeat["scanning"].as_bool().unwrap()
}

fn save_first_catalog(dirs: &AgentDirs, cert: &TestCert) {
    let hub = AgentHub::start(cert);
    let mut agent = spawn_agent(dirs, &hub, cert, &[]);
    assert!(
        wait_until(|| hub.catalog_seen(), Duration::from_secs(25)),
        "initial catalog was not saved"
    );
    let (status, _, _) = stop_agent(&mut agent);
    assert!(status.success(), "initial agent exit status was {status}");
}

#[test]
fn restart_keeps_the_old_catalog_private_until_the_first_scan_ends() {
    let cert = make_cert();
    let dirs = AgentDirs::new();
    std::fs::create_dir(dirs.movies.join("Private")).unwrap();
    std::fs::write(
        dirs.movies.join("Private/secret.mkv"),
        vec![b'z'; FILE_SIZE],
    )
    .unwrap();
    save_first_catalog(&dirs, &cert);
    let saved = std::fs::read_to_string(dirs.state.join("publish.v1.json")).unwrap();
    assert!(saved.contains("secret.mkv"));

    std::fs::write(dirs.movies.join("slow.mkv"), vec![b'y'; FILE_SIZE]).unwrap();
    let probe = GatedProbe::new(&dirs);
    let hub = AgentHub::start(&cert);
    let mut agent = spawn_agent(
        &dirs,
        &hub,
        &cert,
        &[
            ("EXCLUDE_DIRS", "Private"),
            ("FFPROBE_PATH", probe.script.to_str().unwrap()),
            // The probe is a shell script; the policy lets the probe run, but not its interpreter.
            ("LANDLOCK", "off"),
            ("PROBE_TIMEOUT_SEC", "60"),
        ],
    );
    assert!(probe.wait_started(1), "first scan did not start");
    assert!(
        wait_until(|| hub.heartbeats().len() == 1, Duration::from_secs(5)),
        "no heartbeat during the first scan"
    );
    assert!(
        wait_until(|| hub.range_response().is_some(), Duration::from_secs(10)),
        "saved catalog was not served during the first scan"
    );
    std::fs::write(dirs.movies.join("second.mkv"), vec![b'w'; FILE_SIZE]).unwrap();
    let during_first = hub.heartbeats();
    probe.release(1);

    let released = wait_until(
        || hub.heartbeats().len() > during_first.len(),
        Duration::from_secs(5),
    );
    assert!(released, "the finished scan did not wake the heartbeat");
    assert!(probe.wait_started(2), "second scan did not start");
    let before = hub.heartbeats().len();
    assert!(
        wait_until(|| hub.heartbeats().len() > before, Duration::from_secs(15)),
        "no heartbeat during the second scan"
    );
    probe.release(2);
    assert!(
        wait_until(
            || {
                hub.heartbeats().iter().any(|(_, body)| {
                    item_paths(body).is_some_and(|items| items.contains("second.mkv"))
                })
            },
            Duration::from_secs(5)
        ),
        "the second scan was not published"
    );
    let (status, _, _) = stop_agent(&mut agent);
    assert!(status.success(), "agent exit status was {status}");

    for (_, body) in &during_first {
        assert!(is_scanning(body));
        assert!(item_paths(body).is_none());
    }
    let heartbeats = hub.heartbeats();
    let after_first = &heartbeats[during_first.len()..];
    assert!(after_first.iter().all(|(_, body)| !is_scanning(body)));
    let first_items = item_paths(&after_first[0].1).unwrap();
    assert!(first_items.contains("movie.mkv") && first_items.contains("slow.mkv"));
    assert!(!first_items.contains("second.mkv"));
    assert!(
        heartbeats
            .iter()
            .all(|(_, body)| !body.to_string().contains("secret.mkv"))
    );
}

#[test]
fn restart_without_changes_releases_the_saved_catalog() {
    let cert = make_cert();
    let dirs = AgentDirs::new();
    save_first_catalog(&dirs, &cert);
    let hub = AgentHub::start(&cert);
    let mut agent = spawn_agent(&dirs, &hub, &cert, &[]);
    let released = wait_until(
        || hub.heartbeats().iter().any(|(_, body)| !is_scanning(body)),
        Duration::from_secs(5),
    );
    let (status, _, _) = stop_agent(&mut agent);
    assert!(status.success(), "agent exit status was {status}");
    assert!(released, "an unchanged first scan did not end scanning");
    let heartbeats = hub.heartbeats();
    let first_done = heartbeats
        .iter()
        .position(|(_, body)| !is_scanning(body))
        .unwrap();
    assert!(
        heartbeats[..first_done]
            .iter()
            .all(|(_, body)| item_paths(body).is_none())
    );
    assert!(
        item_paths(&heartbeats[first_done].1)
            .unwrap()
            .contains("movie.mkv")
    );
}

#[test]
fn restart_walks_the_library_once() {
    let cert = make_cert();
    let dirs = AgentDirs::new();
    save_first_catalog(&dirs, &cert);
    let hub = AgentHub::start(&cert);
    let mut agent = spawn_agent(&dirs, &hub, &cert, &[("LOG_LEVEL", "info")]);
    let released = wait_until(
        || hub.heartbeats().iter().any(|(_, body)| !is_scanning(body)),
        Duration::from_secs(5),
    );
    thread::sleep(Duration::from_secs(3));
    let (status, stdout, stderr) = stop_agent(&mut agent);
    assert!(status.success(), "agent exit status was {status}");
    assert!(released, "an unchanged first scan did not end scanning");
    let walks = format!("{stdout}{stderr}")
        .matches("Catalog scan finished")
        .count();
    assert_eq!(walks, 1);
}

#[test]
fn log_shows_the_scan_and_the_published_list_without_names() {
    let cert = make_cert();
    let dirs = AgentDirs::new();
    std::fs::create_dir(dirs.movies.join("Extras")).unwrap();
    let hub = AgentHub::start(&cert);
    let mut agent = spawn_agent(&dirs, &hub, &cert, &[("LOG_LEVEL", "info")]);
    let seen = wait_until(|| hub.catalog_seen(), Duration::from_secs(25));
    thread::sleep(Duration::from_millis(500));
    let (status, stdout, stderr) = stop_agent(&mut agent);
    assert!(status.success(), "agent exit status was {status}");
    assert!(seen, "the catalog was not published");
    let log = format!("{stdout}{stderr}");
    for line in [
        "Skipped 1 excluded/hidden subfolder(s) locally",
        "Catalog scan finished: 1 media files in ",
        "Published catalog (1 files, RTT ",
    ] {
        assert_eq!(log.matches(line).count(), 1, "{line}: {log}");
    }
    assert!(!log.contains("Extras") && !log.contains("movie.mkv"));
}

#[test]
fn restart_never_sends_names_hidden_by_a_new_kinoignore() {
    for (ignore, contents) in [("tv/.kinoignore", "*\n"), ("tv/Show/.kinoignore", "")] {
        let cert = make_cert();
        let dirs = AgentDirs::new();
        std::fs::create_dir(dirs.tv.join("Show")).unwrap();
        std::fs::write(dirs.tv.join("Show/secret.mkv"), vec![b'z'; FILE_SIZE]).unwrap();
        save_first_catalog(&dirs, &cert);
        let saved = std::fs::read_to_string(dirs.state.join("publish.v1.json")).unwrap();
        assert!(saved.contains("secret.mkv"));

        std::fs::write(dirs.tv.parent().unwrap().join(ignore), contents).unwrap();
        let hub = AgentHub::start(&cert);
        let mut agent = spawn_agent(&dirs, &hub, &cert, &[]);
        let sent = wait_until(
            || {
                hub.heartbeats()
                    .iter()
                    .any(|(_, body)| item_paths(body).is_some())
            },
            Duration::from_secs(15),
        );
        let (status, _, _) = stop_agent(&mut agent);
        assert!(status.success(), "agent exit status was {status}");
        assert!(sent, "the other films were not sent");
        for (_, body) in hub.heartbeats() {
            assert!(!body.to_string().contains("secret.mkv"), "{ignore}");
        }
    }
}

#[test]
fn start_without_media_folders_sends_nothing_and_stays_scanning() {
    for with_saved_state in [false, true] {
        let cert = make_cert();
        let dirs = AgentDirs::new();
        if with_saved_state {
            save_first_catalog(&dirs, &cert);
        }
        std::fs::remove_dir_all(&dirs.movies).unwrap();
        std::fs::remove_dir_all(&dirs.tv).unwrap();
        let hub = AgentHub::start(&cert);
        let mut agent = spawn_agent(&dirs, &hub, &cert, &[("LOG_LEVEL", "warn")]);
        let beats = wait_until(|| hub.heartbeats().len() >= 2, Duration::from_secs(20));
        let (status, stdout, stderr) = stop_agent(&mut agent);
        assert!(status.success(), "agent exit status was {status}");
        assert!(beats, "the agent sent no second heartbeat");
        for (_, body) in hub.heartbeats() {
            assert!(is_scanning(&body), "saved state: {with_saved_state}");
            assert!(item_paths(&body).is_none());
        }
        assert!(format!("{stdout}{stderr}").contains("no media root is mounted yet"));
    }
}

#[test]
fn unwritable_state_holds_the_old_list_back_and_names_the_cause() {
    use std::os::unix::fs::PermissionsExt;

    let cert = make_cert();
    let dirs = AgentDirs::new();
    save_first_catalog(&dirs, &cert);
    std::fs::write(dirs.movies.join("slow.mkv"), vec![b'y'; FILE_SIZE]).unwrap();
    let probe = GatedProbe::new(&dirs);
    let hub = AgentHub::start(&cert);
    let mut agent = spawn_agent(
        &dirs,
        &hub,
        &cert,
        &[
            ("FFPROBE_PATH", probe.script.to_str().unwrap()),
            // The probe is a shell script; the policy lets the probe run, but not its interpreter.
            ("LANDLOCK", "off"),
            ("PROBE_TIMEOUT_SEC", "60"),
            ("LOG_LEVEL", "warn"),
        ],
    );
    assert!(probe.wait_started(1), "first scan did not start");
    std::fs::set_permissions(&dirs.state, std::fs::Permissions::from_mode(0o500)).unwrap();
    probe.release(1);
    let beats = wait_until(|| hub.heartbeats().len() >= 2, Duration::from_secs(20));
    std::fs::set_permissions(&dirs.state, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (_, stdout, stderr) = stop_agent(&mut agent);
    assert!(beats, "the agent sent no second heartbeat");
    for (_, body) in hub.heartbeats() {
        assert!(is_scanning(&body));
        assert!(item_paths(&body).is_none());
    }
    let log = format!("{stdout}{stderr}");
    let causes = log
        .lines()
        .filter(|line| line.contains("cannot save the") && line.contains("Permission denied"));
    assert_eq!(causes.count(), 1, "{log}");
}

#[test]
fn failing_hub_gets_one_early_heartbeat_per_scan() {
    let cert = make_cert();
    let dirs = AgentDirs::new();
    let probe = GatedProbe::new(&dirs);
    let hub = AgentHub::start(&cert);
    hub.reject_heartbeats();
    let mut agent = spawn_agent(
        &dirs,
        &hub,
        &cert,
        &[
            ("FFPROBE_PATH", probe.script.to_str().unwrap()),
            // The probe is a shell script; the policy lets the probe run, but not its interpreter.
            ("LANDLOCK", "off"),
            ("PROBE_TIMEOUT_SEC", "60"),
        ],
    );
    assert!(probe.wait_started(1), "first scan did not start");
    assert!(
        wait_until(|| hub.heartbeats().len() == 1, Duration::from_secs(5)),
        "first heartbeat did not arrive"
    );
    thread::sleep(Duration::from_secs(2));
    assert_eq!(hub.heartbeats().len(), 1);
    probe.release(1);
    let early = wait_until(|| hub.heartbeats().len() == 2, Duration::from_secs(4));
    let regular = wait_until(|| hub.heartbeats().len() == 4, Duration::from_secs(30));
    let (status, _, _) = stop_agent(&mut agent);
    assert!(status.success(), "agent exit status was {status}");
    assert!(early, "the finished scan did not wake the heartbeat");
    assert!(regular, "heartbeats stopped after failures");
    let times = hub
        .heartbeats()
        .iter()
        .map(|(at, _)| *at)
        .collect::<Vec<_>>();
    for pair in times[1..].windows(2) {
        assert!(
            pair[1].duration_since(pair[0]) >= Duration::from_millis(9_500),
            "a failing hub was asked again within the interval"
        );
    }
}

#[test]
fn start_and_clean_stop_are_logged_without_the_token() {
    let cert = make_cert();
    let dirs = AgentDirs::new();
    let hub = AgentHub::start(&cert);
    let mut agent = spawn_agent(
        &dirs,
        &hub,
        &cert,
        &[
            ("LOG_LEVEL", "info"),
            ("POOL_SIZE", "3"),
            ("PLEDGED_MBPS", "250"),
            ("RATE_LIMIT_ENABLED", "1"),
            ("MAX_ACTIVE_TRANSFERS", "5"),
            ("RESCAN_INTERVAL_SEC", "7200"),
            ("MTIME_CHECK_INTERVAL_SEC", "900"),
        ],
    );
    assert!(
        wait_until(|| hub.catalog_seen(), Duration::from_secs(25)),
        "catalog was not sent to the hub"
    );
    let (status, stdout, stderr) = stop_agent(&mut agent);
    assert!(status.success(), "agent exit status was {status}");
    let expected = format!(
        "INFO Starting Vas3k.Kino donor agent {} -> 127.0.0.1 (pool=3, limit=250.0 Mbps [ON], max_transfers=5, rescan=7200s, mtime=900s)",
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(
        stdout
            .lines()
            .filter(|line| line.ends_with(&expected))
            .count(),
        1,
        "stdout: {stdout}"
    );
    assert!(
        stdout
            .trim_end()
            .ends_with("INFO Donor agent stopped cleanly"),
        "stdout: {stdout}"
    );
    assert!(!stdout.contains(TOKEN) && !stderr.contains(TOKEN));
}

#[test]
fn configuration_errors_name_the_variable_and_the_reason() {
    let cert = make_cert();
    let dirs = AgentDirs::new();
    let hub = AgentHub::start(&cert);
    for (name, value, expected) in [
        (
            "HEARTBEAT_INTERVAL_SEC",
            "soon",
            "Configuration error: HEARTBEAT_INTERVAL_SEC: expected a number",
        ),
        (
            "DONOR_TOKEN",
            "sensitive value!",
            "Configuration error: DONOR_TOKEN: contains disallowed characters",
        ),
        (
            "HUB_URL",
            "https://user:sensitive@hub.example",
            "Configuration error: HUB_URL: invalid authority or userinfo",
        ),
    ] {
        let mut agent = spawn_agent(&dirs, &hub, &cert, &[(name, value), ("HUB_CA_FILE", "")]);
        let status = wait_for_child(&mut agent.child, Duration::from_secs(10));
        let (stdout, stderr) = child_output(&mut agent);
        assert_eq!(status.code(), Some(2));
        assert_eq!(stderr.trim_end(), expected);
        assert!(!stdout.contains("sensitive"));
    }
}

#[cfg(feature = "media-dbs")]
fn jellyfin_database(path: &Path, dirs: &AgentDirs) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .execute_batch(&format!(
            "CREATE TABLE BaseItemProviders (ItemId TEXT, ProviderId TEXT, ProviderValue TEXT); CREATE TABLE BaseItems (Id TEXT, Type TEXT, Path TEXT, SeriesId TEXT, Size INTEGER, IsVirtualItem INTEGER); INSERT INTO BaseItemProviders VALUES ('movie-id', 'imdb', 'tt1111111'); INSERT INTO BaseItems VALUES ('movie-id', 'MediaBrowser.Controller.Entities.Movies.Movie', '{}', NULL, {FILE_SIZE}, 0);",
            dirs.movies.join("movie.mkv").display()
        ))
        .unwrap();
    connection
}

#[cfg(feature = "media-dbs")]
#[test]
fn database_in_the_root_folder_is_read_under_landlock() {
    let cert = make_cert();
    let dirs = AgentDirs::new();
    let built = dirs.state.parent().unwrap().join("jellyfin.db");
    drop(jellyfin_database(&built, &dirs));
    let database = "/kino-root.db";
    std::fs::copy(&built, database).expect("scripts/check.Dockerfile creates /kino-root.db");
    let hub = AgentHub::start(&cert);
    let mut agent = spawn_agent(&dirs, &hub, &cert, &[("JELLYFIN_DB", database)]);
    let read = wait_until(
        || {
            hub.heartbeats()
                .iter()
                .any(|(_, body)| item_paths(body).is_some_and(|items| items.contains("tt1111111")))
        },
        Duration::from_secs(25),
    );
    let (status, stdout, stderr) = stop_agent(&mut agent);
    assert!(status.success(), "agent exit status was {status}: {stderr}");
    assert!(read, "the database in / was not read: {stdout} {stderr}");
}

#[cfg(feature = "media-dbs")]
#[test]
fn every_scan_reads_the_media_server_ids_again() {
    let cert = make_cert();
    let dirs = AgentDirs::new();
    save_first_catalog(&dirs, &cert);
    let database = dirs.state.parent().unwrap().join("jellyfin.db");
    let connection = jellyfin_database(&database, &dirs);

    std::fs::write(dirs.movies.join("slow.mkv"), vec![b'y'; FILE_SIZE]).unwrap();
    let probe = GatedProbe::new(&dirs);
    let hub = AgentHub::start(&cert);
    let mut agent = spawn_agent(
        &dirs,
        &hub,
        &cert,
        &[
            ("JELLYFIN_DB", database.to_str().unwrap()),
            ("FFPROBE_PATH", probe.script.to_str().unwrap()),
            // The probe is a shell script; the policy lets the probe run, but not its interpreter.
            ("LANDLOCK", "off"),
            ("PROBE_TIMEOUT_SEC", "60"),
        ],
    );
    assert!(probe.wait_started(1), "first scan did not reach the probe");
    connection
        .execute_batch("UPDATE BaseItemProviders SET ProviderValue = 'tt2222222';")
        .unwrap();
    std::fs::create_dir(dirs.movies.join("new")).unwrap();
    probe.release(1);
    let published = |id: &str| {
        wait_until(
            || {
                hub.heartbeats()
                    .iter()
                    .any(|(_, body)| item_paths(body).is_some_and(|items| items.contains(id)))
            },
            Duration::from_secs(5),
        )
    };
    let second = published("tt2222222");
    let saved = std::fs::read_to_string(dirs.state.join("publish.v1.json")).unwrap();
    let (status, _, _) = stop_agent(&mut agent);
    assert!(status.success(), "agent exit status was {status}");
    assert!(second, "a new id did not arrive: {saved}");
}

#[cfg(feature = "media-dbs")]
#[test]
fn number_added_by_a_running_media_server_reaches_the_hub_soon() {
    let cert = make_cert();
    let dirs = AgentDirs::new();
    let folder = dirs.state.parent().unwrap().join("server");
    std::fs::create_dir(&folder).unwrap();
    let database = folder.join("jellyfin.db");
    let server = jellyfin_database(&database, &dirs);
    server
        .execute_batch("PRAGMA journal_mode = WAL; DELETE FROM BaseItemProviders;")
        .unwrap();
    let hub = AgentHub::start(&cert);
    let mut agent = spawn_agent(
        &dirs,
        &hub,
        &cert,
        &[
            ("JELLYFIN_DB", database.to_str().unwrap()),
            ("MEDIA_DB_CHECK_INTERVAL_SEC", "10"),
            ("LOG_LEVEL", "info"),
        ],
    );
    assert!(wait_until(|| hub.catalog_seen(), Duration::from_secs(25)));
    server
        .execute_batch("INSERT INTO BaseItemProviders VALUES ('movie-id', 'imdb', 'tt3333333');")
        .unwrap();
    let arrived = wait_until(
        || {
            hub.heartbeats()
                .iter()
                .any(|(_, body)| item_paths(body).is_some_and(|items| items.contains("tt3333333")))
        },
        Duration::from_secs(25),
    );
    let (status, stdout, stderr) = stop_agent(&mut agent);
    assert!(status.success(), "agent exit status was {status}: {stderr}");
    assert!(arrived, "the number did not arrive: {stdout}");
    assert_eq!(stdout.matches("Catalog scan finished").count(), 2);
    assert!(!stdout.contains("JELLYFIN_DB"), "{stdout}");
}

#[test]
fn webhook_calls_bring_a_new_film_to_the_hub_and_never_hold_up_the_stop() {
    const HOOK: &str = "webhook-token-0123456789";
    let cert = make_cert();
    let dirs = AgentDirs::new();
    let hub = AgentHub::start(&cert);
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut agent = spawn_agent(
        &dirs,
        &hub,
        &cert,
        &[
            ("WEBHOOK_PORT", port.to_string().as_str()),
            ("WEBHOOK_TOKEN", HOOK),
            ("LOG_LEVEL", "debug"),
        ],
    );
    assert!(wait_until(|| hub.catalog_seen(), Duration::from_secs(25)));
    let post = |token: &str| {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .write_all(format!("POST /webhook/{token} HTTP/1.1\r\n\r\n").as_bytes())
            .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    };
    std::fs::write(dirs.movies.join("added.mkv"), vec![b'x'; FILE_SIZE]).unwrap();
    for _ in 0..20 {
        assert!(post(HOOK).starts_with("HTTP/1.1 204 "));
        assert!(post("wrong-token-0123456789ab").starts_with("HTTP/1.1 404 "));
    }
    let arrived = wait_until(
        || {
            hub.heartbeats()
                .iter()
                .any(|(_, body)| item_paths(body).is_some_and(|items| items.contains("added.mkv")))
        },
        Duration::from_secs(25),
    );
    let mut open = TcpStream::connect(("127.0.0.1", port)).unwrap();
    open.write_all(b"POST /web").unwrap();
    thread::sleep(Duration::from_millis(200));
    let stopping = Instant::now();
    let (status, stdout, stderr) = stop_agent(&mut agent);
    assert!(stopping.elapsed() < Duration::from_secs(4), "slow stop");
    assert!(status.success(), "agent exit status was {status}: {stderr}");
    assert!(arrived, "the film did not arrive: {stdout}");
    let logged = stdout + &stderr;
    for secret in [HOOK, "wrong-token", "/webhook/"] {
        assert!(!logged.contains(secret), "{logged}");
    }
    assert_eq!(logged.matches("Webhook call accepted").count(), 1);
    assert_eq!(logged.matches("Webhook call refused").count(), 1);
    assert_eq!(logged.matches("Catalog scan finished").count(), 2);
}

#[test]
fn missing_media_folder_below_the_file_system_root_is_named() {
    if landlock::skip_requested() {
        return;
    }
    let cert = make_cert();
    let dirs = AgentDirs::new();
    let hub = AgentHub::start(&cert);
    let mut agent = spawn_agent(
        &dirs,
        &hub,
        &cert,
        &[("TV_DIR", "/kino-missing-tv"), ("LOG_LEVEL", "warn")],
    );
    assert!(
        wait_until(|| hub.catalog_seen(), Duration::from_secs(25)),
        "catalog was not sent to the hub"
    );
    let (status, stdout, _) = stop_agent(&mut agent);
    assert!(status.success(), "agent exit status was {status}");
    let warnings = stdout
        .lines()
        .filter(|line| {
            line.contains("WARN") && line.contains("TV_DIR /kino-missing-tv must exist when")
        })
        .count();
    assert_eq!(warnings, 1, "stdout: {stdout}");
    assert!(!stdout.contains("MOVIES_DIR"), "stdout: {stdout}");
}
