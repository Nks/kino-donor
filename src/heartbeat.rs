use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::catalog::state::Publish;
use crate::health::Status;
use crate::hub::http::{Heartbeat, HeartbeatReply, HubError};
use crate::shutdown::Stop;
use crate::usage::PauseReason;

const DEFAULT_RTT_MS: f64 = 20.0;
const FAILURE_SPREAD: f64 = 0.2;
const WAIT_SLICE: Duration = Duration::from_secs(1);
const BLOCKED_WAIT_SLICE: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy)]
pub struct HeartbeatSettings {
    pub pledged_mbps: f64,
    pub rate_limit_enabled: bool,
    pub heartbeat_interval: Duration,
    pub catalog_refresh_interval: Duration,
    pub paused_catalog_retry: Duration,
    pub usage_tick_interval: Duration,
    pub status_interval: Duration,
    pub min_heartbeat_gap: Duration,
}

impl Default for HeartbeatSettings {
    fn default() -> Self {
        Self {
            pledged_mbps: 300.0,
            rate_limit_enabled: true,
            heartbeat_interval: Duration::from_secs(60),
            catalog_refresh_interval: Duration::from_secs(86_400),
            paused_catalog_retry: Duration::from_secs(600),
            usage_tick_interval: Duration::from_secs(5),
            status_interval: Duration::from_secs(30),
            min_heartbeat_gap: Duration::from_secs(1),
        }
    }
}

pub type SendHandler =
    dyn Fn(&Heartbeat, Option<&Publish>) -> Result<HeartbeatReply, HubError> + Send + Sync;
pub type RttHandler = dyn Fn() -> Result<f64, HubError> + Send + Sync;
pub type PublishHandler = dyn Fn() -> Option<Publish> + Send + Sync;
pub type BlockedHandler = dyn Fn() -> Vec<PauseReason> + Send + Sync;
pub type TickHandler = dyn Fn() + Send + Sync;
pub type StreamsHandler = dyn Fn() -> usize + Send + Sync;
pub type CountsHandler = dyn Fn() -> (usize, usize) + Send + Sync;
pub type ObservedHandler = dyn Fn() -> Option<f64> + Send + Sync;
pub type RejectedHandler = dyn Fn(u16) + Send + Sync;
pub type WakeHandler = dyn Fn(Duration) -> bool + Send + Sync;
pub type StatusHandler = dyn Fn(&Status) + Send + Sync;
pub type RandomHandler = dyn Fn() -> f64 + Send + Sync;

#[derive(Debug)]
pub struct SharedHeartbeat {
    pub last_heartbeat_ok: AtomicU64,
    pub scanning: AtomicBool,
}

impl Default for SharedHeartbeat {
    fn default() -> Self {
        Self {
            last_heartbeat_ok: AtomicU64::new(0),
            scanning: AtomicBool::new(true),
        }
    }
}

impl SharedHeartbeat {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn last_heartbeat_ok(&self) -> Option<u64> {
        let value = self.last_heartbeat_ok.load(Ordering::Acquire);
        (value != 0).then_some(value)
    }

    pub fn mark_heartbeat_ok(&self) {
        self.last_heartbeat_ok
            .store(unix_now().max(1), Ordering::Release);
    }

    pub fn scanning(&self) -> bool {
        self.scanning.load(Ordering::Acquire)
    }

    pub fn finish_scan(&self) {
        self.scanning.store(false, Ordering::Release);
    }
}

#[derive(Clone, Copy)]
pub struct HeartbeatCtx<'a> {
    pub send: &'a SendHandler,
    pub rtt: &'a RttHandler,
    pub publish: &'a PublishHandler,
    pub usage_blocked: &'a BlockedHandler,
    pub usage_tick: &'a TickHandler,
    pub active_streams: &'a StreamsHandler,
    pub counts: &'a CountsHandler,
    pub observed_mbps: &'a ObservedHandler,
    pub auth_ok: &'a TickHandler,
    pub auth_rejected: &'a RejectedHandler,
    pub stop: &'a Stop,
    pub wake: &'a WakeHandler,
    pub status_writer: &'a StatusHandler,
    pub random: &'a RandomHandler,
    pub shared: &'a SharedHeartbeat,
    pub settings: HeartbeatSettings,
    pub started_at: u64,
}

#[derive(Debug, Default)]
pub struct CatalogSend {
    last_sent_hash: Option<String>,
    last_sent_at: Option<Instant>,
    paused: Option<PausedCatalog>,
}

#[derive(Debug)]
struct PausedCatalog {
    hash: String,
    retry_after: Instant,
}

impl CatalogSend {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot_for_heartbeat(
        &self,
        publish: Option<&Publish>,
        now: Instant,
        refresh_interval: Duration,
    ) -> Option<Publish> {
        let publish = publish?;
        if self.due(publish, now, refresh_interval) {
            Some(publish.clone())
        } else {
            None
        }
    }

    pub fn due(&self, publish: &Publish, now: Instant, refresh_interval: Duration) -> bool {
        if self
            .paused
            .as_ref()
            .is_some_and(|paused| paused.hash == publish.sha256 && now < paused.retry_after)
        {
            return false;
        }
        let changed = match &self.last_sent_hash {
            Some(hash) => hash.as_str() != publish.sha256.as_str(),
            None => true,
        };
        let refresh_due = match self.last_sent_at {
            Some(sent) => now.saturating_duration_since(sent) >= refresh_interval,
            None => true,
        };
        let paused_due = self
            .paused
            .as_ref()
            .is_some_and(|paused| paused.hash == publish.sha256 && now >= paused.retry_after);
        changed || refresh_due || paused_due
    }

    pub fn mark_sent(&mut self, sent_hash: &str, now: Instant) {
        self.last_sent_hash = Some(sent_hash.to_owned());
        self.last_sent_at = Some(now);
        self.paused = None;
    }

    pub fn mark_paused(&mut self, sent_hash: &str, now: Instant, retry: Duration) {
        self.paused = Some(PausedCatalog {
            hash: sent_hash.to_owned(),
            retry_after: later(now, retry),
        });
    }

    pub fn clear_paused(&mut self) -> bool {
        self.paused.take().is_some()
    }
}

struct HousekeepingState {
    blocked: Vec<PauseReason>,
    last_heartbeat_ok: Option<u64>,
    active_since: u64,
    started_at: u64,
    next_usage_tick: Instant,
    next_status: Instant,
}

impl HousekeepingState {
    fn new(ctx: &HeartbeatCtx<'_>, started: Instant) -> Self {
        Self {
            blocked: (ctx.usage_blocked)(),
            last_heartbeat_ok: ctx.shared.last_heartbeat_ok(),
            active_since: ctx.started_at,
            started_at: ctx.started_at,
            next_usage_tick: later(started, period(ctx.settings.usage_tick_interval)),
            next_status: later(started, period(ctx.settings.status_interval)),
        }
    }

    fn write_status(&self, ctx: &HeartbeatCtx<'_>) {
        let (movies, tv) = (ctx.counts)();
        let status = Status {
            written_at: unix_now(),
            started_at: self.started_at,
            active_since: self.active_since,
            last_heartbeat_ok: self.last_heartbeat_ok,
            interval_sec: ctx.settings.heartbeat_interval.as_secs(),
            blocked: self.blocked.clone(),
            active_streams: count_u64((ctx.active_streams)()),
            observed_mbps: observed_mbps(ctx).unwrap_or(0.0),
            movies: count_u64(movies),
            tv: count_u64(tv),
            version: env!("CARGO_PKG_VERSION").to_owned(),
        };
        (ctx.status_writer)(&status);
    }

    fn refresh(&mut self, ctx: &HeartbeatCtx<'_>) {
        let blocked = (ctx.usage_blocked)();
        let last_heartbeat_ok = ctx.shared.last_heartbeat_ok();
        if blocked == self.blocked && last_heartbeat_ok == self.last_heartbeat_ok {
            return;
        }
        if !self.blocked.is_empty() && blocked.is_empty() {
            self.active_since = unix_now();
        }
        self.blocked = blocked;
        self.last_heartbeat_ok = last_heartbeat_ok;
        self.write_status(ctx);
        self.next_status = later(Instant::now(), period(ctx.settings.status_interval));
    }
}

struct BeatState {
    catalog: CatalogSend,
    last_rtt_ms: f64,
    last_attempt: Option<Instant>,
    next_heartbeat: Instant,
    blocked: bool,
}

impl BeatState {
    fn new(started: Instant) -> Self {
        Self {
            catalog: CatalogSend::new(),
            last_rtt_ms: DEFAULT_RTT_MS,
            last_attempt: None,
            next_heartbeat: started,
            blocked: false,
        }
    }

    fn heartbeat_deadline(&self, ctx: &HeartbeatCtx<'_>) -> Instant {
        let mut deadline = self.next_heartbeat;
        if let Some(last) = self.last_attempt {
            let earliest = later(last, ctx.settings.min_heartbeat_gap);
            if earliest > deadline {
                deadline = earliest;
            }
        }
        deadline
    }
}

pub fn housekeeping(ctx: HeartbeatCtx<'_>) {
    let started = Instant::now();
    let mut state = HousekeepingState::new(&ctx, started);
    state.write_status(&ctx);
    state.next_status = later(Instant::now(), period(ctx.settings.status_interval));
    while !ctx.stop.is_set() {
        state.refresh(&ctx);
        let now = Instant::now();
        if now >= state.next_usage_tick {
            (ctx.usage_tick)();
            state.next_usage_tick = later(Instant::now(), period(ctx.settings.usage_tick_interval));
            state.refresh(&ctx);
        }
        if ctx.stop.is_set() {
            break;
        }
        let now = Instant::now();
        if now >= state.next_status {
            state.write_status(&ctx);
            state.next_status = later(Instant::now(), period(ctx.settings.status_interval));
        }
        let now = Instant::now();
        let wait = WAIT_SLICE
            .min(state.next_usage_tick.saturating_duration_since(now))
            .min(state.next_status.saturating_duration_since(now));
        if ctx.stop.wait(positive(wait)) {
            break;
        }
    }
}

pub fn beats(ctx: HeartbeatCtx<'_>) {
    let started = Instant::now();
    let mut state = BeatState::new(started);
    while !ctx.stop.is_set() {
        let now = Instant::now();
        if !(ctx.usage_blocked)().is_empty() {
            state.blocked = true;
        } else if state.blocked {
            state.blocked = false;
            state.next_heartbeat = now;
        }
        let mut performed = false;
        if !state.blocked && now >= state.heartbeat_deadline(&ctx) {
            perform_beat(&ctx, &mut state);
            performed = true;
        }
        if ctx.stop.is_set() {
            break;
        }
        if performed {
            continue;
        }
        let now = Instant::now();
        let wait = if state.blocked {
            BLOCKED_WAIT_SLICE
        } else {
            WAIT_SLICE.min(
                state
                    .heartbeat_deadline(&ctx)
                    .saturating_duration_since(now),
            )
        };
        let woke = (ctx.wake)(positive(wait));
        if woke && !ctx.stop.is_set() {
            state.next_heartbeat = Instant::now();
        }
    }
}

fn perform_beat(ctx: &HeartbeatCtx<'_>, state: &mut BeatState) {
    match (ctx.rtt)() {
        Ok(value) => state.last_rtt_ms = value,
        Err(error) => log::debug!("Health RTT probe failed: {error}"),
    }
    if ctx.stop.is_set() {
        return;
    }
    let scanning = ctx.shared.scanning();
    let current = if scanning { None } else { (ctx.publish)() };
    let observed = observed_mbps(ctx);
    let now = Instant::now();
    let sent = state.catalog.snapshot_for_heartbeat(
        current.as_ref(),
        now,
        ctx.settings.catalog_refresh_interval,
    );
    let heartbeat = Heartbeat {
        pledged_mbps: ctx.settings.pledged_mbps,
        rtt_ms: state.last_rtt_ms,
        scanning,
        observed_mbps: observed,
    };
    if ctx.stop.is_set() {
        return;
    }
    if !(ctx.usage_blocked)().is_empty() {
        state.blocked = true;
        return;
    }
    state.last_attempt = Some(Instant::now());
    let result = send_with_retry(
        ctx,
        &mut state.catalog,
        &heartbeat,
        sent,
        ctx.settings.paused_catalog_retry,
    );
    let finished = Instant::now();
    match result {
        Ok(republish) => {
            ctx.shared.mark_heartbeat_ok();
            state.next_heartbeat = if republish {
                finished
            } else {
                later(finished, period(ctx.settings.heartbeat_interval))
            };
        }
        Err(error) => {
            if let Some(code) = auth_rejection_code(&error) {
                (ctx.auth_rejected)(code);
            }
            log::warn!("Heartbeat failed: {error}");
            let interval = period(ctx.settings.heartbeat_interval);
            let spread = FAILURE_SPREAD * (ctx.random)().clamp(0.0, 1.0);
            state.next_heartbeat = later(finished, interval + interval.mul_f64(spread));
        }
    }
}

fn auth_rejection_code(error: &HubError) -> Option<u16> {
    match error {
        HubError::Auth(code) if *code == 401 || *code == 403 => Some(*code),
        _ => None,
    }
}

fn send_with_retry(
    ctx: &HeartbeatCtx<'_>,
    catalog: &mut CatalogSend,
    heartbeat: &Heartbeat,
    publish: Option<Publish>,
    retry: Duration,
) -> Result<bool, HubError> {
    let result = (ctx.send)(heartbeat, publish.as_ref());
    match result {
        Ok(reply) => Ok(apply_reply(
            ctx,
            catalog,
            publish,
            reply,
            retry,
            heartbeat.rtt_ms,
        )),
        Err(error) => {
            if publish.is_some() && matches!(&error, HubError::PublishChanged) {
                let fresh = (ctx.publish)();
                let retry_result = (ctx.send)(heartbeat, fresh.as_ref());
                return match retry_result {
                    Ok(reply) => Ok(apply_reply(
                        ctx,
                        catalog,
                        fresh,
                        reply,
                        retry,
                        heartbeat.rtt_ms,
                    )),
                    Err(retry_error) => Err(retry_error),
                };
            }
            Err(error)
        }
    }
}

fn apply_reply(
    ctx: &HeartbeatCtx<'_>,
    catalog: &mut CatalogSend,
    publish: Option<Publish>,
    reply: HeartbeatReply,
    retry: Duration,
    rtt_ms: f64,
) -> bool {
    (ctx.auth_ok)();
    let now = Instant::now();
    match publish {
        Some(publish) => {
            if reply.paused {
                catalog.mark_paused(publish.sha256.as_str(), now, retry);
                log::info!(
                    "Hub paused catalog ingest; deferring catalog resend for {}s",
                    retry.as_secs()
                );
            } else {
                catalog.mark_sent(publish.sha256.as_str(), now);
                log::info!(
                    "Published catalog ({} files, RTT {rtt_ms:.1} ms)",
                    publish.items
                );
            }
            false
        }
        None => {
            let unpaused = !reply.paused && catalog.clear_paused();
            if unpaused {
                log::info!("Hub unpaused catalog ingest; will republish catalog on next heartbeat");
            }
            unpaused
        }
    }
}

fn observed_mbps(ctx: &HeartbeatCtx<'_>) -> Option<f64> {
    let observed = (ctx.observed_mbps)()?;
    if ctx.settings.rate_limit_enabled && ctx.settings.pledged_mbps > 0.0 {
        let capped = observed.min(ctx.settings.pledged_mbps);
        Some(round_mbps(capped))
    } else {
        Some(observed)
    }
}

fn round_mbps(x: f64) -> f64 {
    format!("{x:.2}").parse().unwrap_or(x)
}

pub fn random_fraction() -> f64 {
    let value = RandomState::new().build_hasher().finish();
    (value >> 11) as f64 / 9_007_199_254_740_992.0
}

fn unix_now() -> u64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs(),
        Err(_) => 0,
    }
}

fn count_u64(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

fn later(now: Instant, duration: Duration) -> Instant {
    match now.checked_add(duration) {
        Some(value) => value,
        None => now,
    }
}

fn period(duration: Duration) -> Duration {
    if duration.is_zero() {
        Duration::from_millis(1)
    } else {
        duration
    }
}

fn positive(duration: Duration) -> Duration {
    duration.max(Duration::from_millis(1))
}
