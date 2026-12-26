use std::borrow::Borrow;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::catalog::state::Publish;
use crate::health::Status;
use crate::hub::http::{Heartbeat, HeartbeatReply, HubError};
use crate::shutdown::Stop;

const DEFAULT_RTT_MS: f64 = 20.0;
const WAIT_SLICE: Duration = Duration::from_secs(1);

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

pub struct HeartbeatCtx<'a> {
    pub send: &'a dyn Fn(&Heartbeat, Option<&Publish>) -> Result<HeartbeatReply, HubError>,
    pub rtt: &'a dyn Fn() -> Result<f64, HubError>,
    pub publish: &'a dyn Fn() -> Option<Publish>,
    pub usage_blocked: &'a dyn Fn() -> Option<String>,
    pub usage_tick: &'a dyn Fn(),
    pub active_streams: &'a dyn Fn() -> usize,
    pub counts: &'a dyn Fn() -> (usize, usize),
    pub observed_mbps: &'a dyn Fn() -> Option<f64>,
    pub auth_ok: &'a dyn Fn(),
    pub auth_rejected: &'a dyn Fn(u16),
    pub stop: &'a Stop,
    pub wake: &'a dyn Fn(Duration) -> bool,
    pub status_writer: &'a dyn Fn(&Status),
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
        if let Some(paused) = &self.paused {
            if paused.hash == publish.sha256 && now < paused.retry_after {
                return false;
            }
        }
        let changed = match &self.last_sent_hash {
            Some(hash) => hash.as_str() != publish.sha256.as_str(),
            None => true,
        };
        let refresh_due = match self.last_sent_at {
            Some(sent) => now.saturating_duration_since(sent) >= refresh_interval,
            None => true,
        };
        let paused_due = self.paused.as_ref().is_some_and(|paused| {
            paused.hash == publish.sha256 && now >= paused.retry_after
        });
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

#[derive(Debug, Default)]
struct BeatUpdate {
    republish: bool,
}

struct LoopState {
    catalog: CatalogSend,
    last_rtt_ms: f64,
    last_heartbeat_ok: Option<u64>,
    scanning: bool,
    last_attempt: Option<Instant>,
    next_heartbeat: Instant,
    next_usage_tick: Instant,
    next_status: Instant,
    blocked: Option<String>,
    active_since: u64,
    started_at: u64,
    error_retry_at: Option<Instant>,
}

impl LoopState {
    fn new(ctx: &HeartbeatCtx<'_>, started: Instant) -> Self {
        Self {
            catalog: CatalogSend::new(),
            last_rtt_ms: DEFAULT_RTT_MS,
            last_heartbeat_ok: None,
            scanning: true,
            last_attempt: None,
            next_heartbeat: started,
            next_usage_tick: later(started, period(ctx.settings.usage_tick_interval)),
            next_status: started,
            blocked: (ctx.usage_blocked)(),
            active_since: ctx.started_at,
            started_at: ctx.started_at,
            error_retry_at: None,
        }
    }

    fn write_status(&self, ctx: &HeartbeatCtx<'_>) {
        let observed = match observed_mbps(ctx) {
            Some(value) => value,
            None => 0.0,
        };
        let (movies, tv) = (ctx.counts)();
        let status = Status {
            written_at: unix_now(),
            started_at: self.started_at,
            active_since: self.active_since,
            last_heartbeat_ok: self.last_heartbeat_ok,
            interval_sec: ctx.settings.heartbeat_interval.as_secs(),
            blocked: self.blocked.clone(),
            active_streams: count_u64((ctx.active_streams)()),
            observed_mbps: observed,
            movies: count_u64(movies),
            tv: count_u64(tv),
            version: env!("CARGO_PKG_VERSION").to_owned(),
        };
        (ctx.status_writer)(&status);
    }

    fn refresh_blocked(&mut self, ctx: &HeartbeatCtx<'_>, now: Instant) {
        let blocked = (ctx.usage_blocked)();
        if blocked == self.blocked {
            return;
        }
        if self.blocked.is_some() && blocked.is_none() {
            self.active_since = unix_now();
            self.next_heartbeat = now;
            self.error_retry_at = None;
        }
        self.blocked = blocked;
        self.write_status(ctx);
        self.next_status = later(Instant::now(), period(ctx.settings.status_interval));
    }

    fn heartbeat_deadline(&self, ctx: &HeartbeatCtx<'_>) -> Instant {
        let mut deadline = self.next_heartbeat;
        if let Some(last) = self.last_attempt {
            let earliest = later(last, ctx.settings.min_heartbeat_gap);
            if earliest > deadline {
                deadline = earliest;
            }
        }
        if let Some(retry) = self.error_retry_at {
            if retry > deadline {
                deadline = retry;
            }
        }
        deadline
    }
}

pub fn run<'a, C>(ctx: C)
where
    C: Borrow<HeartbeatCtx<'a>>,
{
    run_inner(ctx.borrow());
}

fn run_inner(ctx: &HeartbeatCtx<'_>) {
    let started = Instant::now();
    let mut state = LoopState::new(ctx, started);
    state.write_status(ctx);
    state.next_status = later(Instant::now(), period(ctx.settings.status_interval));
    loop {
        if ctx.stop.is_set() {
            break;
        }
        let now = Instant::now();
        state.refresh_blocked(ctx, now);
        if now >= state.next_usage_tick {
            (ctx.usage_tick)();
            state.next_usage_tick = later(Instant::now(), period(ctx.settings.usage_tick_interval));
            state.refresh_blocked(ctx, Instant::now());
        }
        if ctx.stop.is_set() {
            break;
        }
        let now = Instant::now();
        if now >= state.next_status {
            state.write_status(ctx);
            state.next_status = later(Instant::now(), period(ctx.settings.status_interval));
        }
        state.refresh_blocked(ctx, now);
        if ctx.stop.is_set() {
            break;
        }
        if state.blocked.is_none() && Instant::now() >= state.heartbeat_deadline(ctx) {
            perform_beat(ctx, &mut state);
        }
        if ctx.stop.is_set() {
            break;
        }
        let now = Instant::now();
        let mut wait = WAIT_SLICE;
        if state.blocked.is_none() {
            wait = wait.min(
                state
                    .heartbeat_deadline(ctx)
                    .saturating_duration_since(now),
            );
        }
        wait = wait.min(state.next_usage_tick.saturating_duration_since(now));
        wait = wait.min(state.next_status.saturating_duration_since(now));
        if wait.is_zero() {
            wait = Duration::from_millis(1);
        }
        let woke = (ctx.wake)(wait);
        if woke {
            let now = Instant::now();
            let deferred = state
                .error_retry_at
                .is_some_and(|deadline| now < deadline);
            if !deferred {
                state.next_heartbeat = now;
            }
        }
    }
}

fn perform_beat(ctx: &HeartbeatCtx<'_>, state: &mut LoopState) {
    match (ctx.rtt)() {
        Ok(value) => state.last_rtt_ms = value,
        Err(error) => log::debug!("Health RTT probe failed: {error}"),
    }
    if ctx.stop.is_set() {
        return;
    }
    state.refresh_blocked(ctx, Instant::now());
    if state.blocked.is_some() || ctx.stop.is_set() {
        return;
    }
    let current = (ctx.publish)();
    if current.is_some() {
        state.scanning = false;
    }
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
        scanning: state.scanning,
        observed_mbps: observed,
    };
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
        Ok(update) => {
            state.last_heartbeat_ok = Some(unix_now());
            state.error_retry_at = None;
            state.next_heartbeat = if update.republish {
                finished
            } else {
                later(finished, period(ctx.settings.heartbeat_interval))
            };
        }
        Err(error) => {
            if let HubError::Auth(code) = &error {
                if *code == 401 || *code == 403 {
                    (ctx.auth_rejected)(*code);
                }
            }
            log::warn!("Heartbeat failed: {error}");
            let next = later(finished, period(ctx.settings.heartbeat_interval));
            state.next_heartbeat = next;
            state.error_retry_at = Some(next);
        }
    }
}

fn send_with_retry(
    ctx: &HeartbeatCtx<'_>,
    catalog: &mut CatalogSend,
    heartbeat: &Heartbeat,
    publish: Option<Publish>,
    retry: Duration,
) -> Result<BeatUpdate, HubError> {
    let result = (ctx.send)(heartbeat, publish.as_ref());
    match result {
        Ok(reply) => Ok(apply_reply(ctx, catalog, publish, reply, retry)),
        Err(error) => {
            if publish.is_some() && publish_changed(&error) {
                let fresh = (ctx.publish)();
                let retry_result = (ctx.send)(heartbeat, fresh.as_ref());
                return match retry_result {
                    Ok(reply) => Ok(apply_reply(ctx, catalog, fresh, reply, retry)),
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
) -> BeatUpdate {
    (ctx.auth_ok)();
    let now = Instant::now();
    match publish {
        Some(publish) => {
            if reply.paused {
                catalog.mark_paused(publish.sha256.as_str(), now, retry);
            } else {
                catalog.mark_sent(publish.sha256.as_str(), now);
            }
            BeatUpdate::default()
        }
        None => BeatUpdate {
            republish: !reply.paused && catalog.clear_paused(),
        },
    }
}

fn publish_changed(error: &HubError) -> bool {
    match error {
        HubError::Transport(message) => {
            message.contains("publish file") || message.contains("retry publish")
        }
        _ => false,
    }
}

fn observed_mbps(ctx: &HeartbeatCtx<'_>) -> Option<f64> {
    let observed = (ctx.observed_mbps)()?;
    if ctx.settings.rate_limit_enabled && ctx.settings.pledged_mbps > 0.0 {
        let capped = observed.min(ctx.settings.pledged_mbps);
        Some((capped * 100.0).round() / 100.0)
    } else {
        Some(observed)
    }
}

fn unix_now() -> u64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs(),
        Err(_) => 0,
    }
}

fn count_u64(value: usize) -> u64 {
    match u64::try_from(value) {
        Ok(value) => value,
        Err(_) => u64::MAX,
    }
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
