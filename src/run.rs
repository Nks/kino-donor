use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::app::App;
use crate::catalog::ids::{self, merge};
use crate::catalog::scan::{FilmNumbers, ScanCtx, Scanner, TRIGGER_DISTANCE};
use crate::catalog::state::StateDir;
use crate::config::{Config, is_file_system_root, parse_bool, tmpdir_from_env};
use crate::fsroot::{MediaRoot, Roots};
use crate::health;
use crate::heartbeat::{
    self, BlockedHandler, CountsHandler, HeartbeatCtx, HeartbeatSettings, ObservedHandler,
    PublishHandler, RejectedHandler, RttHandler, SendHandler, SharedHeartbeat, StatusHandler,
    StreamsHandler, TickHandler, WakeHandler,
};
use crate::hub::http::HubClient;
use crate::hub::pool::{BoolCallback, PoolHandle, Supervisor, SupervisorCtx, TunnelHandler};
use crate::hub::tunnel::{TlsSetup, TunnelCloser};
use crate::isolation::{self, Container, Isolation, Level, Line};
use crate::landlock::{self, Enforced, Policy};
use crate::logging;
use crate::media::{probe, sandbox, subs};
use crate::serve;
use crate::shutdown::install_signal_handlers;
use crate::types::{Kind, ProbeOutcome};
use crate::webhook;

pub(crate) const ROOT_REFUSED: &str = "refusing to run as root; set ALLOW_ROOT=1";
const POOL_STOP_TIMEOUT: Duration = Duration::from_secs(8);
const TRANSFER_STOP_GRACE: Duration = Duration::from_secs(1);

pub fn run() -> ExitCode {
    if refuses_root() {
        eprintln!("{ROOT_REFUSED}");
        return ExitCode::from(1);
    }
    let (config, warnings) = match Config::from_env() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("Configuration error: {error}");
            return ExitCode::from(2);
        }
    };
    sandbox::hide_from_children();
    logging::init(&config);
    for warning in warnings {
        log::warn!("{warning}");
    }
    let tls = match TlsSetup::new(&config) {
        Ok(tls) => tls,
        Err(_) => {
            eprintln!("startup: could not initialize hub TLS");
            return ExitCode::from(1);
        }
    };
    let webhook = match config.webhook.as_ref().map(|hook| webhook::open(hook.port)) {
        None => None,
        Some(Ok(listener)) => Some(listener),
        Some(Err(error)) => {
            eprintln!("startup: could not open the port of WEBHOOK_PORT: {error}");
            return ExitCode::from(1);
        }
    };
    let container = config.paranoid_mode.then(Container::read);
    let enforced = match enforce(&config) {
        Ok(enforced) => enforced,
        Err(error) => {
            eprintln!("startup: could not enforce landlock: {error}");
            return ExitCode::from(1);
        }
    };
    log::info!("{enforced}");
    let app = match App::new(Arc::new(config)) {
        Ok(app) => Arc::new(app),
        Err(error) => {
            eprintln!("startup: could not open application state: {error}");
            return ExitCode::from(1);
        }
    };
    let client =
        Arc::new(HubClient::new(app.cfg.as_ref(), &tls).interrupted_by(upload_interrupted(&app)));
    let started_at = unix_now();
    let _status_file = StatusFile {
        dir: &app.cfg.tmpdir,
        started_at,
    };
    subs::sweep_leftovers(&app.cfg.tmpdir);
    if install_signal_handlers(&app.stop).is_err() {
        app.stop.request();
        let _ = app.usage.flush();
        eprintln!("startup: could not install signal handlers");
        return ExitCode::from(1);
    }

    let active_tunnels = Arc::new(ActiveTunnels::new());
    let exposed = Arc::new(AtomicBool::new(false));
    if let Some(container) = container
        && let Err(code) = start_isolation(&container, &enforced, &app, &active_tunnels, &exposed)
    {
        return code;
    }

    log::info!("{}", start_line(app.as_ref()));

    let shared_heartbeat = Arc::new(SharedHeartbeat::new());
    let wake_signal = Arc::new(WakeSignal::new());
    let pool_slot: Arc<Mutex<Option<PoolHandle>>> = Arc::new(Mutex::new(None));
    let scanned = scanned_callback(&shared_heartbeat, &wake_signal, &pool_slot);
    let ids_config = Arc::clone(&app.cfg);
    let media_ids = Arc::new(PassCache::new(move || MediaServerIds::load(&ids_config)));
    let scanner = Arc::new(make_scanner(&app, &shared_heartbeat, &scanned, &media_ids));
    let webhook_scanner = Arc::clone(&scanner);
    let _scanner_thread = match thread::Builder::new()
        .name("catalog-scanner".to_owned())
        .spawn(move || scanner.run())
    {
        Ok(handle) => handle,
        Err(error) => {
            log::warn!("cannot start catalog scanner: {error}");
            app.stop.request();
            let _ = app.usage.flush();
            return ExitCode::from(1);
        }
    };

    if let Some(listener) = webhook {
        start_webhook(listener, &app, webhook_scanner);
    }

    let can_serve_app = Arc::clone(&app);
    let can_serve: BoolCallback = Arc::new(move || can_serve_app.index.is_ready());
    let blocked_app = Arc::clone(&app);
    let blocked_active = Arc::clone(&active_tunnels);
    let blocked: BoolCallback = Arc::new(move || {
        blocked_app.usage.tick();
        let blocked = blocked_app.usage.is_blocked();
        if blocked {
            blocked_active.close_all();
        }
        blocked
    });
    let handler_app = Arc::clone(&app);
    let handler_active = Arc::clone(&active_tunnels);
    let handle: TunnelHandler = Arc::new(move |tunnel, line, judge| {
        let id = handler_active.register(tunnel.closer());
        let result = serve::handle_line(handler_app.as_ref(), tunnel, line, judge);
        handler_active.unregister(id);
        let _ = result;
    });
    let pool = Supervisor::run(SupervisorCtx::new(
        Arc::clone(&app.cfg),
        tls,
        app.stop.clone(),
        can_serve,
        blocked,
        handle,
    ));
    *lock(&pool_slot) = Some(pool.clone());
    pool.notify();

    let heartbeat_shared = HeartbeatShared {
        app: Arc::clone(&app),
        client,
        state: app.state.clone(),
        pool: pool.clone(),
        index: app.index.clone(),
        throughput: app.throughput.clone(),
        shared: Arc::clone(&shared_heartbeat),
        wake: Arc::clone(&wake_signal),
        tmpdir: app.cfg.tmpdir.clone(),
        settings: heartbeat_settings(app.cfg.as_ref()),
        started_at,
    };
    let beat_shared = heartbeat_shared.clone();
    let beat_handlers = HeartbeatHandlers::new(&beat_shared);
    let _beats_thread = match thread::Builder::new()
        .name("heartbeat-beats".to_owned())
        .spawn(move || heartbeat::beats(beat_handlers.ctx(&beat_shared)))
    {
        Ok(handle) => handle,
        Err(error) => {
            log::warn!("cannot start heartbeat thread: {error}");
            finish_shutdown(app.as_ref(), &pool, &active_tunnels);
            return ExitCode::from(1);
        }
    };

    let housekeeping_handlers = HeartbeatHandlers::new(&heartbeat_shared);
    heartbeat::housekeeping(housekeeping_handlers.ctx(&heartbeat_shared));
    if finish_shutdown(app.as_ref(), &pool, &active_tunnels) {
        log::info!("Donor agent stopped cleanly");
    }
    ExitCode::from(u8::from(exposed.load(Ordering::SeqCst)))
}

fn start_isolation(
    container: &Container,
    enforced: &Enforced,
    app: &Arc<App>,
    active: &Arc<ActiveTunnels>,
    exposed: &Arc<AtomicBool>,
) -> Result<(), ExitCode> {
    let mut isolation = Isolation::new(&app.cfg);
    let mut lines = container.check(&app.cfg, Some(enforced));
    let wait = if isolation::failed(&lines) {
        Duration::ZERO
    } else {
        isolation::VPN_START_WAIT
    };
    lines.extend(isolation.check_when_the_vpn_is_up(&app.stop, wait, &|| is_online(app)));
    if app.stop.is_set() {
        return Err(ExitCode::SUCCESS);
    }
    log_isolation(&lines);
    if isolation::failed(&lines) {
        return Err(ExitCode::from(1));
    }
    let (app, active, exposed) = (Arc::clone(app), Arc::clone(active), Arc::clone(exposed));
    thread::Builder::new()
        .name("isolation".to_owned())
        .spawn(move || watch_isolation(isolation, lines, &app, &active, &exposed))
        .map(drop)
        .map_err(|error| {
            log::error!("cannot start the isolation check: {error}");
            ExitCode::from(1)
        })
}

fn start_webhook(listener: TcpListener, app: &Arc<App>, scanner: Arc<Scanner>) {
    let app = Arc::clone(app);
    let served = thread::Builder::new()
        .name("webhook".to_owned())
        .spawn(move || {
            if let Some(hook) = &app.cfg.webhook {
                log::info!("Webhook calls are accepted on port {}", hook.port);
                webhook::serve(&listener, &hook.token, || scanner.look_soon());
            }
        });
    if let Err(error) = served {
        log::warn!("cannot start the webhook thread: {error}");
    }
}

fn is_online(app: &App) -> bool {
    app.usage.tick();
    !app.usage.is_blocked()
}

fn log_isolation(lines: &[Line]) {
    for line in lines {
        match line.level {
            Level::Ok => log::debug!("isolation: {line}"),
            Level::Warning => log::warn!("isolation: {line}"),
            Level::Fail => log::error!("isolation: {line}"),
        }
    }
    if isolation::failed(lines) {
        log::error!("Isolation check failed: the agent goes offline");
    } else {
        log::info!("Isolation check passed");
    }
}

fn watch_isolation(
    mut isolation: Isolation,
    mut before: Vec<Line>,
    app: &App,
    active: &ActiveTunnels,
    exposed: &AtomicBool,
) {
    while !app.stop.wait(isolation::CHECK_INTERVAL) {
        let lines = isolation.check(is_online(app));
        if isolation::failed(&lines) {
            exposed.store(true, Ordering::SeqCst);
            app.stop.request();
            active.close_all();
            log_isolation(&lines);
        } else {
            for line in new_warnings(&before, &lines) {
                log::warn!("isolation: {line}");
            }
        }
        before = lines;
    }
}

fn new_warnings<'a>(before: &'a [Line], now: &'a [Line]) -> impl Iterator<Item = &'a Line> {
    now.iter()
        .filter(|line| line.level == Level::Warning && !before.contains(line))
}

pub fn healthcheck() -> ExitCode {
    let status = match tmpdir_from_env().map(|directory| health::read(&directory)) {
        Ok(Ok(status)) => status,
        _ => {
            println!("healthcheck: unavailable");
            return ExitCode::from(1);
        }
    };
    match health::verdict(&status, unix_now()) {
        Ok(()) => {
            println!("healthcheck: ok");
            ExitCode::SUCCESS
        }
        Err(reason) => {
            println!("healthcheck: {reason}");
            ExitCode::from(1)
        }
    }
}

pub(crate) fn refuses_root() -> bool {
    rustix::process::geteuid().is_root() && !allow_root(std::env::var_os("ALLOW_ROOT"))
}

fn allow_root(value: Option<OsString>) -> bool {
    value
        .as_deref()
        .and_then(|value| value.to_str())
        .and_then(parse_bool)
        .unwrap_or(false)
}

fn upload_interrupted(app: &Arc<App>) -> BoolCallback {
    let app = Arc::clone(app);
    Arc::new(move || app.stop.is_set() || app.usage.is_blocked())
}

fn start_line(app: &App) -> String {
    let config = app.cfg.as_ref();
    format!(
        "Starting Vas3k.Kino donor agent {} -> {}{} (pool={}, limit={:.1} Mbps [{}], max_transfers={}, rescan={}s, mtime={}s)",
        env!("CARGO_PKG_VERSION"),
        config.hub.host,
        config
            .hub_relay
            .as_ref()
            .map_or_else(String::new, |relay| format!(" through the relay {relay}")),
        config.pool_size,
        config.pledged_mbps,
        if app.limiter.enabled() { "ON" } else { "OFF" },
        config.max_active_transfers,
        config.rescan_interval.as_secs(),
        config.mtime_check_interval.as_secs(),
    )
}

fn scanned_callback(
    shared_heartbeat: &Arc<SharedHeartbeat>,
    wake_signal: &Arc<WakeSignal>,
    pool_slot: &Arc<Mutex<Option<PoolHandle>>>,
) -> Arc<TickHandler> {
    let shared = Arc::clone(shared_heartbeat);
    let wake = Arc::clone(wake_signal);
    let pool_slot = Arc::clone(pool_slot);
    Arc::new(move || {
        shared.finish_scan();
        wake.notify();
        let pool = lock(&pool_slot).clone();
        if let Some(pool) = pool {
            pool.notify();
        }
    })
}

fn make_scanner(
    app: &Arc<App>,
    shared_heartbeat: &Arc<SharedHeartbeat>,
    scanned: &Arc<TickHandler>,
    media_ids: &Arc<PassCache<MediaServerIds>>,
) -> Scanner {
    let config = Arc::clone(&app.cfg);
    let probe_config = Arc::clone(&app.cfg);
    let probe_stop = app.stop.clone();
    let ids = provider_ids(Arc::clone(media_ids));
    let begin_ids = Arc::clone(media_ids);
    let ended_ids = Arc::clone(media_ids);
    let roots = Roots::open(app.cfg.as_ref());
    let published = Arc::clone(scanned);
    let shared = Arc::clone(shared_heartbeat);
    let scanned = Arc::clone(scanned);
    let transfers = app.transfers.clone();
    Scanner::new(ScanCtx {
        config,
        roots,
        index: app.index.clone(),
        state: app.state.clone(),
        stop: app.stop.clone(),
        probe: Box::new(move |file: File| -> ProbeOutcome {
            probe::probe(probe_config.as_ref(), &probe_stop, file)
        }),
        begin_pass: Box::new(move || begin_ids.clear()),
        provider_ids: Box::new(ids),
        transfers_in_use: Box::new(move || transfers.in_use()),
        on_published: Box::new(move || published()),
        end_pass: Box::new(move |completed| {
            ended_ids.clear();
            if completed && shared.scanning() {
                scanned();
            }
        }),
        trigger_distance: TRIGGER_DISTANCE,
    })
}

struct MediaServerIds {
    databases: Vec<(&'static str, Option<merge::ProviderIndex>)>,
}

impl MediaServerIds {
    #[cfg(feature = "media-dbs")]
    fn load(config: &Config) -> Self {
        let jellyfin = config.jellyfin_db.as_deref();
        let plex = config.plex_db.as_deref();
        let databases = [
            jellyfin.map(|path| ("JELLYFIN_DB", ids::jellyfin::load(path))),
            plex.map(|path| ("PLEX_DB", ids::plex::load(path))),
        ];
        Self {
            databases: databases.into_iter().flatten().collect(),
        }
    }

    #[cfg(not(feature = "media-dbs"))]
    fn load(_config: &Config) -> Self {
        Self {
            databases: Vec::new(),
        }
    }
}

struct PassCache<T> {
    load: Box<dyn Fn() -> T + Send + Sync>,
    loaded: Mutex<Option<Arc<T>>>,
}

impl<T> PassCache<T> {
    fn new(load: impl Fn() -> T + Send + Sync + 'static) -> Self {
        Self {
            load: Box::new(load),
            loaded: Mutex::new(None),
        }
    }

    fn get(&self) -> Arc<T> {
        let mut loaded = lock(&self.loaded);
        Arc::clone(loaded.get_or_insert_with(|| Arc::new((self.load)())))
    }

    fn clear(&self) {
        *lock(&self.loaded) = None;
    }
}

fn provider_ids(
    media_ids: Arc<PassCache<MediaServerIds>>,
) -> impl Fn(&MediaRoot, &str, u64) -> FilmNumbers + Send + Sync + 'static {
    move |root, rel, size| {
        let loaded = media_ids.get();
        let mut sources = vec![ids::nfo::for_video(root, rel)];
        let mut unread_databases = Vec::new();
        for (name, index) in &loaded.databases {
            match index {
                Some(index) => sources.extend(index.lookup_in_root(root.path(), rel, size)),
                None => unread_databases.push(*name),
            }
        }
        FilmNumbers {
            ids: merge::merge(&sources),
            unread_databases,
        }
    }
}

fn heartbeat_settings(config: &Config) -> HeartbeatSettings {
    HeartbeatSettings {
        pledged_mbps: config.pledged_mbps,
        rate_limit_enabled: config.rate_limit_enabled,
        heartbeat_interval: config.heartbeat_interval,
        catalog_refresh_interval: config.catalog_refresh_interval,
        paused_catalog_retry: config.paused_catalog_retry,
        usage_tick_interval: Duration::from_secs(5),
        status_interval: Duration::from_secs(30),
        min_heartbeat_gap: Duration::from_secs(1),
    }
}

#[derive(Clone)]
struct HeartbeatShared {
    app: Arc<App>,
    client: Arc<HubClient>,
    state: StateDir,
    pool: PoolHandle,
    index: crate::catalog::index::SharedIndex,
    throughput: crate::serve::ratelimit::Throughput,
    shared: Arc<SharedHeartbeat>,
    wake: Arc<WakeSignal>,
    tmpdir: PathBuf,
    settings: HeartbeatSettings,
    started_at: u64,
}

struct HeartbeatHandlers {
    send: Arc<SendHandler>,
    rtt: Arc<RttHandler>,
    publish: Arc<PublishHandler>,
    usage_blocked: Arc<BlockedHandler>,
    usage_tick: Arc<TickHandler>,
    active_streams: Arc<StreamsHandler>,
    counts: Arc<CountsHandler>,
    observed_mbps: Arc<ObservedHandler>,
    auth_ok: Arc<TickHandler>,
    auth_rejected: Arc<RejectedHandler>,
    wake: Arc<WakeHandler>,
    status_writer: Arc<StatusHandler>,
}

impl HeartbeatHandlers {
    fn new(shared: &HeartbeatShared) -> Self {
        let client = Arc::clone(&shared.client);
        let send: Arc<SendHandler> =
            Arc::new(move |heartbeat, publish| client.heartbeat(heartbeat, publish));
        let client = Arc::clone(&shared.client);
        let rtt: Arc<RttHandler> = Arc::new(move || client.rtt_ms());
        let state = shared.state.clone();
        let publish: Arc<PublishHandler> = Arc::new(move || state.publish());
        let app = Arc::clone(&shared.app);
        let usage_blocked: Arc<BlockedHandler> = Arc::new(move || {
            app.usage.tick();
            app.usage.reasons()
        });
        let app = Arc::clone(&shared.app);
        let usage_tick: Arc<TickHandler> = Arc::new(move || {
            app.usage.tick();
            sandbox::has_stuck_children();
        });
        let pool = shared.pool.clone();
        let active_streams: Arc<StreamsHandler> = Arc::new(move || pool.active());
        let index = shared.index.clone();
        let counts: Arc<CountsHandler> = Arc::new(move || {
            let index = index.load();
            (index.count(Kind::Movies), index.count(Kind::Tv))
        });
        let throughput = shared.throughput.clone();
        let observed_mbps: Arc<ObservedHandler> = Arc::new(move || throughput.observed_mbps());
        let pool = shared.pool.clone();
        let auth_ok: Arc<TickHandler> = Arc::new(move || pool.auth_ok());
        let pool = shared.pool.clone();
        let auth_rejected: Arc<RejectedHandler> = Arc::new(move |code| pool.auth_rejected(code));
        let wake = Arc::clone(&shared.wake);
        let wake_handler: Arc<WakeHandler> = Arc::new(move |duration| wake.wait(duration));
        let tmpdir = shared.tmpdir.clone();
        let status_writer: Arc<StatusHandler> = Arc::new(move |status| {
            if let Err(error) = health::write(&tmpdir, status) {
                log::warn!("could not write health status: {error}");
            }
        });
        Self {
            send,
            rtt,
            publish,
            usage_blocked,
            usage_tick,
            active_streams,
            counts,
            observed_mbps,
            auth_ok,
            auth_rejected,
            wake: wake_handler,
            status_writer,
        }
    }

    fn ctx<'a>(&'a self, shared: &'a HeartbeatShared) -> HeartbeatCtx<'a> {
        HeartbeatCtx {
            send: self.send.as_ref(),
            rtt: self.rtt.as_ref(),
            publish: self.publish.as_ref(),
            usage_blocked: self.usage_blocked.as_ref(),
            usage_tick: self.usage_tick.as_ref(),
            active_streams: self.active_streams.as_ref(),
            counts: self.counts.as_ref(),
            observed_mbps: self.observed_mbps.as_ref(),
            auth_ok: self.auth_ok.as_ref(),
            auth_rejected: self.auth_rejected.as_ref(),
            stop: &shared.app.as_ref().stop,
            wake: self.wake.as_ref(),
            status_writer: self.status_writer.as_ref(),
            random: &heartbeat::random_fraction,
            shared: shared.shared.as_ref(),
            settings: shared.settings,
            started_at: shared.started_at,
        }
    }
}

fn finish_shutdown(app: &App, pool: &PoolHandle, active: &ActiveTunnels) -> bool {
    app.stop.request();
    let stopped = pool.wait_stopped(TRANSFER_STOP_GRACE) || {
        active.close_all();
        pool.wait_stopped(POOL_STOP_TIMEOUT.saturating_sub(TRANSFER_STOP_GRACE))
    };
    if !stopped {
        log::warn!("hub pool did not stop within 8 seconds");
    }
    let flushed = app.usage.flush();
    if let Err(error) = &flushed {
        log::warn!("could not flush usage counters: {error}");
    }
    stopped && flushed.is_ok()
}

pub(crate) fn enforce(config: &Config) -> io::Result<Enforced> {
    if !refuses_root() {
        for folder in [&config.state_dir, &config.tmpdir] {
            let _ = std::fs::create_dir_all(folder);
        }
    }
    let (policy, closed) = policy(config);
    let enforced = landlock::enforce(&policy, config.landlock)?;
    for warning in closed_warnings(&enforced, closed) {
        log::warn!("{warning}");
    }
    Ok(enforced)
}

fn closed_warnings(enforced: &Enforced, closed: Vec<String>) -> Vec<String> {
    if enforced.files_enforced {
        closed
    } else {
        Vec::new()
    }
}

fn policy(config: &Config) -> (Policy, Vec<String>) {
    let mut read = Vec::new();
    let mut closed = Vec::new();
    for (name, path) in [
        ("MOVIES_DIR", &config.movies_dir),
        ("TV_DIR", &config.tv_dir),
    ] {
        match media_path(path) {
            Some(path) => push_path(&mut read, path),
            None => closed.push(format!(
                "{name} {} must exist when the agent starts; it stays closed until a restart",
                path.display()
            )),
        }
    }
    for path in config
        .plex_db
        .iter()
        .chain(config.jellyfin_db.iter())
        .chain(config.probe_cache.iter())
    {
        let folder = parent_path(path);
        if is_file_system_root(&folder) {
            push_path(&mut read, path.clone());
        } else {
            push_path(&mut read, folder);
        }
    }
    push_path(&mut read, PathBuf::from("/etc/resolv.conf"));
    push_path(&mut read, PathBuf::from("/etc/hosts"));
    if let Some(path) = config.hub_ca_file.as_ref() {
        push_path(&mut read, path.clone());
    }
    let mut write = Vec::new();
    push_path(&mut write, config.state_dir.clone());
    push_path(&mut write, config.tmpdir.clone());
    let relay_port = config.hub_relay.as_ref().map(|relay| relay.port);
    let mut connect_ports = vec![relay_port.unwrap_or(config.hub.port)];
    if !connect_ports.contains(&53) {
        connect_ports.push(53);
    }
    if config.hub_ca_file.is_none() && relay_port.is_none() && !connect_ports.contains(&443) {
        connect_ports.push(443);
    }
    let mut policy = Policy {
        read,
        execute: vec![
            config.ffmpeg_path.clone(),
            config.ffprobe_path.clone(),
            PathBuf::from("/proc/self/exe"),
        ],
        write,
        write_files: vec![PathBuf::from("/proc"), PathBuf::from("/dev/null")],
        connect_ports,
    };
    for paths in [
        &mut policy.read,
        &mut policy.execute,
        &mut policy.write,
        &mut policy.write_files,
    ] {
        paths.retain(|path| {
            let is_root = is_file_system_root(path);
            if is_root {
                closed.push(format!(
                    "{} is the root folder / and stays closed",
                    path.display()
                ));
            }
            !is_root
        });
    }
    (policy, closed)
}

fn media_path(path: &Path) -> Option<PathBuf> {
    let folder = if path.exists() {
        path.to_path_buf()
    } else {
        parent_path(path)
    };
    (!is_file_system_root(&folder)).then_some(folder)
}

fn parent_path(path: &Path) -> PathBuf {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| path.to_path_buf())
}

fn push_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

struct ActiveTunnels {
    next_id: AtomicU64,
    closers: Mutex<HashMap<u64, TunnelCloser>>,
}

impl ActiveTunnels {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(0),
            closers: Mutex::new(HashMap::new()),
        }
    }

    fn register(&self, closer: TunnelCloser) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let _ = lock(&self.closers).insert(id, closer);
        id
    }

    fn unregister(&self, id: u64) {
        let _ = lock(&self.closers).remove(&id);
    }

    fn close_all(&self) {
        let closers = lock(&self.closers).values().cloned().collect::<Vec<_>>();
        for closer in closers {
            closer.close();
        }
    }
}

struct StatusFile<'a> {
    dir: &'a Path,
    started_at: u64,
}

impl Drop for StatusFile<'_> {
    fn drop(&mut self) {
        if health::read(self.dir).is_ok_and(|status| status.started_at == self.started_at) {
            let _ = std::fs::remove_file(self.dir.join(health::STATUS_FILE));
        }
    }
}

struct WakeSignal {
    signaled: Mutex<bool>,
    changed: Condvar,
}

impl WakeSignal {
    fn new() -> Self {
        Self {
            signaled: Mutex::new(false),
            changed: Condvar::new(),
        }
    }

    fn notify(&self) {
        let mut signaled = lock(&self.signaled);
        *signaled = true;
        self.changed.notify_all();
    }

    fn wait(&self, duration: Duration) -> bool {
        let started = Instant::now();
        let mut signaled = lock(&self.signaled);
        loop {
            if *signaled {
                *signaled = false;
                return true;
            }
            let elapsed = started.elapsed();
            if elapsed >= duration {
                return false;
            }
            let remaining = duration.saturating_sub(elapsed);
            match self.changed.wait_timeout(signaled, remaining) {
                Ok((next, result)) => {
                    signaled = next;
                    if result.timed_out() {
                        return false;
                    }
                }
                Err(poisoned) => {
                    let (next, result) = poisoned.into_inner();
                    signaled = next;
                    if result.timed_out() {
                        return false;
                    }
                }
            }
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    #[cfg(feature = "media-dbs")]
    use std::sync::atomic::AtomicBool;

    use super::*;
    use crate::landlock::LandlockMode;

    fn connect_ports(hub_url: &str, ca_file: Option<&str>, relay: Option<&str>) -> Vec<u16> {
        let (config, _) = Config::from_lookup(&|name| match name {
            "HUB_URL" => Some(hub_url.into()),
            "HUB_RELAY" => relay.map(Into::into),
            "DONOR_TOKEN" => Some("test-token".into()),
            "HUB_CA_FILE" => ca_file.map(Into::into),
            _ => None,
        })
        .unwrap();
        policy(&config).0.connect_ports
    }

    #[test]
    fn allow_root_reads_the_same_words_as_the_configuration() {
        for value in ["1", "true", "YES", " on "] {
            assert!(allow_root(Some(value.into())), "{value}");
        }
        for value in ["0", "false", "no", "off", "", "maybe"] {
            assert!(!allow_root(Some(value.into())), "{value}");
        }
        assert!(!allow_root(None));
    }

    #[test]
    fn only_a_warning_that_the_check_before_did_not_have_is_new() {
        let line = |level, text: &str| Line {
            level,
            text: text.to_owned(),
        };
        let start = [
            line(Level::Warning, "a database"),
            line(Level::Ok, "no route past the VPN"),
        ];
        let next = [
            line(Level::Ok, "the Docker host does not answer"),
            line(Level::Warning, "a route past the VPN"),
        ];
        let texts = |before: &[Line], now: &[Line]| {
            new_warnings(before, now)
                .map(|line| line.text.clone())
                .collect::<Vec<_>>()
        };
        assert!(texts(&start, &start).is_empty());
        assert_eq!(texts(&start, &next), ["a route past the VPN"]);
        assert!(texts(&next, &next).is_empty());
        assert!(texts(&next, &start[1..]).is_empty());
    }

    #[test]
    fn a_stop_or_a_pause_interrupts_the_catalog_upload() {
        let app = || {
            let temp = tempfile::tempdir().unwrap();
            let state = temp.path().join("state");
            let (config, _) = Config::from_lookup(&|name| match name {
                "DONOR_TOKEN" => Some("test-token".into()),
                "STATE_DIR" => Some(state.clone().into_os_string()),
                _ => None,
            })
            .unwrap();
            (Arc::new(App::new(config).unwrap()), state, temp)
        };
        let (stopped, _, _temp) = app();
        let interrupted = upload_interrupted(&stopped);
        assert!(!interrupted());
        stopped.stop.request();
        assert!(interrupted());
        let (paused, state, _temp) = app();
        let interrupted = upload_interrupted(&paused);
        assert!(!interrupted());
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("paused"), b"").unwrap();
        paused.usage.tick();
        assert!(interrupted());
    }

    #[test]
    fn policy_never_allows_the_whole_file_system() {
        let temp = tempfile::tempdir().unwrap();
        let link = temp.path().join("link");
        std::os::unix::fs::symlink("/", &link).unwrap();
        let linked = link.join("kino-missing-tv");
        let nested = temp.path().join("missing-movies");
        let read = |movies: &str, tv: &str, database: &str| {
            let (config, _) = Config::from_lookup(&|name| match name {
                "DONOR_TOKEN" => Some("test-token".into()),
                "MOVIES_DIR" => Some(movies.into()),
                "TV_DIR" => Some(tv.into()),
                "PLEX_DB" => Some(database.into()),
                _ => None,
            })
            .unwrap();
            let (policy, closed) = policy(&config);
            (policy.read, closed)
        };
        let (allowed, closed) = read(
            "/kino-missing-movies",
            linked.to_str().unwrap(),
            "/kino-plex.db",
        );
        assert_eq!(
            allowed,
            ["/kino-plex.db", "/etc/resolv.conf", "/etc/hosts"].map(PathBuf::from)
        );
        assert_eq!(closed.len(), 2);
        assert!(closed[0].starts_with("MOVIES_DIR /kino-missing-movies must exist when"));
        assert!(closed[1].starts_with("TV_DIR "));
        let mut enforced = landlock::enforce(&Policy::default(), LandlockMode::Off).unwrap();
        assert!(closed_warnings(&enforced, closed.clone()).is_empty());
        enforced.files_enforced = true;
        assert_eq!(closed_warnings(&enforced, closed.clone()), closed);
        assert_eq!(media_path(Path::new("/")), None);
        assert_eq!(media_path(&link), None);

        let (allowed, closed) = read(nested.to_str().unwrap(), temp.path().to_str().unwrap(), "");
        assert!(closed.is_empty());
        assert_eq!(
            allowed,
            [
                temp.path().to_path_buf(),
                PathBuf::from("/etc/resolv.conf"),
                PathBuf::from("/etc/hosts")
            ]
        );
    }

    #[test]
    fn policy_drops_the_root_folder_from_every_list() {
        let temp = tempfile::tempdir().unwrap();
        let link = temp.path().join("link");
        std::os::unix::fs::symlink("/", &link).unwrap();
        let (mut config, _) =
            Config::from_lookup(&|name| (name == "DONOR_TOKEN").then(|| "test-token".into()))
                .unwrap();
        config.movies_dir = temp.path().to_path_buf();
        config.tv_dir = temp.path().to_path_buf();
        config.plex_db = Some("/".into());
        config.jellyfin_db = Some(link.join("jellyfin.db"));
        config.probe_cache = Some("/probe.json".into());
        config.hub_ca_file = Some("/tmp/..".into());
        config.ffmpeg_path = "/".into();
        config.ffprobe_path = link.clone();
        config.state_dir = "/".into();
        config.tmpdir = link.clone();
        let (policy, closed) = policy(&config);
        assert_eq!(
            policy.read,
            [
                temp.path().to_path_buf(),
                link.join("jellyfin.db"),
                PathBuf::from("/probe.json"),
                PathBuf::from("/etc/resolv.conf"),
                PathBuf::from("/etc/hosts")
            ]
        );
        assert_eq!(policy.execute, [PathBuf::from("/proc/self/exe")]);
        assert!(policy.write.is_empty());
        assert_eq!(
            policy.write_files,
            ["/proc", "/dev/null"].map(PathBuf::from)
        );
        let link = link.to_str().unwrap();
        assert_eq!(
            closed,
            ["/", "/tmp/..", "/", link, "/", link]
                .map(|path| format!("{path} is the root folder / and stays closed"))
        );
    }

    #[test]
    fn pass_cache_loads_once_per_pass_and_frees_its_memory() {
        let loads = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&loads);
        let cache = PassCache::new(move || counted.fetch_add(1, Ordering::SeqCst));
        assert_eq!((*cache.get(), *cache.get()), (0, 0));
        cache.clear();
        let second = Arc::downgrade(&cache.get());
        assert_eq!(second.upgrade().as_deref(), Some(&1));
        cache.clear();
        assert!(second.upgrade().is_none());
        assert_eq!(*cache.get(), 2);
        assert_eq!(loads.load(Ordering::SeqCst), 3);
    }

    #[cfg(feature = "media-dbs")]
    #[test]
    fn a_database_locked_only_while_it_is_loaded_takes_no_number_away() {
        let temp = tempfile::tempdir().unwrap();
        let path = |name: &str| temp.path().join(name);
        for folder in ["movies", "tv", "state"] {
            std::fs::create_dir(path(folder)).unwrap();
        }
        let film = File::create(path("movies/film.mkv")).unwrap();
        film.set_len(1_048_577).unwrap();
        let database = path("jellyfin.db");
        let server = rusqlite::Connection::open(&database).unwrap();
        server
            .execute_batch(
                "CREATE TABLE BaseItemProviders (ItemId TEXT, ProviderId TEXT, ProviderValue TEXT);
                 CREATE TABLE BaseItems (Id TEXT, Type TEXT, Path TEXT, SeriesId TEXT, Size INTEGER, IsVirtualItem INTEGER);
                 INSERT INTO BaseItems VALUES ('film', 'MediaBrowser.Controller.Entities.Movies.Movie', '/movies/film.mkv', NULL, 1048577, 0);
                 INSERT INTO BaseItemProviders VALUES ('film', 'Imdb', 'tt0000001');",
            )
            .unwrap();
        let (config, _) = Config::from_lookup(&|name| match name {
            "DONOR_TOKEN" => Some("test-token".into()),
            "MOVIES_DIR" => Some(path("movies").into()),
            "TV_DIR" => Some(path("tv").into()),
            "STATE_DIR" => Some(path("state").into()),
            "TMPDIR" => Some(path("tmp").into()),
            "FFPROBE_PATH" => Some("/bin/false".into()),
            "JELLYFIN_DB" => Some(database.clone().into()),
            _ => None,
        })
        .unwrap();
        let app = Arc::new(App::new(Arc::new(config)).unwrap());
        let locked = Arc::new(AtomicBool::new(false));
        let (load_config, lock_now) = (Arc::clone(&app.cfg), Arc::clone(&locked));
        let media_ids = Arc::new(PassCache::new(move || {
            let lock_now = lock_now.load(Ordering::SeqCst);
            let server = rusqlite::Connection::open(&database).unwrap();
            if lock_now {
                server.execute_batch("BEGIN EXCLUSIVE").unwrap();
            }
            let loaded = MediaServerIds::load(&load_config);
            if lock_now {
                server
                    .execute_batch(
                        "UPDATE BaseItemProviders SET ProviderValue = 'tt0000002'; COMMIT",
                    )
                    .unwrap();
            }
            loaded
        }));
        let scanned: Arc<TickHandler> = Arc::new(|| {});
        let heartbeat = Arc::new(SharedHeartbeat::new());
        let scanner = make_scanner(&app, &heartbeat, &scanned, &media_ids);
        let list = path("state").join(crate::catalog::state::PUBLISH_FILE);
        for (lock_now, number) in [
            (false, "tt0000001"),
            (true, "tt0000001"),
            (false, "tt0000002"),
        ] {
            locked.store(lock_now, Ordering::SeqCst);
            let unread = scanner.scan_once().unread_databases;
            assert_eq!(unread.contains(&"JELLYFIN_DB"), lock_now);
            let list = std::fs::read_to_string(&list).unwrap();
            assert!(list.contains(number), "{lock_now} {list}");
        }
    }

    #[test]
    fn policy_leaves_the_way_open_to_the_built_in_hub() {
        let ports = |hub_url, ca_file| connect_ports(hub_url, ca_file, None);
        assert_eq!(ports("https://hub.example", None), [443, 53]);
        assert_eq!(ports("https://hub.example:8443", None), [8443, 53, 443]);
        assert_eq!(ports("https://hub.example:53", None), [53, 443]);
        assert_eq!(
            ports("https://hub.example:8443", Some("/ca.pem")),
            [8443, 53]
        );
    }

    #[test]
    fn policy_with_a_relay_allows_only_its_port_and_name_lookups() {
        let ports = |relay| connect_ports("https://hub.example:8443", None, Some(relay));
        assert_eq!(ports("relay"), [8443, 53]);
        assert_eq!(ports("relay:9000"), [9000, 53]);
        assert_eq!(ports("relay:53"), [53]);
    }
}
