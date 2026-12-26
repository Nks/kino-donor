use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::hub::tunnel::{ConnectError, TlsSetup, Tunnel, TunnelCloser, connect};
use crate::shutdown::Stop;

const WORKER_STACK_SIZE: usize = 256 * 1024;
const CONNECT_GAP: Duration = Duration::from_millis(30);
const IDLE_COMMAND_TIMEOUT: Duration = Duration::from_secs(260);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(8);
const CONTROL_POLL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolPhase {
    Healthy,
    Probing,
    Backoff,
    AuthPaused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectAttempt {
    id: u64,
    started: Instant,
    recovery: u64,
    probe: bool,
}

impl ConnectAttempt {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn started(&self) -> Instant {
        self.started
    }

    pub fn is_probe(&self) -> bool {
        self.probe
    }
}

#[derive(Debug)]
pub struct PoolState {
    pool_size: usize,
    backoff_base: Duration,
    backoff_max: Duration,
    auth_retry: Duration,
    phase: PoolPhase,
    failures: u32,
    backoff_set_at: Option<Instant>,
    backoff_until: Option<Instant>,
    auth_until: Option<Instant>,
    auth_probe_needed: bool,
    probe_in_flight: bool,
    probe_attempt: Option<u64>,
    recovery: u64,
    next_attempt: u64,
    attempts: HashMap<u64, ConnectAttempt>,
    idle: usize,
    active: usize,
    last_auth_code: Option<u16>,
}

impl PoolState {
    pub fn new(
        pool_size: usize,
        backoff_base: Duration,
        backoff_max: Duration,
        auth_retry: Duration,
    ) -> Self {
        Self {
            pool_size,
            backoff_base,
            backoff_max,
            auth_retry,
            phase: PoolPhase::Healthy,
            failures: 0,
            backoff_set_at: None,
            backoff_until: None,
            auth_until: None,
            auth_probe_needed: false,
            probe_in_flight: false,
            probe_attempt: None,
            recovery: 0,
            next_attempt: 0,
            attempts: HashMap::new(),
            idle: 0,
            active: 0,
            last_auth_code: None,
        }
    }

    pub fn from_config(config: &Config) -> Self {
        Self::new(
            config.pool_size,
            config.pool_backoff_base,
            config.pool_backoff_max,
            config.auth_revoked_retry,
        )
    }

    pub fn phase(&mut self, now: Instant) -> PoolPhase {
        self.refresh(now);
        self.phase
    }

    pub fn state(&mut self, now: Instant) -> PoolPhase {
        self.phase(now)
    }

    pub fn wanted(&mut self, now: Instant) -> usize {
        self.refresh(now);
        match self.phase {
            PoolPhase::Healthy => self
                .pool_size
                .saturating_sub(self.idle.saturating_add(self.attempts.len())),
            PoolPhase::Probing => {
                if self.probe_in_flight {
                    0
                } else {
                    1
                }
            }
            PoolPhase::Backoff | PoolPhase::AuthPaused => 0,
        }
    }

    pub fn next_wake(&mut self, now: Instant) -> Option<Instant> {
        self.refresh(now);
        match self.phase {
            PoolPhase::AuthPaused => self.auth_until,
            PoolPhase::Backoff => self.backoff_until,
            PoolPhase::Probing | PoolPhase::Healthy => {
                if self.wanted(now) > 0 {
                    Some(now)
                } else {
                    None
                }
            }
        }
    }

    pub fn try_start_connect(&mut self, now: Instant) -> Option<ConnectAttempt> {
        if self.wanted(now) == 0 {
            return None;
        }
        Some(self.start_connect(now))
    }

    pub fn start_connect(&mut self, now: Instant) -> ConnectAttempt {
        self.refresh(now);
        let probe = self.phase == PoolPhase::Probing && !self.probe_in_flight;
        let id = self.next_attempt;
        self.next_attempt = self.next_attempt.wrapping_add(1);
        let attempt = ConnectAttempt {
            id,
            started: now,
            recovery: self.recovery,
            probe,
        };
        if probe {
            self.probe_in_flight = true;
            self.probe_attempt = Some(id);
        }
        self.attempts.insert(id, attempt);
        attempt
    }

    pub fn connect_succeeded(&mut self, now: Instant, attempt: ConnectAttempt) -> bool {
        self.refresh(now);
        if !self.remove_attempt(attempt) {
            return false;
        }
        self.idle = self.idle.saturating_add(1);
        let recovered =
            attempt.recovery == self.recovery && attempt.probe && self.phase == PoolPhase::Probing;
        if recovered {
            self.failures = 0;
            self.backoff_set_at = None;
            self.backoff_until = None;
            self.auth_until = None;
            self.auth_probe_needed = false;
            self.probe_in_flight = false;
            self.probe_attempt = None;
            self.phase = PoolPhase::Healthy;
            self.recovery = self.recovery.wrapping_add(1);
        }
        true
    }

    pub fn connect_cancelled(&mut self, now: Instant, attempt: ConnectAttempt) {
        self.refresh(now);
        self.remove_attempt(attempt);
    }

    pub fn connect_failed(
        &mut self,
        now: Instant,
        attempt: ConnectAttempt,
        factor: f64,
    ) -> Duration {
        self.refresh(now);
        if !self.remove_attempt(attempt) || attempt.recovery != self.recovery {
            return Duration::ZERO;
        }
        if self.phase == PoolPhase::AuthPaused || self.auth_until.is_some_and(|until| now < until) {
            return Duration::ZERO;
        }
        if let Some(until) = self.backoff_until {
            if now < until {
                return until.saturating_duration_since(now);
            }
        }
        if let Some(set_at) = self.backoff_set_at {
            if attempt.started < set_at {
                return Duration::ZERO;
            }
        }
        self.failures = self.failures.saturating_add(1);
        let delay = self.delay(self.failures, factor);
        let until = match now.checked_add(delay) {
            Some(until) => until,
            None => now,
        };
        self.backoff_set_at = Some(now);
        self.backoff_until = Some(match self.backoff_until {
            Some(previous) if previous > until => previous,
            _ => until,
        });
        self.phase = PoolPhase::Backoff;
        self.probe_in_flight = false;
        self.probe_attempt = None;
        self.recovery = self.recovery.wrapping_add(1);
        delay
    }

    pub fn connect_auth_rejected(&mut self, now: Instant, attempt: ConnectAttempt, code: u16) {
        self.remove_attempt(attempt);
        self.auth_rejected(now, code);
    }

    pub fn auth_rejected(&mut self, now: Instant, code: u16) {
        self.refresh(now);
        let was_paused =
            self.phase == PoolPhase::AuthPaused || self.auth_until.is_some_and(|until| now < until);
        if !was_paused {
            self.failures = self.failures.saturating_add(1);
        }
        let until = match now.checked_add(self.auth_retry) {
            Some(until) => until,
            None => now,
        };
        self.auth_until = Some(match self.auth_until {
            Some(previous) if previous > until => previous,
            _ => until,
        });
        self.auth_probe_needed = true;
        self.phase = PoolPhase::AuthPaused;
        self.probe_in_flight = false;
        self.probe_attempt = None;
        self.recovery = self.recovery.wrapping_add(1);
        self.last_auth_code = Some(code);
    }

    pub fn auth_ok(&mut self, now: Instant) {
        let had_auth_state = self.phase == PoolPhase::AuthPaused
            || self.auth_until.is_some()
            || self.auth_probe_needed;
        self.refresh(now);
        if !had_auth_state {
            return;
        }
        self.auth_until = None;
        if self.auth_probe_needed || self.failures > 0 {
            self.phase = PoolPhase::Probing;
        } else {
            self.phase = PoolPhase::Healthy;
        }
    }

    pub fn idle_ended(&mut self, now: Instant) {
        self.refresh(now);
        self.idle = self.idle.saturating_sub(1);
    }

    pub fn command_received(&mut self, now: Instant) {
        self.refresh(now);
        if self.idle > 0 {
            self.idle -= 1;
            self.active = self.active.saturating_add(1);
        }
    }

    pub fn active_finished(&mut self, now: Instant) {
        self.refresh(now);
        self.active = self.active.saturating_sub(1);
    }

    pub fn idle(&self) -> usize {
        self.idle
    }

    pub fn connecting(&self) -> usize {
        self.attempts.len()
    }

    pub fn active(&self) -> usize {
        self.active
    }

    pub fn failures(&self) -> u32 {
        self.failures
    }

    pub fn last_auth_code(&self) -> Option<u16> {
        self.last_auth_code
    }

    fn refresh(&mut self, now: Instant) {
        if self.auth_until.is_some_and(|until| now < until) {
            self.phase = PoolPhase::AuthPaused;
            return;
        }
        if self.auth_until.is_some() {
            self.auth_until = None;
        }
        if self.backoff_until.is_some_and(|until| now < until) {
            self.phase = PoolPhase::Backoff;
            return;
        }
        if self.failures > 0 || self.auth_probe_needed {
            self.phase = PoolPhase::Probing;
        } else {
            self.phase = PoolPhase::Healthy;
        }
    }

    fn delay(&self, failures: u32, factor: f64) -> Duration {
        let exponent = failures.saturating_sub(1).min(8);
        let scaled = match self.backoff_base.checked_mul(1u32 << exponent) {
            Some(value) => value.min(self.backoff_max),
            None => self.backoff_max,
        };
        let factor = if factor.is_finite() {
            factor.clamp(0.5, 1.0)
        } else {
            0.5
        };
        scaled.mul_f64(factor)
    }

    fn remove_attempt(&mut self, attempt: ConnectAttempt) -> bool {
        let removed = self.attempts.remove(&attempt.id).is_some();
        if removed && self.probe_attempt == Some(attempt.id) {
            self.probe_attempt = None;
            self.probe_in_flight = false;
        }
        removed
    }

    fn can_accept_idle(&mut self, now: Instant) -> bool {
        self.refresh(now);
        self.phase != PoolPhase::AuthPaused
    }
}

impl Default for PoolState {
    fn default() -> Self {
        Self::new(
            8,
            Duration::from_secs(1),
            Duration::from_secs(60),
            Duration::from_secs(300),
        )
    }
}

pub type BoolCallback = Arc<dyn Fn() -> bool + Send + Sync>;
pub type TunnelHandler = Arc<dyn Fn(&mut Tunnel, &[u8]) + Send + Sync>;

pub struct SupervisorCtx<C = Config> {
    pub config: C,
    pub tls: TlsSetup,
    pub stop: Stop,
    pub can_serve: BoolCallback,
    pub blocked: BoolCallback,
    pub handle: TunnelHandler,
}

impl<C> SupervisorCtx<C> {
    pub fn new(
        config: C,
        tls: TlsSetup,
        stop: Stop,
        can_serve: BoolCallback,
        blocked: BoolCallback,
        handle: TunnelHandler,
    ) -> Self {
        Self {
            config,
            tls,
            stop,
            can_serve,
            blocked,
            handle,
        }
    }
}

#[derive(Debug)]
struct SharedInner {
    pool: PoolState,
    idle: HashMap<u64, TunnelCloser>,
    workers: usize,
    stopping: bool,
    blocked: bool,
}

#[derive(Debug)]
struct Shared {
    inner: Mutex<SharedInner>,
    changed: Condvar,
}

impl Shared {
    fn new(config: &Config) -> Self {
        Self {
            inner: Mutex::new(SharedInner {
                pool: PoolState::from_config(config),
                idle: HashMap::new(),
                workers: 0,
                stopping: false,
                blocked: false,
            }),
            changed: Condvar::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PoolHandle {
    shared: Arc<Shared>,
}

impl PoolHandle {
    pub fn new(config: &Config) -> Self {
        Self {
            shared: Arc::new(Shared::new(config)),
        }
    }

    pub fn auth_rejected(&self, code: u16) {
        {
            let mut inner = lock(&self.shared.inner);
            inner.pool.auth_rejected(Instant::now(), code);
            self.shared.changed.notify_all();
        }
        close_idle(&self.shared);
    }

    pub fn auth_ok(&self) {
        let mut inner = lock(&self.shared.inner);
        inner.pool.auth_ok(Instant::now());
        self.shared.changed.notify_all();
    }

    pub fn notify(&self) {
        self.shared.changed.notify_all();
    }

    pub fn idle(&self) -> usize {
        lock(&self.shared.inner).pool.idle()
    }

    pub fn active(&self) -> usize {
        let inner = lock(&self.shared.inner);
        inner.pool.connecting().saturating_add(inner.pool.active())
    }

    pub fn workers(&self) -> usize {
        lock(&self.shared.inner).workers
    }
}

#[derive(Debug, Default)]
pub struct Supervisor;

impl Supervisor {
    pub fn run<C>(ctx: SupervisorCtx<C>) -> PoolHandle
    where
        C: Into<Arc<Config>>,
    {
        let runtime = Runtime::new(ctx);
        let shared = Arc::new(Shared::new(runtime.config.as_ref()));
        let handle = PoolHandle {
            shared: Arc::clone(&shared),
        };
        let supervisor_shared = Arc::clone(&shared);
        let spawned = std::thread::Builder::new()
            .name("hub-pool-supervisor".to_owned())
            .stack_size(WORKER_STACK_SIZE)
            .spawn(move || run_supervisor(runtime, supervisor_shared));
        if let Err(error) = spawned {
            log::warn!("cannot start hub pool supervisor: {error}");
            let mut inner = lock(&shared.inner);
            inner.stopping = true;
            shared.changed.notify_all();
        }
        handle
    }

    pub fn spawn<C>(ctx: SupervisorCtx<C>) -> PoolHandle
    where
        C: Into<Arc<Config>>,
    {
        Self::run(ctx)
    }

    pub fn run_blocking<C>(ctx: SupervisorCtx<C>, handle: PoolHandle)
    where
        C: Into<Arc<Config>>,
    {
        let runtime = Runtime::new(ctx);
        run_supervisor(runtime, handle.shared);
    }
}

struct Runtime {
    config: Arc<Config>,
    tls: TlsSetup,
    stop: Stop,
    can_serve: BoolCallback,
    blocked: BoolCallback,
    handle: TunnelHandler,
    thread_cap: usize,
}

impl Runtime {
    fn new<C>(ctx: SupervisorCtx<C>) -> Self
    where
        C: Into<Arc<Config>>,
    {
        let SupervisorCtx {
            config,
            tls,
            stop,
            can_serve,
            blocked,
            handle,
        } = ctx;
        let config = config.into();
        let thread_cap = config
            .pool_size
            .saturating_add(config.max_active_transfers)
            .saturating_add(config.max_sub_extractions);
        Self {
            config,
            tls,
            stop,
            can_serve,
            blocked,
            handle,
            thread_cap,
        }
    }
}

struct WorkerCtx {
    config: Arc<Config>,
    tls: TlsSetup,
    stop: Stop,
    blocked: BoolCallback,
    handle: TunnelHandler,
    shared: Arc<Shared>,
    attempt: ConnectAttempt,
}

struct WorkerGuard {
    shared: Arc<Shared>,
    attempt_id: u64,
}

impl WorkerGuard {
    fn new(shared: &Arc<Shared>, attempt_id: u64) -> Self {
        Self {
            shared: Arc::clone(shared),
            attempt_id,
        }
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        let now = Instant::now();
        let mut inner = lock(&self.shared.inner);
        if inner.idle.remove(&self.attempt_id).is_some() {
            inner.pool.idle_ended(now);
        }
        inner.workers = inner.workers.saturating_sub(1);
        self.shared.changed.notify_all();
    }
}

struct ActiveGuard {
    shared: Arc<Shared>,
}

impl ActiveGuard {
    fn new(shared: &Arc<Shared>) -> Self {
        Self {
            shared: Arc::clone(shared),
        }
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let mut inner = lock(&self.shared.inner);
        inner.pool.active_finished(Instant::now());
        self.shared.changed.notify_all();
    }
}

fn run_supervisor(runtime: Runtime, shared: Arc<Shared>) {
    loop {
        if runtime.stop.is_set() {
            begin_shutdown(&shared);
            wait_for_workers(&shared, SHUTDOWN_TIMEOUT);
            return;
        }

        let blocked = (runtime.blocked)();
        set_blocked(&shared, blocked);
        if blocked {
            close_idle(&shared);
        }
        let can_serve = !blocked && (runtime.can_serve)();
        let now = Instant::now();
        let (wanted, next, workers_full) = {
            let mut inner = lock(&shared.inner);
            let wanted = if can_serve { inner.pool.wanted(now) } else { 0 };
            let full = workers_full(&inner, runtime.thread_cap);
            let next = if can_serve && !full {
                inner.pool.next_wake(now)
            } else {
                None
            };
            (wanted, next, full)
        };

        if can_serve && wanted > 0 && !workers_full {
            refill(&runtime, &shared, wanted);
            continue;
        }
        if runtime.stop.is_set() {
            continue;
        }

        let now = Instant::now();
        let wait = match next {
            Some(deadline) => deadline.saturating_duration_since(now).min(CONTROL_POLL),
            None => CONTROL_POLL,
        };
        wait_changed(&shared, wait);
    }
}

fn workers_full(inner: &SharedInner, cap: usize) -> bool {
    inner.workers >= cap
}

fn refill(runtime: &Runtime, shared: &Arc<Shared>, mut remaining: usize) {
    while remaining > 0 {
        if runtime.stop.is_set() {
            return;
        }
        if (runtime.blocked)() {
            set_blocked(shared, true);
            close_idle(shared);
            return;
        }
        if !(runtime.can_serve)() {
            return;
        }
        let now = Instant::now();
        let attempt = {
            let mut inner = lock(&shared.inner);
            if inner.stopping || inner.blocked || workers_full(&inner, runtime.thread_cap) {
                return;
            }
            if inner.pool.wanted(now) == 0 {
                return;
            }
            inner.workers = inner.workers.saturating_add(1);
            inner.pool.start_connect(now)
        };
        let worker = WorkerCtx {
            config: Arc::clone(&runtime.config),
            tls: runtime.tls.clone(),
            stop: runtime.stop.clone(),
            blocked: Arc::clone(&runtime.blocked),
            handle: Arc::clone(&runtime.handle),
            shared: Arc::clone(shared),
            attempt,
        };
        let spawned = std::thread::Builder::new()
            .name(format!("hub-tunnel-worker-{}", attempt.id()))
            .stack_size(WORKER_STACK_SIZE)
            .spawn(move || worker_main(worker));
        match spawned {
            Ok(_) => {}
            Err(error) => {
                let mut inner = lock(&shared.inner);
                inner.workers = inner.workers.saturating_sub(1);
                let _ = inner
                    .pool
                    .connect_failed(Instant::now(), attempt, random_factor());
                shared.changed.notify_all();
                log::warn!("cannot start hub tunnel worker: {error}");
                return;
            }
        }
        remaining = remaining.saturating_sub(1);
        if remaining > 0 {
            let _ = runtime.stop.wait(CONNECT_GAP);
        }
    }
}

fn worker_main(worker: WorkerCtx) {
    let WorkerCtx {
        config,
        tls,
        stop,
        blocked,
        handle,
        shared,
        attempt,
    } = worker;
    let _worker_guard = WorkerGuard::new(&shared, attempt.id());
    let mut tunnel = match connect(&config, &tls) {
        Ok(tunnel) => tunnel,
        Err(ConnectError::Auth(code)) => {
            {
                let mut inner = lock(&shared.inner);
                inner
                    .pool
                    .connect_auth_rejected(Instant::now(), attempt, code);
                shared.changed.notify_all();
            }
            close_idle(&shared);
            return;
        }
        Err(ConnectError::Timeout) | Err(ConnectError::Failed(_)) => {
            let mut inner = lock(&shared.inner);
            let _ = inner
                .pool
                .connect_failed(Instant::now(), attempt, random_factor());
            shared.changed.notify_all();
            return;
        }
    };

    let closer = tunnel.closer();
    let blocked_now = (blocked)();
    let now = Instant::now();
    let mut inner = lock(&shared.inner);
    if inner.stopping
        || inner.blocked
        || blocked_now
        || stop.is_set()
        || !inner.pool.can_accept_idle(now)
    {
        inner.pool.connect_cancelled(now, attempt);
        shared.changed.notify_all();
        return;
    }
    if !inner.pool.connect_succeeded(now, attempt) {
        shared.changed.notify_all();
        return;
    }
    inner.idle.insert(attempt.id(), closer);
    shared.changed.notify_all();
    drop(inner);

    let command = tunnel.read_command(IDLE_COMMAND_TIMEOUT);
    let blocked_now = (blocked)();
    let now = Instant::now();
    let mut inner = lock(&shared.inner);
    if inner.idle.remove(&attempt.id()).is_none() {
        shared.changed.notify_all();
        return;
    }
    let command = match command {
        Ok(bytes)
            if !bytes.is_empty()
                && !inner.stopping
                && !inner.blocked
                && !blocked_now
                && !stop.is_set() =>
        {
            Some(bytes)
        }
        _ => None,
    };
    if let Some(bytes) = command {
        inner.pool.command_received(now);
        drop(inner);
        let _active_guard = ActiveGuard::new(&shared);
        (handle)(&mut tunnel, &bytes);
    } else {
        inner.pool.idle_ended(now);
        shared.changed.notify_all();
    }
}

fn random_factor() -> f64 {
    let value = RandomState::new().build_hasher().finish();
    let fraction = (value >> 11) as f64 / 9_007_199_254_740_992.0;
    0.5 + fraction * 0.5
}

fn close_idle(shared: &Shared) {
    let closers = {
        let mut inner = lock(&shared.inner);
        let closers = inner
            .idle
            .drain()
            .map(|(_, closer)| closer)
            .collect::<Vec<_>>();
        let now = Instant::now();
        for _ in 0..closers.len() {
            inner.pool.idle_ended(now);
        }
        shared.changed.notify_all();
        closers
    };
    for closer in closers {
        closer.close();
    }
}

fn set_blocked(shared: &Shared, blocked: bool) {
    let mut inner = lock(&shared.inner);
    inner.blocked = blocked;
    shared.changed.notify_all();
}

fn begin_shutdown(shared: &Shared) {
    {
        let mut inner = lock(&shared.inner);
        inner.stopping = true;
        inner.blocked = true;
        shared.changed.notify_all();
    }
    close_idle(shared);
}

fn wait_changed(shared: &Shared, timeout: Duration) {
    let inner = lock(&shared.inner);
    match shared.changed.wait_timeout(inner, timeout) {
        Ok(_) => {}
        Err(poisoned) => {
            let _ = poisoned.into_inner();
        }
    }
}

fn wait_for_workers(shared: &Shared, timeout: Duration) {
    let started = Instant::now();
    let mut inner = lock(&shared.inner);
    loop {
        if inner.workers == 0 {
            return;
        }
        let elapsed = started.elapsed();
        if elapsed >= timeout {
            return;
        }
        let remaining = timeout.saturating_sub(elapsed);
        match shared.changed.wait_timeout(inner, remaining) {
            Ok((next, _)) => inner = next,
            Err(poisoned) => {
                let (next, _) = poisoned.into_inner();
                inner = next;
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
