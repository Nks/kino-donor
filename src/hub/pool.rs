use std::cell::Cell;
use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::hub::tunnel::{ConnectError, RefusedCommand, TlsSetup, Tunnel, TunnelCloser, connect};
use crate::shutdown::Stop;
use crate::types::Verdict;

const WORKER_STACK_SIZE: usize = 256 * 1024;
const CONNECT_GAP: Duration = Duration::from_millis(30);
const IDLE_COMMAND_TIMEOUT: Duration = Duration::from_secs(260);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(8);
const CONTROL_WAIT: Duration = Duration::from_secs(1);
const SHORT_TUNNEL_LIFETIME: Duration = Duration::from_secs(5);
const CONNECT_LOG_INTERVAL: Duration = Duration::from_secs(60);
const LOSS_WAIT_MAX: Duration = Duration::from_secs(3);
const LOSS_QUIET_TIME: Duration = Duration::from_secs(120);
const YOUNG_TUNNEL_LIFETIME: Duration = Duration::from_secs(45);
const RECOVERY_GAP_MIN: Duration = Duration::from_millis(100);
const RECOVERY_GAP_MAX: Duration = Duration::from_millis(500);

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

#[derive(Debug, Clone, Copy)]
struct PendingProbe {
    attempt: ConnectAttempt,
    started: Instant,
}

#[derive(Debug)]
pub struct PoolState {
    pool_size: usize,
    backoff_base: Duration,
    backoff_max: Duration,
    auth_retry: Duration,
    auth_pause: Duration,
    phase: PoolPhase,
    failures: u32,
    backoff_set_at: Option<Instant>,
    backoff_until: Option<Instant>,
    auth_until: Option<Instant>,
    auth_probe_needed: bool,
    refusals_count_from: u64,
    probe_in_flight: bool,
    probe_attempt: Option<u64>,
    pending_probe: Option<PendingProbe>,
    short_lifetime: Duration,
    young_lifetime: Duration,
    held: usize,
    loss_wait_until: Option<Instant>,
    loss_attempt: Option<u64>,
    losses: u32,
    loss_warning: Option<Duration>,
    recovered_at: Option<Instant>,
    malformed_at: Option<Instant>,
    unavailable_at: Option<Instant>,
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
            auth_pause: Duration::ZERO,
            phase: PoolPhase::Healthy,
            failures: 0,
            backoff_set_at: None,
            backoff_until: None,
            auth_until: None,
            auth_probe_needed: false,
            refusals_count_from: 0,
            probe_in_flight: false,
            probe_attempt: None,
            pending_probe: None,
            short_lifetime: SHORT_TUNNEL_LIFETIME,
            young_lifetime: YOUNG_TUNNEL_LIFETIME,
            held: 0,
            loss_wait_until: None,
            loss_attempt: None,
            losses: 0,
            loss_warning: None,
            recovered_at: None,
            malformed_at: None,
            unavailable_at: None,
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

    pub fn wanted(&mut self, now: Instant) -> usize {
        self.refresh(now);
        match self.phase {
            PoolPhase::Healthy => match self.loss_wait_until {
                Some(until) => {
                    let due = self.held > 0 && self.loss_attempt.is_none() && now >= until;
                    self.unheld().saturating_add(usize::from(due))
                }
                None => self.missing(),
            },
            PoolPhase::Probing => {
                if self.probe_in_flight || self.pending_probe.is_some() {
                    0
                } else {
                    1
                }
            }
            PoolPhase::Backoff | PoolPhase::AuthPaused => 0,
        }
    }

    fn missing(&self) -> usize {
        self.pool_size
            .saturating_sub(self.idle.saturating_add(self.attempts.len()))
    }

    fn unheld(&self) -> usize {
        self.missing().saturating_sub(self.held)
    }

    fn hold_one(&mut self) {
        self.held = self.held.saturating_add(1).min(self.missing());
    }

    fn is_paced(&self) -> bool {
        self.phase == PoolPhase::Healthy
            && self.loss_wait_until.is_none()
            && self.held > 0
            && self.unheld() == 0
    }

    pub fn next_wake(&mut self, now: Instant) -> Option<Instant> {
        self.refresh(now);
        match self.phase {
            PoolPhase::AuthPaused => self.auth_until,
            PoolPhase::Backoff => self.backoff_until,
            PoolPhase::Probing => {
                if self.wanted(now) > 0 {
                    Some(now)
                } else {
                    self.pending_probe
                        .and_then(|pending| pending.started.checked_add(self.short_lifetime))
                }
            }
            PoolPhase::Healthy => {
                if self.wanted(now) > 0 {
                    Some(now)
                } else if self.held > 0 && self.loss_attempt.is_none() {
                    self.loss_wait_until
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
        let probe = self.phase == PoolPhase::Probing
            && !self.probe_in_flight
            && self.pending_probe.is_none();
        let replaces_held = self.held > 0 && self.unheld() == 0;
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
        if replaces_held {
            self.held = self.held.saturating_sub(1);
            if self.loss_attempt.is_none() && self.loss_wait_until.is_some() {
                self.loss_attempt = Some(id);
            }
        }
        self.attempts.insert(id, attempt);
        attempt
    }

    pub fn connect_succeeded(&mut self, now: Instant, attempt: ConnectAttempt) -> bool {
        self.refresh(now);
        if !self.remove_attempt(attempt) {
            return false;
        }
        if self.loss_attempt == Some(attempt.id()) {
            self.clear_loss();
            self.recovered_at = Some(now);
        }
        self.idle = self.idle.saturating_add(1);
        let awaiting_proof = attempt.recovery == self.recovery
            && attempt.probe
            && self.phase == PoolPhase::Probing
            && self.pending_probe.is_none();
        if awaiting_proof {
            self.pending_probe = Some(PendingProbe {
                attempt,
                started: now,
            });
        }
        true
    }

    pub fn connect_cancelled(&mut self, now: Instant, attempt: ConnectAttempt) {
        self.refresh(now);
        if self.loss_attempt == Some(attempt.id()) {
            self.loss_attempt = None;
        }
        if self.remove_attempt(attempt) && self.loss_wait_until.is_some() {
            self.hold_one();
        }
    }

    pub fn connect_failed(
        &mut self,
        now: Instant,
        attempt: ConnectAttempt,
        factor: f64,
    ) -> Duration {
        self.refresh(now);
        if self.loss_attempt == Some(attempt.id()) {
            self.clear_loss();
        }
        if !self.remove_attempt(attempt) {
            return Duration::ZERO;
        }
        self.hold_one();
        if attempt.recovery != self.recovery {
            return Duration::ZERO;
        }
        self.fail(now, attempt.started, factor)
    }

    pub fn short_idle_failed(&mut self, now: Instant, factor: f64) -> Duration {
        self.refresh(now);
        self.pending_probe = None;
        self.fail(now, now, factor)
    }

    fn short_idle_failed_for(&mut self, now: Instant, attempt_id: u64, factor: f64) -> Duration {
        self.refresh(now);
        if self
            .pending_probe
            .is_some_and(|pending| pending.attempt.id() == attempt_id)
        {
            self.pending_probe = None;
        }
        self.fail(now, now, factor)
    }

    fn fail(&mut self, now: Instant, started: Instant, factor: f64) -> Duration {
        self.clear_loss();
        if self.phase == PoolPhase::AuthPaused || self.auth_until.is_some_and(|until| now < until) {
            return Duration::ZERO;
        }
        if let Some(until) = self.backoff_until
            && now < until
        {
            return until.saturating_duration_since(now);
        }
        if let Some(set_at) = self.backoff_set_at
            && started < set_at
        {
            return Duration::ZERO;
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
        if self
            .pending_probe
            .is_some_and(|pending| pending.attempt.recovery != self.recovery)
        {
            self.pending_probe = None;
        }
        delay
    }

    pub fn connect_auth_rejected_with_jitter(
        &mut self,
        now: Instant,
        attempt: ConnectAttempt,
        code: u16,
        random: f64,
    ) -> bool {
        self.remove_attempt(attempt);
        if attempt.id < self.refusals_count_from {
            return false;
        }
        self.auth_rejected_with_jitter(now, code, random)
    }

    pub fn auth_rejected_with_jitter(&mut self, now: Instant, code: u16, random: f64) -> bool {
        self.refresh(now);
        let was_paused =
            self.phase == PoolPhase::AuthPaused || self.auth_until.is_some_and(|until| now < until);
        if !was_paused {
            self.failures = self.failures.saturating_add(1);
        }
        let pause = auth_pause_duration(self.auth_retry, random);
        self.auth_pause = pause;
        let until = match now.checked_add(pause) {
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
        self.clear_loss();
        self.recovery = self.recovery.wrapping_add(1);
        self.last_auth_code = Some(code);
        !was_paused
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
        self.refusals_count_from = self.next_attempt;
        if self.auth_probe_needed || self.failures > 0 {
            self.phase = PoolPhase::Probing;
        } else {
            self.phase = PoolPhase::Healthy;
        }
    }

    pub fn idle_ended(&mut self, now: Instant) {
        self.idle_ended_for(now, None);
    }

    fn idle_ended_for(&mut self, now: Instant, attempt_id: Option<u64>) -> bool {
        let proven = self.finish_idle(now, attempt_id, true);
        self.hold_one();
        proven
    }

    pub fn idle_lost(&mut self, now: Instant, lived: Duration, random: f64) -> bool {
        self.idle_lost_for(now, None, lived, random)
    }

    fn idle_lost_for(
        &mut self,
        now: Instant,
        attempt_id: Option<u64>,
        lived: Duration,
        random: f64,
    ) -> bool {
        let proven = self.finish_idle(now, attempt_id, true);
        self.begin_loss(now, lived, random);
        proven
    }

    fn begin_loss(&mut self, now: Instant, lived: Duration, random: f64) {
        if self.phase != PoolPhase::Healthy || self.failures > 0 {
            return;
        }
        let young = lived < self.young_lifetime;
        if !young {
            self.losses = 0;
        }
        self.hold_one();
        if self.held == 0 || self.loss_wait_until.is_some() {
            return;
        }
        let recent = self
            .recovered_at
            .is_some_and(|at| now.saturating_duration_since(at) < LOSS_QUIET_TIME);
        self.losses = if young && recent {
            self.losses.saturating_add(1)
        } else {
            0
        };
        let bound = LOSS_WAIT_MAX
            .saturating_mul(1u32 << self.losses.min(8))
            .min(self.backoff_max.max(LOSS_WAIT_MAX));
        if self.losses == 1 && bound > LOSS_WAIT_MAX {
            self.loss_warning = Some(bound);
        }
        self.wait_after_loss(now, bound, random);
    }

    pub fn take_loss_warning(&mut self) -> Option<Duration> {
        self.loss_warning.take()
    }

    fn clear_loss(&mut self) {
        self.loss_wait_until = None;
        self.loss_attempt = None;
    }

    fn finish_idle(&mut self, now: Instant, attempt_id: Option<u64>, allow_proof: bool) -> bool {
        self.refresh(now);
        let pending_id = self.pending_probe.map(|pending| pending.attempt.id());
        let is_pending = pending_id.is_some() && (attempt_id.is_none() || attempt_id == pending_id);
        let proven = if allow_proof && is_pending {
            if let Some(attempt) = self.due_probe(now) {
                self.prove_pending(now, attempt.id())
            } else {
                false
            }
        } else {
            false
        };
        if is_pending && !proven {
            self.pending_probe = None;
        }
        self.idle = self.idle.saturating_sub(1);
        if !allow_proof && self.loss_wait_until.is_some() {
            self.hold_one();
        }
        proven
    }

    pub fn command_received(&mut self, now: Instant) {
        self.refresh(now);
        if let Some(pending) = self.pending_probe {
            self.prove_pending(now, pending.attempt.id());
        }
        self.account_command();
    }

    fn command_received_for(&mut self, now: Instant, attempt_id: u64) -> bool {
        self.refresh(now);
        let proven = self.prove_pending(now, attempt_id);
        self.account_command();
        proven
    }

    pub fn hold_for_answer(&mut self, now: Instant) -> bool {
        let limit = if is_recent(self.malformed_at, now) {
            self.pool_size
        } else if is_recent(self.unavailable_at, now) {
            self.pool_size / 2
        } else {
            0
        };
        let hold = self.held < limit;
        if hold {
            self.hold_one();
        }
        hold
    }

    pub fn command_judged(
        &mut self,
        now: Instant,
        verdict: Verdict,
        held: bool,
        lived: Duration,
        random: f64,
    ) {
        self.refresh(now);
        if held {
            self.held = self.held.saturating_sub(1);
        }
        let young = lived < self.young_lifetime;
        match verdict {
            Verdict::Accepted => {
                if is_recent(self.malformed_at, now) || is_recent(self.unavailable_at, now) {
                    self.losses = 0;
                    self.clear_loss();
                }
                self.malformed_at = None;
                self.unavailable_at = None;
            }
            Verdict::Unavailable => {
                if is_recent(self.malformed_at.take(), now) {
                    self.losses = 0;
                    self.clear_loss();
                }
                if young && is_recent(self.unavailable_at.replace(now), now) {
                    self.begin_short_wait(now, random);
                }
            }
            Verdict::Malformed => {
                if young && is_recent(self.malformed_at.replace(now), now) {
                    self.begin_loss(now, lived, random);
                }
            }
        }
    }

    fn begin_short_wait(&mut self, now: Instant, random: f64) {
        if self.phase != PoolPhase::Healthy || self.failures > 0 || self.held >= self.pool_size / 2
        {
            return;
        }
        self.hold_one();
        if self.held > 0 && self.loss_wait_until.is_none() {
            self.wait_after_loss(now, LOSS_WAIT_MAX, random);
        }
    }

    fn wait_after_loss(&mut self, now: Instant, bound: Duration, random: f64) {
        let delay = random_duration(Duration::ZERO, bound, random);
        self.loss_wait_until = Some(match now.checked_add(delay) {
            Some(until) => until,
            None => now,
        });
    }

    fn account_command(&mut self) {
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

    pub fn auth_pause(&self) -> Duration {
        self.auth_pause
    }

    fn due_probe(&self, now: Instant) -> Option<ConnectAttempt> {
        self.pending_probe.and_then(|pending| {
            if now.saturating_duration_since(pending.started) >= self.short_lifetime {
                Some(pending.attempt)
            } else {
                None
            }
        })
    }

    fn prove_pending(&mut self, now: Instant, attempt_id: u64) -> bool {
        let Some(pending) = self.pending_probe else {
            return false;
        };
        if pending.attempt.id() != attempt_id || pending.attempt.recovery != self.recovery {
            return false;
        }
        self.pending_probe = None;
        self.failures = 0;
        self.backoff_set_at = None;
        self.backoff_until = None;
        self.auth_until = None;
        self.auth_probe_needed = false;
        self.probe_in_flight = false;
        self.probe_attempt = None;
        self.held = self.missing();
        self.recovered_at = Some(now);
        self.phase = PoolPhase::Healthy;
        self.recovery = self.recovery.wrapping_add(1);
        true
    }

    fn confirm_due(&mut self, now: Instant) -> bool {
        self.refresh(now);
        if let Some(attempt) = self.due_probe(now) {
            self.prove_pending(now, attempt.id())
        } else {
            false
        }
    }

    fn refresh(&mut self, now: Instant) {
        if self
            .pending_probe
            .is_some_and(|pending| pending.attempt.recovery != self.recovery)
        {
            self.pending_probe = None;
        }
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
        if self.failures > 0 || self.auth_probe_needed || self.pending_probe.is_some() {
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

    pub fn connect_gap(&self, random: f64) -> Duration {
        if self.is_paced() {
            random_duration(RECOVERY_GAP_MIN, RECOVERY_GAP_MAX, random)
        } else {
            CONNECT_GAP
        }
    }

    fn remove_attempt(&mut self, attempt: ConnectAttempt) -> bool {
        let removed = self.attempts.remove(&attempt.id).is_some();
        if removed && self.probe_attempt == Some(attempt.id) {
            self.probe_attempt = None;
            self.probe_in_flight = false;
        }
        removed
    }

    fn is_pending(&self, attempt_id: u64) -> bool {
        self.pending_probe
            .is_some_and(|pending| pending.attempt.id() == attempt_id)
    }

    fn can_accept_idle(&mut self, now: Instant) -> bool {
        self.refresh(now);
        self.phase != PoolPhase::AuthPaused
    }
}

fn is_recent(at: Option<Instant>, now: Instant) -> bool {
    at.is_some_and(|at| now.saturating_duration_since(at) < LOSS_QUIET_TIME)
}

fn random_fraction(random: f64) -> f64 {
    if random.is_finite() {
        random.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn random_duration(min: Duration, max: Duration, random: f64) -> Duration {
    min.saturating_add((max - min).mul_f64(random_fraction(random)))
}

fn auth_pause_duration(base: Duration, random: f64) -> Duration {
    base.mul_f64(1.0 + random_fraction(random) * 0.2)
}

pub type BoolCallback = Arc<dyn Fn() -> bool + Send + Sync>;
pub type TunnelHandler = Arc<dyn Fn(&mut Tunnel, &[u8], &dyn Fn(Verdict)) + Send + Sync>;

pub struct SupervisorCtx {
    pub config: Arc<Config>,
    pub tls: TlsSetup,
    pub stop: Stop,
    pub can_serve: BoolCallback,
    pub blocked: BoolCallback,
    pub handle: TunnelHandler,
}

impl SupervisorCtx {
    pub fn new(
        config: Arc<Config>,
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
struct IdleTunnel {
    closer: TunnelCloser,
    started: Instant,
}

struct ConnectFailureLog {
    reason: String,
    delay: Duration,
    count: u32,
}

#[derive(Debug)]
struct SharedInner {
    pool: PoolState,
    idle: HashMap<u64, IdleTunnel>,
    workers: usize,
    stopping: bool,
    blocked: bool,
    generation: u64,
    supervisor_done: bool,
    last_connect_log: Option<Instant>,
    connect_failures: u32,
    recovery_log_pending: bool,
}

#[derive(Debug)]
struct Shared {
    inner: Mutex<SharedInner>,
    changed: Condvar,
}

impl Shared {
    fn new(config: &Config) -> Self {
        Self::with_pool(PoolState::from_config(config))
    }

    fn with_pool(pool: PoolState) -> Self {
        Self {
            inner: Mutex::new(SharedInner {
                pool,
                idle: HashMap::new(),
                workers: 0,
                stopping: false,
                blocked: false,
                generation: 0,
                supervisor_done: false,
                last_connect_log: None,
                connect_failures: 0,
                recovery_log_pending: false,
            }),
            changed: Condvar::new(),
        }
    }

    fn notify_change(&self, inner: &mut SharedInner) {
        inner.generation = inner.generation.wrapping_add(1);
        self.changed.notify_all();
    }
}

#[derive(Debug, Clone)]
pub struct PoolHandle {
    shared: Arc<Shared>,
    stop: Stop,
}

impl PoolHandle {
    pub fn new(config: &Config) -> Self {
        Self {
            shared: Arc::new(Shared::new(config)),
            stop: Stop::new(),
        }
    }

    pub fn auth_rejected(&self, code: u16) {
        let (new_pause, pause) = {
            let mut inner = lock(&self.shared.inner);
            let new_pause =
                inner
                    .pool
                    .auth_rejected_with_jitter(Instant::now(), code, random_unit());
            inner.recovery_log_pending = true;
            let pause = inner.pool.auth_pause();
            self.shared.notify_change(&mut inner);
            (new_pause, pause)
        };
        if new_pause {
            log::error!(
                "hub authentication rejected (HTTP {code}); pausing new connects for {pause:?}"
            );
        }
    }

    pub fn auth_ok(&self) {
        let mut inner = lock(&self.shared.inner);
        inner.pool.auth_ok(Instant::now());
        self.shared.notify_change(&mut inner);
    }

    pub fn notify(&self) {
        let mut inner = lock(&self.shared.inner);
        self.shared.notify_change(&mut inner);
    }

    pub fn idle(&self) -> usize {
        lock(&self.shared.inner).pool.idle()
    }

    pub fn active(&self) -> usize {
        lock(&self.shared.inner).pool.active()
    }

    pub fn workers(&self) -> usize {
        lock(&self.shared.inner).workers
    }

    pub fn wait_stopped(&self, timeout: Duration) -> bool {
        self.notify();
        let started = Instant::now();
        let mut inner = lock(&self.shared.inner);
        loop {
            if self.stop.is_set() && inner.supervisor_done && inner.workers == 0 {
                return true;
            }
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                return false;
            }
            let remaining = timeout.saturating_sub(elapsed).min(CONTROL_WAIT);
            match self.shared.changed.wait_timeout(inner, remaining) {
                Ok((next, _)) => inner = next,
                Err(poisoned) => {
                    let (next, _) = poisoned.into_inner();
                    inner = next;
                }
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct Supervisor;

impl Supervisor {
    pub fn run(ctx: SupervisorCtx) -> PoolHandle {
        Self::run_with_times(
            ctx,
            IDLE_COMMAND_TIMEOUT,
            SHORT_TUNNEL_LIFETIME,
            YOUNG_TUNNEL_LIFETIME,
        )
    }

    #[doc(hidden)]
    pub fn run_with_times(
        ctx: SupervisorCtx,
        idle_timeout: Duration,
        short_lifetime: Duration,
        young_lifetime: Duration,
    ) -> PoolHandle {
        let runtime = Runtime::new(ctx, idle_timeout);
        let mut pool = PoolState::from_config(runtime.config.as_ref());
        pool.short_lifetime = short_lifetime;
        pool.young_lifetime = young_lifetime;
        let shared = Arc::new(Shared::with_pool(pool));
        let handle = PoolHandle {
            shared: Arc::clone(&shared),
            stop: runtime.stop.clone(),
        };
        let supervisor_shared = Arc::clone(&shared);
        let spawned = std::thread::Builder::new()
            .name("tunnel-pool".to_owned())
            .stack_size(WORKER_STACK_SIZE)
            .spawn(move || run_supervisor(runtime, supervisor_shared));
        if let Err(error) = spawned {
            log::warn!("cannot start hub pool supervisor: {error}");
            let mut inner = lock(&shared.inner);
            inner.stopping = true;
            inner.supervisor_done = true;
            shared.notify_change(&mut inner);
        }
        handle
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
    idle_timeout: Duration,
}

impl Runtime {
    fn new(ctx: SupervisorCtx, idle_timeout: Duration) -> Self {
        let SupervisorCtx {
            config,
            tls,
            stop,
            can_serve,
            blocked,
            handle,
        } = ctx;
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
            idle_timeout,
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
    idle_timeout: Duration,
}

struct WorkerGuard {
    shared: Arc<Shared>,
    attempt: ConnectAttempt,
}

impl WorkerGuard {
    fn new(shared: &Arc<Shared>, attempt: ConnectAttempt) -> Self {
        Self {
            shared: Arc::clone(shared),
            attempt,
        }
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        let now = Instant::now();
        let mut inner = lock(&self.shared.inner);
        if inner.idle.remove(&self.attempt.id()).is_some() {
            let _ = inner.pool.finish_idle(now, Some(self.attempt.id()), false);
        } else if inner.pool.attempts.contains_key(&self.attempt.id()) {
            inner.pool.connect_cancelled(now, self.attempt);
        }
        inner.workers = inner.workers.saturating_sub(1);
        self.shared.notify_change(&mut inner);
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
        self.shared.notify_change(&mut inner);
    }
}

fn prove_due_tunnel(shared: &Shared) -> bool {
    let now = Instant::now();
    let mut inner = lock(&shared.inner);
    let proven = inner.pool.confirm_due(now);
    let recovered = note_good_tunnel(&mut inner, proven);
    if proven {
        shared.notify_change(&mut inner);
    }
    recovered
}

fn run_supervisor(runtime: Runtime, shared: Arc<Shared>) {
    loop {
        if runtime.stop.is_set() {
            begin_shutdown(&shared);
            wait_for_workers(&shared, SHUTDOWN_TIMEOUT);
            finish_supervisor(&shared);
            return;
        }

        let recovered = prove_due_tunnel(&shared);
        if recovered {
            log::info!("hub tunnel connected after recovery");
        }
        let generation = {
            let inner = lock(&shared.inner);
            inner.generation
        };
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
            refill(&runtime, &shared);
            continue;
        }
        if runtime.stop.is_set() {
            continue;
        }

        wait_changed(&shared, generation, next);
    }
}

fn finish_supervisor(shared: &Shared) {
    let mut inner = lock(&shared.inner);
    inner.supervisor_done = true;
    shared.notify_change(&mut inner);
}

fn workers_full(inner: &SharedInner, cap: usize) -> bool {
    inner.workers >= cap
}

fn refill(runtime: &Runtime, shared: &Arc<Shared>) {
    let mut first = true;
    loop {
        if !wait_connect_gap(runtime, shared, first) {
            return;
        }
        first = false;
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
            let attempt = inner.pool.start_connect(now);
            shared.notify_change(&mut inner);
            attempt
        };
        let worker = WorkerCtx {
            config: Arc::clone(&runtime.config),
            tls: runtime.tls.clone(),
            stop: runtime.stop.clone(),
            blocked: Arc::clone(&runtime.blocked),
            handle: Arc::clone(&runtime.handle),
            shared: Arc::clone(shared),
            attempt,
            idle_timeout: runtime.idle_timeout,
        };
        let spawned = std::thread::Builder::new()
            .name(format!("tunnel-{}", attempt.id()))
            .stack_size(WORKER_STACK_SIZE)
            .spawn(move || worker_main(worker));
        match spawned {
            Ok(_) => {}
            Err(error) => {
                let now = Instant::now();
                let reason = format!(
                    "cannot start hub tunnel worker: {}",
                    safe_reason(&error.to_string(), runtime.config.as_ref())
                );
                let event = {
                    let mut inner = lock(&shared.inner);
                    inner.workers = inner.workers.saturating_sub(1);
                    let delay = inner.pool.connect_failed(now, attempt, random_factor());
                    let event = note_connect_failure(&mut inner, now, reason, delay);
                    shared.notify_change(&mut inner);
                    event
                };
                if let Some(event) = event {
                    log_connect_failure(event);
                }
                return;
            }
        }
    }
}

fn wait_connect_gap(runtime: &Runtime, shared: &Shared, first: bool) -> bool {
    let started = Instant::now();
    let mut inner = lock(&shared.inner);
    if inner.pool.wanted(started) == 0 {
        return false;
    }
    let gap = inner.pool.connect_gap(random_unit());
    if !inner.pool.is_paced() {
        drop(inner);
        if !first {
            let _ = runtime.stop.wait(gap);
        }
        return true;
    }
    while inner.pool.is_paced() && !inner.stopping && !runtime.stop.is_set() {
        let left = gap.saturating_sub(started.elapsed());
        if left.is_zero() {
            break;
        }
        inner = match shared.changed.wait_timeout(inner, left) {
            Ok((next, _)) => next,
            Err(poisoned) => poisoned.into_inner().0,
        };
    }
    true
}

fn note_connect_failure(
    inner: &mut SharedInner,
    now: Instant,
    reason: String,
    delay: Duration,
) -> Option<ConnectFailureLog> {
    inner.connect_failures = inner.connect_failures.saturating_add(1);
    inner.recovery_log_pending = true;
    let should_log = match inner.last_connect_log {
        Some(last) => now.saturating_duration_since(last) >= CONNECT_LOG_INTERVAL,
        None => true,
    };
    if !should_log {
        return None;
    }
    inner.last_connect_log = Some(now);
    Some(ConnectFailureLog {
        reason,
        delay,
        count: inner.connect_failures,
    })
}

fn note_good_tunnel(inner: &mut SharedInner, proven: bool) -> bool {
    if !proven {
        return false;
    }
    let recovered = inner.recovery_log_pending;
    inner.recovery_log_pending = false;
    inner.connect_failures = 0;
    inner.last_connect_log = None;
    recovered
}

fn log_connect_failure(event: ConnectFailureLog) {
    log::warn!(
        "hub tunnel connect failed: {}; backing off {:?} (count: {})",
        event.reason,
        event.delay,
        event.count
    );
}

fn safe_reason(message: &str, config: &Config) -> String {
    let token = config.token.expose();
    let mut reason = if token.is_empty() {
        message.to_owned()
    } else {
        message.replace(token, "[redacted]")
    };
    if let Some(query) = reason.find('?') {
        reason.truncate(query);
    }
    if reason.is_empty() {
        reason.push_str("hub connection failed");
    }
    reason
}

fn connect_failure_reason(error: &ConnectError, config: &Config) -> String {
    let message = match error {
        ConnectError::Auth(code) => format!("HTTP {code}"),
        ConnectError::Timeout => "hub connection timed out".to_owned(),
        ConnectError::Failed(message) => message.clone(),
    };
    safe_reason(&message, config)
}

fn fail_connect(shared: &Shared, config: &Config, attempt: ConnectAttempt, error: &ConnectError) {
    let now = Instant::now();
    let reason = connect_failure_reason(error, config);
    let event = {
        let mut inner = lock(&shared.inner);
        let delay = inner.pool.connect_failed(now, attempt, random_factor());
        let event = note_connect_failure(&mut inner, now, reason, delay);
        shared.notify_change(&mut inner);
        event
    };
    if let Some(event) = event {
        log_connect_failure(event);
    }
}

#[doc(hidden)]
#[derive(Debug, PartialEq, Eq)]
pub enum IdleCommand {
    Command(Vec<u8>),
    Refused,
    Timeout,
    Lost,
}

#[doc(hidden)]
pub fn classify_idle_read(
    result: io::Result<Vec<u8>>,
    lasted: Duration,
    idle_timeout: Duration,
) -> IdleCommand {
    match result {
        Ok(bytes) if bytes.is_empty() => IdleCommand::Refused,
        Ok(bytes) => IdleCommand::Command(bytes),
        Err(error)
            if error
                .get_ref()
                .is_some_and(|inner| inner.is::<RefusedCommand>()) =>
        {
            IdleCommand::Refused
        }
        Err(error)
            if lasted >= idle_timeout
                && matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
        {
            IdleCommand::Timeout
        }
        Err(_) => IdleCommand::Lost,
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
        idle_timeout,
    } = worker;
    let _worker_guard = WorkerGuard::new(&shared, attempt);
    let mut tunnel = match connect(&config, &tls) {
        Ok(tunnel) => tunnel,
        Err(ConnectError::Auth(code)) => {
            let (new_pause, pause) = {
                let mut inner = lock(&shared.inner);
                let new_pause = inner.pool.connect_auth_rejected_with_jitter(
                    Instant::now(),
                    attempt,
                    code,
                    random_unit(),
                );
                inner.recovery_log_pending = true;
                let pause = inner.pool.auth_pause();
                shared.notify_change(&mut inner);
                (new_pause, pause)
            };
            if new_pause {
                log::error!(
                    "hub authentication rejected (HTTP {code}); pausing new connects for {pause:?}"
                );
            }
            return;
        }
        Err(error @ ConnectError::Timeout) | Err(error @ ConnectError::Failed(_)) => {
            fail_connect(&shared, config.as_ref(), attempt, &error);
            return;
        }
    };

    let closer = tunnel.closer();
    let blocked_now = (blocked)();
    let now = Instant::now();
    {
        let mut inner = lock(&shared.inner);
        if inner.stopping
            || inner.blocked
            || blocked_now
            || stop.is_set()
            || !inner.pool.can_accept_idle(now)
        {
            inner.pool.connect_cancelled(now, attempt);
            shared.notify_change(&mut inner);
            return;
        }
        if !inner.pool.connect_succeeded(now, attempt) {
            shared.notify_change(&mut inner);
            return;
        }
        inner.idle.insert(
            attempt.id(),
            IdleTunnel {
                closer,
                started: now,
            },
        );
        shared.notify_change(&mut inner);
    }

    let reading = Instant::now();
    let result = tunnel.read_command(idle_timeout);
    let command = classify_idle_read(result, reading.elapsed(), idle_timeout);
    let blocked_now = (blocked)();
    let now = Instant::now();
    let mut inner = lock(&shared.inner);
    let Some(idle) = inner.idle.remove(&attempt.id()) else {
        return;
    };
    let own_close = inner.stopping || inner.blocked || blocked_now || stop.is_set();
    let auth_paused = inner.pool.phase == PoolPhase::AuthPaused
        || inner.pool.auth_until.is_some_and(|until| now < until);
    let lived = now.saturating_duration_since(idle.started);
    let short_lived = lived < inner.pool.short_lifetime;
    let refused = command == IdleCommand::Refused;
    let failed = !own_close
        && !auth_paused
        && short_lived
        && (!refused || inner.pool.is_pending(attempt.id()));
    let lost = !own_close && !auth_paused && !failed && (refused || command == IdleCommand::Lost);
    let command = match command {
        IdleCommand::Command(bytes) if !own_close => Some(bytes),
        _ => None,
    };
    if let Some(bytes) = command {
        let proven = inner.pool.command_received_for(now, attempt.id());
        let held = inner.pool.hold_for_answer(now);
        let recovered = note_good_tunnel(&mut inner, proven);
        shared.notify_change(&mut inner);
        drop(inner);
        if recovered {
            log::info!("hub tunnel connected after recovery");
        }
        let _active_guard = ActiveGuard::new(&shared);
        let judged = Cell::new(false);
        (handle)(&mut tunnel, &bytes, &|verdict| {
            if judged.replace(true) {
                return;
            }
            let warning = {
                let mut inner = lock(&shared.inner);
                inner
                    .pool
                    .command_judged(Instant::now(), verdict, held, lived, random_unit());
                shared.notify_change(&mut inner);
                inner.pool.take_loss_warning()
            };
            if let Some(bound) = warning {
                log::warn!(
                    "hub keeps sending invalid commands; waiting up to {bound:?} before the next connect"
                );
            }
        });
    } else {
        let proven = if lost {
            inner
                .pool
                .idle_lost_for(now, Some(attempt.id()), lived, random_unit())
        } else {
            inner.pool.idle_ended_for(now, Some(attempt.id()))
        };
        let recovered = note_good_tunnel(&mut inner, proven);
        let loss_warning = inner.pool.take_loss_warning();
        let failure = if failed {
            let delay = inner
                .pool
                .short_idle_failed_for(now, attempt.id(), random_factor());
            note_connect_failure(
                &mut inner,
                now,
                "hub tunnel ended before a command".to_owned(),
                delay,
            )
        } else {
            None
        };
        shared.notify_change(&mut inner);
        drop(inner);
        if recovered {
            log::info!("hub tunnel connected after recovery");
        }
        if let Some(bound) = loss_warning {
            log::warn!(
                "hub keeps closing idle tunnels; waiting up to {bound:?} before the next connect"
            );
        }
        if let Some(event) = failure {
            log_connect_failure(event);
        }
    }
}

fn random_unit() -> f64 {
    let value = RandomState::new().build_hasher().finish();
    (value >> 11) as f64 / 9_007_199_254_740_992.0
}

fn random_factor() -> f64 {
    0.5 + random_unit() * 0.5
}

fn close_idle(shared: &Shared) {
    let closers = {
        let mut inner = lock(&shared.inner);
        let idle = std::mem::take(&mut inner.idle);
        let count = idle.len();
        let now = Instant::now();
        for id in idle.keys() {
            let _ = inner.pool.finish_idle(now, Some(*id), false);
        }
        if count > 0 {
            shared.notify_change(&mut inner);
        }
        idle.into_values()
            .map(|idle| idle.closer)
            .collect::<Vec<_>>()
    };
    for closer in closers {
        closer.close();
    }
}

fn set_blocked(shared: &Shared, blocked: bool) {
    let mut inner = lock(&shared.inner);
    if inner.blocked != blocked {
        inner.blocked = blocked;
        shared.notify_change(&mut inner);
    }
}

fn begin_shutdown(shared: &Shared) {
    {
        let mut inner = lock(&shared.inner);
        inner.stopping = true;
        inner.blocked = true;
        shared.notify_change(&mut inner);
    }
    close_idle(shared);
}

fn wait_changed(shared: &Shared, generation: u64, next: Option<Instant>) {
    let mut inner = lock(&shared.inner);
    if inner.generation != generation {
        return;
    }
    let now = Instant::now();
    let timeout = match next {
        Some(deadline) => deadline.saturating_duration_since(now).min(CONTROL_WAIT),
        None => CONTROL_WAIT,
    };
    if timeout.is_zero() {
        return;
    }
    let started = Instant::now();
    loop {
        if inner.generation != generation {
            return;
        }
        let elapsed = started.elapsed();
        if elapsed >= timeout {
            return;
        }
        let remaining = timeout.saturating_sub(elapsed);
        match shared.changed.wait_timeout(inner, remaining) {
            Ok((next_inner, result)) => {
                inner = next_inner;
                if result.timed_out() {
                    return;
                }
            }
            Err(poisoned) => {
                let (next_inner, result) = poisoned.into_inner();
                inner = next_inner;
                if result.timed_out() {
                    return;
                }
            }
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
