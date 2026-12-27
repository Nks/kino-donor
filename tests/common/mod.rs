#![allow(dead_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

pub mod landlock;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kino_donor::config::{Config, HubUrl, LandlockMode, LogFormat, Secret};

pub const MODE_HOLD: u8 = 0;
pub const MODE_DROP: u8 = 1;
pub const MODE_AUTH: u8 = 2;
pub const MODE_COMMAND: u8 = 3;
pub const MODE_CLOSE: u8 = 4;
pub const MODE_STALL: u8 = 5;
pub const MODE_EMPTY_LINE: u8 = 6;
pub const MODE_CUT: u8 = 7;
pub const CUT_AFTER: Duration = Duration::from_millis(600);
const NO_MODE: u8 = u8::MAX;

pub struct TestCert {
    pub ca_file: PathBuf,
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
    _temp: tempfile::TempDir,
}

pub fn make_cert() -> TestCert {
    make_cert_for(&["127.0.0.1", "localhost"])
}

pub fn make_cert_for(names: &[&str]) -> TestCert {
    let temp = tempfile::tempdir().unwrap();
    let names = names.iter().map(ToString::to_string).collect::<Vec<_>>();
    let certified = rcgen::generate_simple_self_signed(names).unwrap();
    let ca_file = temp.path().join("ca.pem");
    std::fs::write(&ca_file, certified.cert.pem()).unwrap();
    TestCert {
        ca_file,
        cert_der: certified.cert.der().to_vec(),
        key_der: certified.signing_key.serialize_der(),
        _temp: temp,
    }
}

pub fn make_config(cert: &TestCert, port: u16) -> Config {
    Config {
        hub: HubUrl {
            https: true,
            host: "127.0.0.1".to_owned(),
            port,
            base: String::new(),
        }
        .into(),
        token: Secret::from("pool-test-token"),
        webhook: None,
        allow_insecure_http: false,
        pledged_mbps: 300.0,
        rate_limit_enabled: true,
        pool_size: 4,
        max_active_transfers: 2,
        max_sub_extractions: 1,
        transfer_semaphore_timeout: Duration::from_secs(2),
        heartbeat_interval: Duration::from_secs(60),
        rescan_interval: Duration::from_secs(86400),
        mtime_check_interval: Duration::from_secs(3600),
        media_db_check_interval: Duration::from_secs(60),
        catalog_refresh_interval: Duration::from_secs(86400),
        paused_catalog_retry: Duration::from_secs(600),
        probe_cache_flush_every: 25,
        probe_fail_retry: Duration::from_secs(1800),
        sub_fail_retry: Duration::from_secs(1800),
        pool_backoff_base: Duration::from_millis(100),
        pool_backoff_max: Duration::from_secs(1),
        auth_revoked_retry: Duration::from_secs(1),
        movies_dir: PathBuf::from("/media/movies"),
        tv_dir: PathBuf::from("/media/tv"),
        exclude_dirs: String::new(),
        plex_db: None,
        jellyfin_db: None,
        probe_cache: None,
        log_level: log::LevelFilter::Info,
        state_dir: PathBuf::from("/state"),
        tmpdir: PathBuf::from("/tmp"),
        log_format: LogFormat::Text,
        ffmpeg_path: PathBuf::from("/usr/local/bin/ffmpeg"),
        ffprobe_path: PathBuf::from("/usr/local/bin/ffprobe"),
        probe_timeout: Duration::from_secs(20),
        sub_min_read_mbytes_per_sec: 30.0,
        sub_timeout_max: Duration::from_secs(3600),
        scan_yield_to_streams: true,
        root_missing_grace: Duration::from_secs(21600),
        hub_ca_file: Some(cert.ca_file.clone()),
        hub_relay: None,
        paranoid_mode: false,
        landlock: LandlockMode::Auto,
        allow_root: false,
        child_memory_limit_mb: 512,
        daily_limit_gb: 0.0,
        monthly_limit_gb: 0.0,
        active_hours: Vec::new(),
        tz: jiff::tz::TimeZone::UTC,
        access_log: true,
    }
}

#[allow(deprecated)]
pub fn server_config(cert: &TestCert) -> Arc<rustls::ServerConfig> {
    Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![rustls::pki_types::CertificateDer::from(
                cert.cert_der.clone(),
            )],
            rustls::pki_types::PrivateKeyDer::from(rustls::pki_types::PrivatePkcs8KeyDer::from(
                cert.key_der.clone(),
            )),
        )
        .unwrap(),
    )
}

struct ServerShared {
    mode: AtomicU8,
    next_mode: AtomicU8,
    connections: AtomicUsize,
    connected_at: Mutex<Vec<Instant>>,
    commands: AtomicUsize,
    next_id: AtomicU64,
    sockets: Mutex<HashMap<u64, Arc<TcpStream>>>,
    stop: AtomicBool,
}

pub struct MockHub {
    pub port: u16,
    shared: Arc<ServerShared>,
    listener_thread: Option<JoinHandle<()>>,
}

impl MockHub {
    pub fn start(cert: &TestCert, mode: u8) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0u16)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let shared = Arc::new(ServerShared {
            mode: AtomicU8::new(mode),
            next_mode: AtomicU8::new(NO_MODE),
            connections: AtomicUsize::new(0),
            connected_at: Mutex::new(Vec::new()),
            commands: AtomicUsize::new(0),
            next_id: AtomicU64::new(0),
            sockets: Mutex::new(HashMap::new()),
            stop: AtomicBool::new(false),
        });
        let config = server_config(cert);
        let listener_shared = Arc::clone(&shared);
        let listener_thread = std::thread::spawn(move || {
            while !listener_shared.stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let id = listener_shared.next_id.fetch_add(1, Ordering::AcqRel);
                        let connection_shared = Arc::clone(&listener_shared);
                        let connection_config = Arc::clone(&config);
                        std::thread::spawn(move || {
                            handle_connection(stream, id, connection_shared, connection_config);
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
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

    pub fn set_mode(&self, mode: u8) {
        self.shared.mode.store(mode, Ordering::Release);
    }

    pub fn set_next_mode(&self, mode: u8) {
        self.shared.next_mode.store(mode, Ordering::Release);
    }

    pub fn send_commands(&self, count: usize) {
        self.shared.commands.fetch_add(count, Ordering::AcqRel);
    }

    pub fn connected_at(&self) -> Vec<Instant> {
        lock(&self.shared.connected_at).clone()
    }

    pub fn drop_one(&self) {
        let socket = lock(&self.shared.sockets).values().next().cloned();
        let _ = socket.unwrap().shutdown(std::net::Shutdown::Both);
    }

    pub fn break_all(&self) {
        for socket in lock(&self.shared.sockets).values() {
            let mut socket: &TcpStream = socket;
            let _ = socket.write_all(b"not a tls record");
        }
    }

    pub fn drop_all(&self) {
        let sockets = lock(&self.shared.sockets)
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for socket in sockets {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }

    pub fn connections(&self) -> usize {
        self.shared.connections.load(Ordering::Acquire)
    }

    pub fn active_sockets(&self) -> usize {
        lock(&self.shared.sockets).len()
    }
}

impl Drop for MockHub {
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
    shared: Arc<ServerShared>,
    config: Arc<rustls::ServerConfig>,
) {
    let raw = match stream.try_clone() {
        Ok(raw) => Arc::new(raw),
        Err(_) => return,
    };
    lock(&shared.sockets).insert(id, Arc::clone(&raw));
    lock(&shared.connected_at).push(Instant::now());
    shared.connections.fetch_add(1, Ordering::AcqRel);
    let mode = match shared.next_mode.swap(NO_MODE, Ordering::AcqRel) {
        NO_MODE => shared.mode.load(Ordering::Acquire),
        mode => mode,
    };
    if mode == MODE_DROP {
        let _ = raw.shutdown(std::net::Shutdown::Both);
        lock(&shared.sockets).remove(&id);
        return;
    }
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
    if mode == MODE_STALL {
        std::thread::sleep(Duration::from_secs(5));
        lock(&shared.sockets).remove(&id);
        return;
    }
    if mode == MODE_AUTH {
        let _ = tls.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n");
        let _ = tls.flush();
    } else {
        let _ = tls.write_all(
            b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: vas3k-donor\r\nConnection: Upgrade\r\n\r\n",
        );
        if mode == MODE_COMMAND {
            let _ = tls.write_all(b"{\"op\":\"ping\"}\n");
        }
        if mode == MODE_EMPTY_LINE {
            let _ = tls.write_all(b"\n");
        }
        let _ = tls.flush();
        if mode == MODE_CUT {
            std::thread::sleep(CUT_AFTER);
        }
        if mode == MODE_CLOSE || mode == MODE_CUT {
            let _ = raw.shutdown(std::net::Shutdown::Both);
            lock(&shared.sockets).remove(&id);
            return;
        }
        if mode == MODE_HOLD {
            hold(&mut tls, &raw, &shared.commands);
        } else {
            drain(&mut tls);
        }
    }
    lock(&shared.sockets).remove(&id);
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

fn hold(stream: &mut (impl Read + Write), raw: &TcpStream, commands: &AtomicUsize) {
    let _ = raw.set_read_timeout(Some(Duration::from_millis(20)));
    let mut buffer = [0u8; 1024];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                let taken = commands.try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                    left.checked_sub(1)
                });
                if taken.is_ok() {
                    let _ = stream.write_all(b"{\"op\":\"ping\"}\n");
                    let _ = stream.flush();
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let _ = raw.set_read_timeout(None);
    drain(stream);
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

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
