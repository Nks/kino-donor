#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use common::{
    MODE_AUTH, MODE_CLOSE, MODE_COMMAND, MODE_DROP, MODE_HOLD, MODE_STALL, make_cert,
    make_config, MockHub,
};
use kino_donor::config::Config;
use kino_donor::hub::pool::{
    BoolCallback, PoolHandle, PoolPhase, PoolState, Supervisor, SupervisorCtx, TunnelHandler,
};
use kino_donor::hub::tunnel::TlsSetup;
use kino_donor::shutdown::Stop;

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
