#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kino_donor::config::{Config, HubUrl, LandlockMode, LogFormat, Secret};
use kino_donor::hub::pool::{
    BoolCallback, PoolHandle, PoolPhase, PoolState, Supervisor, SupervisorCtx, TunnelHandler,
};
use kino_donor::hub::tunnel::TlsSetup;
use kino_donor::shutdown::Stop;

const MODE_HOLD: u8 = 0;
const MODE_DROP: u8 = 1;
const MODE_AUTH: u8 = 2;
const MODE_COMMAND: u8 = 3;
const MODE_CLOSE: u8 = 4;
const MODE_STALL: u8 = 5;

#[test]
fn pool_state_counts_a_batch_as_one_failure_and_probes_once() {
    let started = Instant::now();
    let mut state = PoolState::new(
        4,
        Duration::from_millis(100),
        Duration::from_secs(1),
        Duration::from_secs(5),
    );
    let attempts: Vec<_> = (0..20).map(|_| state.start_connect(started)).collect();
    let first = attempts[0];
    let delay = state.connect_failed(started + Duration::from_millis(1), first, 1.0);
    assert_eq!(delay, Duration::from_millis(100));
    for attempt in attempts.iter().skip(1) {
        let _ = state.connect_failed(started + Duration::from_millis(2), *attempt, 1.0);
    }
    assert_eq!(state.failures(), 1);
    assert_eq!(
        state.phase(started + Duration::from_millis(2)),
        PoolPhase::Backoff
    );
    assert_eq!(state.wanted(started + Duration::from_millis(2)), 0);
    assert_eq!(
        state.next_wake(started + Duration::from_millis(2)),
        Some(started + Duration::from_millis(101))
    );

    let probe_time = started + Duration::from_millis(101);
    assert_eq!(state.wanted(probe_time), 1);
    let probe = state.try_start_connect(probe_time).unwrap();
    assert!(probe.is_probe());
    assert!(state.connect_succeeded(probe_time, probe));
    assert_eq!(state.phase(probe_time), PoolPhase::Probing);
    assert_eq!(state.failures(), 1);
    assert_eq!(state.idle(), 1);
    assert_eq!(state.wanted(probe_time), 0);
    assert_eq!(
        state.next_wake(probe_time),
        Some(probe_time + Duration::from_secs(5))
    );
    state.command_received(probe_time);
    assert_eq!(state.phase(probe_time), PoolPhase::Healthy);
    assert_eq!(state.failures(), 0);
    assert_eq!(state.idle(), 0);
    assert_eq!(state.active(), 1);
    assert_eq!(state.wanted(probe_time), 4);
}

#[test]
fn pool_state_exponential_delay_is_capped_and_factor_is_applied() {
    let started = Instant::now();
    let mut state = PoolState::new(
        1,
        Duration::from_millis(100),
        Duration::from_millis(250),
        Duration::from_secs(5),
    );
    let mut now = started;
    for number in 1..=10u32 {
        let attempt = state.try_start_connect(now).unwrap();
        let delay = state.connect_failed(now, attempt, 1.0);
        let exponent = (number - 1).min(8);
        let expected = Duration::from_millis(100)
            .checked_mul(1u32 << exponent)
            .unwrap()
            .min(Duration::from_millis(250));
        assert_eq!(delay, expected, "failure {number}");
        now += delay;
    }

    let mut state = PoolState::new(
        1,
        Duration::from_millis(100),
        Duration::from_secs(1),
        Duration::from_secs(5),
    );
    let attempt = state.start_connect(started);
    assert_eq!(
        state.connect_failed(started, attempt, 0.5),
        Duration::from_millis(50)
    );
}

#[test]
fn pool_state_short_lived_probes_keep_exponential_backoff() {
    let started = Instant::now();
    let mut state = PoolState::new(
        1,
        Duration::from_secs(1),
        Duration::from_secs(60),
        Duration::from_secs(5),
    );
    let mut now = started;
    for expected in [1, 2, 4, 8, 16, 32, 60, 60] {
        let attempt = state.try_start_connect(now).unwrap();
        assert!(state.connect_succeeded(now, attempt));
        state.idle_ended(now);
        let delay = state.short_idle_failed(now, 1.0);
        assert_eq!(delay, Duration::from_secs(expected));
        now += delay;
    }
    assert_eq!(state.failures(), 8);
}

#[test]
fn pool_state_auth_pause_requires_a_successful_probe() {
    let started = Instant::now();
    let mut state = PoolState::new(
        3,
        Duration::from_millis(100),
        Duration::from_secs(1),
        Duration::from_millis(500),
    );
    state.auth_rejected(started, 401);
    assert_eq!(state.phase(started), PoolPhase::AuthPaused);
    assert_eq!(state.last_auth_code(), Some(401));
    assert_eq!(state.wanted(started), 0);
    assert_eq!(
        state.next_wake(started),
        Some(started + Duration::from_millis(500))
    );
    assert!(state.try_start_connect(started).is_none());

    let resumed = started + Duration::from_millis(100);
    state.auth_ok(resumed);
    assert_eq!(state.phase(resumed), PoolPhase::Probing);
    assert_eq!(state.wanted(resumed), 1);
    let probe = state.try_start_connect(resumed).unwrap();
    assert!(probe.is_probe());
    assert!(state.connect_succeeded(resumed, probe));
    assert_eq!(state.phase(resumed), PoolPhase::Probing);
    assert_eq!(state.failures(), 1);
    assert_eq!(state.idle(), 1);
    assert_eq!(state.wanted(resumed), 0);
    assert_eq!(
        state.next_wake(resumed),
        Some(resumed + Duration::from_secs(5))
    );
    state.idle_ended(resumed + Duration::from_secs(5));
    assert_eq!(state.phase(resumed), PoolPhase::Healthy);
    assert_eq!(state.failures(), 0);
    assert_eq!(state.idle(), 0);
    assert_eq!(state.wanted(resumed), 3);
}

#[test]
fn pool_state_idle_end_is_not_a_failure_and_full_pool_has_no_timer() {
    let started = Instant::now();
    let mut state = PoolState::new(
        1,
        Duration::from_millis(100),
        Duration::from_secs(1),
        Duration::from_secs(5),
    );
    let attempt = state.start_connect(started);
    assert!(state.connect_succeeded(started, attempt));
    assert_eq!(state.wanted(started), 0);
    assert_eq!(state.next_wake(started), None);
    state.idle_ended(started + Duration::from_secs(260));
    assert_eq!(state.failures(), 0);
    assert_eq!(state.wanted(started + Duration::from_secs(260)), 1);
    assert_eq!(
        state.next_wake(started + Duration::from_secs(260)),
        Some(started + Duration::from_secs(260))
    );
}

#[test]
fn pool_state_loss_waits_once_then_refills_with_recovery_gaps() {
    let started = Instant::now();
    let mut state = PoolState::new(
        8,
        Duration::from_millis(100),
        Duration::from_secs(1),
        Duration::from_secs(5),
    );
    let attempts: Vec<_> = (0..8).map(|_| state.start_connect(started)).collect();
    for attempt in attempts {
        assert!(state.connect_succeeded(started, attempt));
    }
    let lost_at = started + Duration::from_secs(5);
    for index in 0..8 {
        let at = lost_at + Duration::from_millis(index * 100);
        state.idle_lost(at, if index == 0 { 0.5 } else { 1.0 });
    }
    assert_eq!(state.idle(), 0);
    assert_eq!(state.failures(), 0);
    assert_eq!(state.wanted(lost_at), 0);
    let wake = lost_at + Duration::from_millis(1500);
    assert_eq!(state.next_wake(lost_at), Some(wake));
    assert_eq!(state.wanted(wake), 1);
    let replacement = state.try_start_connect(wake).unwrap();
    assert!(state.connect_succeeded(wake, replacement));
    assert_eq!(state.idle(), 1);
    assert_eq!(state.wanted(wake), 7);
    assert_eq!(state.connect_gap(0.0), Duration::from_millis(100));
    assert_eq!(state.connect_gap(1.0), Duration::from_millis(500));
    let refill: Vec<_> = (0..7).map(|_| state.start_connect(wake)).collect();
    assert_eq!(refill.len(), 7);
    assert_eq!(state.connecting(), 7);
}

#[test]
fn pool_state_auth_pause_includes_random_jitter() {
    let started = Instant::now();
    let mut base = PoolState::new(
        1,
        Duration::from_millis(100),
        Duration::from_secs(1),
        Duration::from_millis(500),
    );
    base.auth_rejected_with_jitter(started, 401, 0.0);
    assert_eq!(base.auth_pause(), Duration::from_millis(500));
    assert_eq!(
        base.next_wake(started),
        Some(started + Duration::from_millis(500))
    );

    let mut jittered = PoolState::new(
        1,
        Duration::from_millis(100),
        Duration::from_secs(1),
        Duration::from_millis(500),
    );
    jittered.auth_rejected_with_jitter(started, 403, 1.0);
    assert_eq!(jittered.auth_pause(), Duration::from_millis(600));
    assert_eq!(
        jittered.next_wake(started),
        Some(started + Duration::from_millis(600))
    );
    assert_ne!(base.auth_pause(), jittered.auth_pause());
}

struct TestCert {
    ca_file: PathBuf,
    cert_der: Vec<u8>,
    key_der: Vec<u8>,
    _temp: tempfile::TempDir,
}

fn make_cert() -> TestCert {
    let temp = tempfile::tempdir().unwrap();
    let certified =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned(), "localhost".to_owned()])
            .unwrap();
    let ca_file = temp.path().join("ca.pem");
    std::fs::write(&ca_file, certified.cert.pem()).unwrap();
    TestCert {
        ca_file,
        cert_der: certified.cert.der().to_vec(),
        key_der: certified.signing_key.serialize_der(),
        _temp: temp,
    }
}

fn make_config(cert: &TestCert, port: u16) -> Config {
    Config {
        hub: HubUrl {
            https: true,
            host: "127.0.0.1".to_owned(),
            port,
            base: String::new(),
        },
        token: Secret::from("pool-test-token"),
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
        allowlist_cache: None,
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
        landlock: LandlockMode::Auto,
        allow_root: false,
        child_memory_limit_mb: 512,
        daily_limit_gb: 0.0,
        monthly_limit_gb: 0.0,
        active_hours: String::new(),
        tz: String::new(),
        access_log: true,
    }
}

#[allow(deprecated)]
fn server_config(cert: &TestCert) -> Arc<rustls::ServerConfig> {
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
    connections: AtomicUsize,
    next_id: AtomicU64,
    sockets: Mutex<HashMap<u64, Arc<TcpStream>>>,
    stop: AtomicBool,
}

struct MockHub {
    port: u16,
    shared: Arc<ServerShared>,
    listener_thread: Option<JoinHandle<()>>,
}

impl MockHub {
    fn start(cert: &TestCert, mode: u8) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0u16)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let shared = Arc::new(ServerShared {
            mode: AtomicU8::new(mode),
            connections: AtomicUsize::new(0),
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

    fn set_mode(&self, mode: u8) {
        self.shared.mode.store(mode, Ordering::Release);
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

    fn connections(&self) -> usize {
        self.shared.connections.load(Ordering::Acquire)
    }

    fn active_sockets(&self) -> usize {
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
    shared.connections.fetch_add(1, Ordering::AcqRel);
    let mode = shared.mode.load(Ordering::Acquire);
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
        let _ = tls.flush();
        if mode == MODE_CLOSE {
            let _ = raw.shutdown(std::net::Shutdown::Both);
            lock(&shared.sockets).remove(&id);
            return;
        }
        drain(&mut tls);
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

fn drain(stream: &mut impl Read) {
    let mut buffer = [0u8; 1024];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

struct RunningPool {
    handle: PoolHandle,
    stop: Stop,
}

impl Drop for RunningPool {
    fn drop(&mut self) {
        self.stop.request();
        self.handle.notify();
    }
}

fn start_pool(config: Config, blocked: BoolCallback, handler: TunnelHandler) -> RunningPool {
    let tls = TlsSetup::new(&config).unwrap();
    let stop = Stop::new();
    let ctx = SupervisorCtx::new(
        Arc::new(config),
        tls,
        stop.clone(),
        Arc::new(|| true),
        blocked,
        handler,
    );
    let handle = Supervisor::run(ctx);
    RunningPool { handle, stop }
}

fn no_handler() -> TunnelHandler {
    Arc::new(|_, _| {})
}

fn never_blocked() -> BoolCallback {
    Arc::new(|| false)
}

fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    predicate()
}

#[test]
fn hub_restart_restores_full_pool_with_short_base() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_HOLD);
    let config = make_config(&cert, hub.port);
    let pool = start_pool(config, never_blocked(), no_handler());
    assert!(wait_until(
        || pool.handle.idle() == 4,
        Duration::from_secs(1)
    ));

    hub.set_mode(MODE_DROP);
    hub.drop_all();
    std::thread::sleep(Duration::from_millis(250));
    hub.set_mode(MODE_HOLD);
    assert!(wait_until(
        || pool.handle.idle() == 4,
        Duration::from_secs(10)
    ));
}

#[test]
fn hub_short_lived_tunnels_back_off_reconnects() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_CLOSE);
    let mut config = make_config(&cert, hub.port);
    config.pool_size = 1;
    config.pool_backoff_base = Duration::from_millis(100);
    config.pool_backoff_max = Duration::from_secs(1);
    let _pool = start_pool(config, never_blocked(), no_handler());
    assert!(wait_until(
        || hub.connections() >= 1,
        Duration::from_secs(5)
    ));
    let initial = hub.connections();
    std::thread::sleep(Duration::from_secs(3));
    let reconnected = hub.connections().saturating_sub(initial);
    assert!(
        reconnected <= 12,
        "short-lived tunnels reconnected {reconnected} times in 3 s"
    );
}

#[test]
fn hub_auth_rejection_leaves_idle_tunnels_open() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_HOLD);
    let mut config = make_config(&cert, hub.port);
    config.pool_size = 1;
    config.auth_revoked_retry = Duration::from_secs(60);
    let pool = start_pool(config, never_blocked(), no_handler());
    assert!(wait_until(
        || pool.handle.idle() == 1 && hub.active_sockets() == 1,
        Duration::from_secs(5)
    ));
    pool.handle.auth_rejected(401);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(pool.handle.idle(), 1);
    assert_eq!(hub.active_sockets(), 1);
}

#[test]
fn hub_active_excludes_connecting_tunnels() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_STALL);
    let mut config = make_config(&cert, hub.port);
    config.pool_size = 1;
    let pool = start_pool(config, never_blocked(), no_handler());
    assert!(wait_until(
        || pool.handle.workers() == 1 && hub.connections() >= 1,
        Duration::from_secs(5)
    ));
    assert_eq!(pool.handle.active(), 0);
}

#[test]
fn hub_wait_stopped_waits_for_supervisor_and_workers() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_COMMAND);
    let mut config = make_config(&cert, hub.port);
    config.pool_size = 1;
    let gate = Arc::new(CommandGate::new());
    let handler: TunnelHandler = {
        let gate = Arc::clone(&gate);
        Arc::new(move |_, _| {
            let mut state = lock(&gate.state);
            state.active += 1;
            state.maximum = state.maximum.max(state.active);
            gate.changed.notify_all();
            while !state.release {
                let (next, _) = gate
                    .changed
                    .wait_timeout(state, Duration::from_secs(5))
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state = next;
            }
            state.active = state.active.saturating_sub(1);
        })
    };
    let pool = start_pool(config, never_blocked(), handler);
    assert!(wait_until(
        || pool.handle.active() == 1,
        Duration::from_secs(5)
    ));
    pool.stop.request();
    pool.handle.notify();
    let stopped_while_active = pool.handle.wait_stopped(Duration::from_millis(100));
    gate.release();
    assert!(!stopped_while_active);
    assert!(pool.handle.wait_stopped(Duration::from_secs(5)));
    assert_eq!(pool.handle.workers(), 0);
}

#[test]
fn hub_auth_rejection_pauses_connects_until_auth_ok() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_AUTH);
    let mut config = make_config(&cert, hub.port);
    config.pool_size = 2;
    config.auth_revoked_retry = Duration::from_secs(60);
    let pool = start_pool(config, never_blocked(), no_handler());
    assert!(wait_until(
        || hub.connections() >= 1,
        Duration::from_secs(5)
    ));
    std::thread::sleep(Duration::from_millis(150));
    let paused_connections = hub.connections();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(hub.connections(), paused_connections);

    hub.set_mode(MODE_HOLD);
    pool.handle.auth_ok();
    assert!(wait_until(
        || pool.handle.idle() == 2,
        Duration::from_secs(10)
    ));
}

#[test]
fn blocked_closes_idle_tunnels_and_opens_none() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_HOLD);
    let config = make_config(&cert, hub.port);
    let blocked_flag = Arc::new(AtomicBool::new(false));
    let blocked: BoolCallback = {
        let flag = Arc::clone(&blocked_flag);
        Arc::new(move || flag.load(Ordering::Acquire))
    };
    let pool = start_pool(config, blocked, no_handler());
    assert!(wait_until(
        || pool.handle.idle() == 4,
        Duration::from_secs(5)
    ));
    assert!(wait_until(
        || hub.active_sockets() == 4,
        Duration::from_secs(5)
    ));

    blocked_flag.store(true, Ordering::Release);
    pool.handle.notify();
    assert!(wait_until(
        || hub.active_sockets() == 0,
        Duration::from_secs(5)
    ));
    let connections = hub.connections();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(hub.connections(), connections);

    blocked_flag.store(false, Ordering::Release);
    pool.handle.notify();
    assert!(wait_until(
        || pool.handle.idle() == 4,
        Duration::from_secs(5)
    ));
}

struct GateState {
    active: usize,
    maximum: usize,
    release: bool,
}

struct CommandGate {
    state: Mutex<GateState>,
    changed: Condvar,
}

impl CommandGate {
    fn new() -> Self {
        Self {
            state: Mutex::new(GateState {
                active: 0,
                maximum: 0,
                release: false,
            }),
            changed: Condvar::new(),
        }
    }

    fn maximum(&self) -> usize {
        lock(&self.state).maximum
    }

    fn active(&self) -> usize {
        lock(&self.state).active
    }

    fn release(&self) {
        let mut state = lock(&self.state);
        state.release = true;
        self.changed.notify_all();
    }
}

#[test]
fn commands_on_every_tunnel_respect_worker_cap() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_COMMAND);
    let mut config = make_config(&cert, hub.port);
    config.pool_size = 4;
    config.max_active_transfers = 2;
    config.max_sub_extractions = 1;
    let gate = Arc::new(CommandGate::new());
    let handler: TunnelHandler = {
        let gate = Arc::clone(&gate);
        Arc::new(move |_, _| {
            let mut state = lock(&gate.state);
            state.active += 1;
            state.maximum = state.maximum.max(state.active);
            gate.changed.notify_all();
            while !state.release {
                let (next, _) = gate
                    .changed
                    .wait_timeout(state, Duration::from_secs(5))
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state = next;
            }
            state.active = state.active.saturating_sub(1);
        })
    };
    let pool = start_pool(config, never_blocked(), handler);
    assert!(wait_until(|| gate.maximum() == 7, Duration::from_secs(5)));
    let handlers = gate.active();
    let active = pool.handle.active();
    let workers = pool.handle.workers();
    let connections = hub.connections();
    std::thread::sleep(Duration::from_millis(500));
    let settled_handlers = gate.active();
    let settled_active = pool.handle.active();
    let settled_workers = pool.handle.workers();
    let settled_connections = hub.connections();
    assert_eq!(settled_handlers, handlers);
    assert_eq!(settled_active, active);
    assert_eq!(settled_workers, workers);
    assert_eq!(settled_connections, connections);
    assert!(handlers <= 7);
    assert!(workers <= 7);
    gate.release();
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
