use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use jiff::{Timestamp, civil::Date, tz::TimeZone};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::health::read_small;
use crate::heartbeat::random_fraction;

const REASON_OWNER: u8 = 1;
const REASON_DAILY: u8 = 2;
const REASON_MONTHLY: u8 = 4;
const REASON_OUTSIDE: u8 = 8;
const REASON_STATE: u8 = 16;
const REASON_RETURNING: u8 = 32;
const RETURN_SPREAD: Duration = Duration::from_secs(60);
const FLUSH_INTERVAL: Duration = Duration::from_secs(60);
const FLUSH_RETRY: Duration = Duration::from_secs(10);
const FLUSH_BYTES: u64 = 1_000_000_000;
const MAX_DAYS: usize = 64;
const MINUTES_PER_DAY: u32 = 24 * 60;
pub const PAUSE_FILE: &str = "paused";
pub const BYTES_PER_GB: f64 = 1_000_000_000.0;
const USAGE_FILE: &str = "usage.json";

pub trait Clock: Send + Sync {
    fn now(&self) -> Timestamp;

    fn instant(&self) -> Instant {
        Instant::now()
    }

    fn random(&self) -> f64 {
        random_fraction()
    }
}

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }
}

#[derive(Clone)]
pub struct ManualClock {
    now: Arc<Mutex<Timestamp>>,
    instant: Arc<Mutex<Instant>>,
    random: Arc<Mutex<f64>>,
}

impl ManualClock {
    pub fn new(now: Timestamp) -> Self {
        Self {
            now: Arc::new(Mutex::new(now)),
            instant: Arc::new(Mutex::new(Instant::now())),
            random: Arc::new(Mutex::new(0.0)),
        }
    }

    pub fn set(&self, now: Timestamp) {
        *lock(&self.now) = now;
    }

    pub fn set_random(&self, random: f64) {
        *lock(&self.random) = random;
    }

    pub fn advance(&self, duration: Duration) {
        let mut instant = lock(&self.instant);
        if let Some(next) = (*instant).checked_add(duration) {
            *instant = next;
        }
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Timestamp {
        *lock(&self.now)
    }

    fn instant(&self) -> Instant {
        *lock(&self.instant)
    }

    fn random(&self) -> f64 {
        *lock(&self.random)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub start: u32,
    pub end: u32,
}

impl Window {
    pub const fn new(start: u32, end: u32) -> Self {
        Self { start, end }
    }

    pub fn contains(&self, minute: u32) -> bool {
        self.start != self.end
            && ((self.start < self.end && minute >= self.start && minute < self.end)
                || (self.start > self.end && (minute >= self.start || minute < self.end)))
    }
}

pub fn parse_active_hours(raw: &str) -> Result<Vec<Window>, String> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut windows = Vec::new();
    for item in raw.split(',').map(str::trim) {
        let Some((start, end)) = item.split_once('-') else {
            return Err(format!("invalid active-hours window: {item}"));
        };
        let window = Window::new(parse_clock(start)?, parse_clock(end)?);
        if window.start % MINUTES_PER_DAY == window.end % MINUTES_PER_DAY
            && window != Window::new(0, MINUTES_PER_DAY)
        {
            return Err(format!(
                "active-hours window {item} is empty; use 00:00-24:00 for the whole day"
            ));
        }
        windows.push(window);
    }
    Ok(windows)
}

fn parse_clock(value: &str) -> Result<u32, String> {
    let value = value.trim();
    let mut parts = value.split(':');
    let (Some(hour), Some(minute), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(format!("invalid clock value: {value}"));
    };
    let (hour, minute) = (parse_part(hour, value)?, parse_part(minute, value)?);
    if hour > 24 || minute > 59 || (hour == 24 && minute != 0) {
        return Err(format!("invalid clock value: {value}"));
    }
    Ok(hour * 60 + minute)
}

fn parse_part(part: &str, value: &str) -> Result<u32, String> {
    if part.len() != 2 || !part.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("invalid clock value: {value}"));
    }
    part.parse::<u32>()
        .map_err(|_| format!("invalid clock value: {value}"))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageSnapshot {
    pub day: String,
    pub day_bytes: u64,
    pub month: String,
    pub month_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseReason {
    Owner,
    StateUnwritable,
    DailyQuota,
    MonthlyQuota,
    OutsideHours,
    Returning,
}

impl PauseReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::DailyQuota => "daily_quota",
            Self::MonthlyQuota => "monthly_quota",
            Self::OutsideHours => "outside_hours",
            Self::StateUnwritable => "state_unwritable",
            Self::Returning => "returning",
        }
    }
}

pub struct Usage {
    daily_limit_gb: f64,
    monthly_limit_gb: f64,
    windows: Vec<Window>,
    timezone: TimeZone,
    state_dir: PathBuf,
    usage_path: PathBuf,
    pause_path: PathBuf,
    clock: Arc<dyn Clock>,
    reasons: AtomicU8,
    state: Mutex<State>,
    write_lock: Mutex<()>,
    memory_only: bool,
}

struct State {
    days: BTreeMap<String, u64>,
    unflushed: u64,
    last_attempt: Instant,
    flush_failed: bool,
    return_spread: bool,
    return_at: Option<Instant>,
}

impl Usage {
    pub fn open(config: &Config) -> io::Result<Self> {
        Self::open_at(config, SystemClock)
    }

    pub fn peek(config: &Config) -> io::Result<(Self, Option<io::Error>)> {
        let (days, error) = match read_days(&config.state_dir.join(USAGE_FILE)) {
            Ok(days) => (days, None),
            Err(error) => (BTreeMap::new(), Some(error)),
        };
        let unreadable = error
            .as_ref()
            .is_some_and(|error| error.kind() != io::ErrorKind::InvalidData);
        let mut usage = Self::with_days(config, SystemClock, days, unreadable)?;
        usage.memory_only = true;
        usage.tick();
        Ok((usage, error))
    }

    fn with_days(
        config: &Config,
        clock: impl Clock + 'static,
        days: BTreeMap<String, u64>,
        unreadable: bool,
    ) -> io::Result<Self> {
        let windows = parse_active_hours(&config.active_hours)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let zone_name = if config.tz.trim().is_empty() {
            "UTC"
        } else {
            config.tz.trim()
        };
        let timezone = TimeZone::get(zone_name)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
        let state_dir = config.state_dir.clone();
        let usage_path = state_dir.join(USAGE_FILE);
        let pause_path = state_dir.join(PAUSE_FILE);
        let start = clock.instant();
        Ok(Self {
            daily_limit_gb: config.daily_limit_gb,
            monthly_limit_gb: config.monthly_limit_gb,
            windows,
            timezone,
            state_dir,
            usage_path,
            pause_path,
            clock: Arc::new(clock),
            reasons: AtomicU8::new(0),
            state: Mutex::new(State {
                days,
                unflushed: 0,
                last_attempt: start,
                flush_failed: unreadable,
                return_spread: false,
                return_at: None,
            }),
            write_lock: Mutex::new(()),
            memory_only: unreadable,
        })
    }

    pub fn open_at(config: &Config, clock: impl Clock + 'static) -> io::Result<Self> {
        let loaded = load_days(
            &config.state_dir.join(USAGE_FILE),
            &config.state_dir.join("usage.json.bad"),
        );
        let (days, load_error) = match loaded {
            Ok(days) => (days, None),
            Err(error) => (BTreeMap::new(), Some(error)),
        };
        let usage = Self::with_days(config, clock, days, load_error.is_some())?;
        if let Some(error) = load_error {
            if usage.has_limit() {
                return Err(io::Error::other(format!(
                    "cannot read usage state in {}: {error}",
                    usage.state_dir.display()
                )));
            }
            log::warn!(
                "could not read usage state in {}: {error}",
                usage.state_dir.display()
            );
            let now = usage.clock.now();
            let mut state = lock(&usage.state);
            usage.refresh(&mut state, now);
            drop(state);
            return Ok(usage);
        }
        let result = usage.flush();
        if let Err(error) = result {
            if usage.has_limit() {
                return Err(io::Error::other(format!(
                    "cannot write usage state in {}: {error}",
                    usage.state_dir.display()
                )));
            }
            log::warn!(
                "could not write usage state in {}: {error}",
                usage.state_dir.display()
            );
        }
        Ok(usage)
    }

    pub fn add(&self, bytes: u64) {
        let mut state = lock(&self.state);
        let now = self.clock.now();
        let key = date_key(now.to_zoned_datetime(self.timezone.clone()).date());
        {
            let entry = state.days.entry(key.clone()).or_insert(0);
            *entry = entry.saturating_add(bytes);
        }
        state.unflushed = state.unflushed.saturating_add(bytes);
        prune(&mut state.days, Some(key.as_str()));
        self.refresh(&mut state, now);
    }

    pub fn tick(&self) {
        // A write takes long on a slow disk. Whoever finds one running leaves the rest to a later tick.
        let writer = match self.write_lock.try_lock() {
            Ok(writer) => Some(writer),
            Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        };
        let instant = self.clock.instant();
        let due = {
            let mut state = lock(&self.state);
            let now = self.clock.now();
            self.refresh(&mut state, now);
            self.due(&state, instant)
        };
        if let Some(writer) = writer
            && due
            && let Err(error) = self.write(&writer, instant)
        {
            log::warn!("could not flush usage counters: {error}");
        }
    }

    pub fn is_blocked(&self) -> bool {
        self.reasons.load(Ordering::Acquire) != 0
    }

    pub fn blocked(&self) -> Option<PauseReason> {
        reasons_from_bits(self.reasons.load(Ordering::Acquire)).next()
    }

    pub fn reasons(&self) -> Vec<PauseReason> {
        reasons_from_bits(self.reasons.load(Ordering::Acquire)).collect()
    }

    pub fn snapshot(&self) -> UsageSnapshot {
        let state = lock(&self.state);
        let date = self
            .clock
            .now()
            .to_zoned_datetime(self.timezone.clone())
            .date();
        let (day_bytes, month_bytes) = day_month_bytes(&state.days, date);
        UsageSnapshot {
            day: date_key(date),
            day_bytes,
            month: date_key(date).chars().take(7).collect::<String>(),
            month_bytes,
        }
    }

    pub fn flush(&self) -> io::Result<()> {
        self.write(&lock(&self.write_lock), self.clock.instant())
    }

    fn write(&self, _writer: &MutexGuard<'_, ()>, instant: Instant) -> io::Result<()> {
        if self.memory_only {
            return Err(io::Error::other("usage state is unreadable"));
        }
        let (days, dirty) = {
            let state = lock(&self.state);
            (state.days.clone(), state.unflushed)
        };
        let result = write_days(&self.state_dir, &self.usage_path, &days);
        let mut state = lock(&self.state);
        if result.is_ok() {
            state.unflushed = state.unflushed.saturating_sub(dirty);
        }
        state.flush_failed = result.is_err();
        state.last_attempt = instant;
        let now = self.clock.now();
        self.refresh(&mut state, now);
        result
    }

    fn due(&self, state: &State, now: Instant) -> bool {
        if self.memory_only {
            return false;
        }
        let elapsed = now.saturating_duration_since(state.last_attempt);
        if state.flush_failed {
            return elapsed >= FLUSH_RETRY;
        }
        state.unflushed > 0 && (state.unflushed >= FLUSH_BYTES || elapsed >= FLUSH_INTERVAL)
    }

    fn refresh(&self, state: &mut State, now: Timestamp) {
        let zoned = now.to_zoned_datetime(self.timezone.clone());
        let (day_bytes, month_bytes) = day_month_bytes(&state.days, zoned.date());
        let minute = zoned.hour() as u32 * 60 + zoned.minute() as u32;
        let outside =
            !self.windows.is_empty() && !self.windows.iter().any(|window| window.contains(minute));
        let unwritable = state.flush_failed && self.has_limit();
        let checks = [
            (self.pause_path.try_exists().unwrap_or(true), REASON_OWNER),
            (quota_reached(day_bytes, self.daily_limit_gb), REASON_DAILY),
            (
                quota_reached(month_bytes, self.monthly_limit_gb),
                REASON_MONTHLY,
            ),
            (outside, REASON_OUTSIDE),
            (unwritable, REASON_STATE),
        ];
        let mut bits = 0;
        for (enabled, mask) in checks {
            if enabled {
                bits |= mask;
            }
        }
        if bits & REASON_OWNER != 0 {
            state.return_spread = false;
            state.return_at = None;
        } else if bits & (REASON_DAILY | REASON_MONTHLY | REASON_OUTSIDE) != 0 {
            state.return_spread = true;
            state.return_at = None;
        } else if bits == 0 && state.return_spread {
            let instant = self.clock.instant();
            let wait = RETURN_SPREAD.mul_f64(self.clock.random().clamp(0.0, 1.0));
            let at = *state.return_at.get_or_insert(later(instant, wait));
            if instant < at {
                bits = REASON_RETURNING;
            } else {
                state.return_spread = false;
                state.return_at = None;
            }
        }
        self.reasons.store(bits, Ordering::Release);
    }

    fn has_limit(&self) -> bool {
        self.daily_limit_gb > 0.0 && self.daily_limit_gb.is_finite()
            || self.monthly_limit_gb > 0.0 && self.monthly_limit_gb.is_finite()
    }
}

fn load_days(usage_path: &Path, bad_path: &Path) -> io::Result<BTreeMap<String, u64>> {
    match read_days(usage_path) {
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            damaged(usage_path, bad_path, &error.to_string())
        }
        result => result,
    }
}

fn read_days(usage_path: &Path) -> io::Result<BTreeMap<String, u64>> {
    let data = match read_small(usage_path) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(BTreeMap::new());
        }
        Err(error) => return Err(error),
    };
    let mut days = match serde_json::from_slice::<BTreeMap<String, u64>>(&data) {
        Ok(days) => days,
        Err(_) => return Err(invalid_data("invalid usage file")),
    };
    let valid = days
        .keys()
        .all(|key| key.len() == 10 && key.parse::<Date>().is_ok());
    if !valid {
        return Err(invalid_data("invalid usage dates"));
    }
    prune(&mut days, None);
    Ok(days)
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn damaged(usage_path: &Path, bad_path: &Path, message: &str) -> io::Result<BTreeMap<String, u64>> {
    if let Err(error) = fs::rename(usage_path, bad_path) {
        log::warn!(
            "could not keep damaged usage file {} aside as {}: {error}",
            usage_path.display(),
            bad_path.display()
        );
        return Err(error);
    }
    log::warn!(
        "keeping damaged usage file {} aside as {}: {message}",
        usage_path.display(),
        bad_path.display()
    );
    Ok(BTreeMap::new())
}

fn prune(days: &mut BTreeMap<String, u64>, current: Option<&str>) {
    while days.len() > MAX_DAYS {
        let remove = days.keys().find_map(|key| {
            if Some(key.as_str()) == current {
                None
            } else {
                Some((*key).clone())
            }
        });
        let Some(remove) = remove else {
            break;
        };
        days.remove(&remove);
    }
}

fn write_days(state_dir: &Path, usage_path: &Path, days: &BTreeMap<String, u64>) -> io::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let data = serde_json::to_vec(days).map_err(io::Error::other)?;
    fs::create_dir_all(state_dir)?;
    let temporary = usage_path.with_file_name("usage.json.tmp");
    let mut options = fs::OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&temporary)?;
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(&data)?;
    file.sync_all()?;
    fs::rename(&temporary, usage_path)?;
    #[cfg(unix)]
    fs::File::open(state_dir)?.sync_all()?;
    Ok(())
}

fn date_key(date: Date) -> String {
    format!(
        "{:04}-{:02}-{:02}",
        date.year().max(0),
        date.month(),
        date.day()
    )
}

fn day_month_bytes(days: &BTreeMap<String, u64>, date: Date) -> (u64, u64) {
    let day_bytes = days.get(&date_key(date)).copied().unwrap_or(0);
    let month = date_key(date).chars().take(7).collect::<String>();
    let month_bytes = days
        .iter()
        .filter(|(key, _)| key.starts_with(&month))
        .map(|(_, bytes)| *bytes)
        .fold(0, u64::saturating_add);
    (day_bytes, month_bytes)
}

fn later(instant: Instant, wait: Duration) -> Instant {
    instant.checked_add(wait).unwrap_or(instant)
}

fn quota_reached(bytes: u64, limit: f64) -> bool {
    limit > 0.0 && limit.is_finite() && bytes as f64 >= limit * BYTES_PER_GB
}

fn reasons_from_bits(bits: u8) -> impl Iterator<Item = PauseReason> {
    [
        (REASON_OWNER, PauseReason::Owner),
        (REASON_STATE, PauseReason::StateUnwritable),
        (REASON_DAILY, PauseReason::DailyQuota),
        (REASON_MONTHLY, PauseReason::MonthlyQuota),
        (REASON_OUTSIDE, PauseReason::OutsideHours),
        (REASON_RETURNING, PauseReason::Returning),
    ]
    .into_iter()
    .filter(move |(mask, _)| bits & mask != 0)
    .map(|(_, reason)| reason)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::mpsc;
    use std::thread;

    use super::*;

    #[test]
    fn a_tick_does_not_wait_for_a_running_write_and_no_byte_stays_unwritten() {
        const WAIT: Duration = Duration::from_secs(5);
        let folder = tempfile::tempdir().unwrap();
        let (config, _) = Config::from_lookup(&|name| match name {
            "DONOR_TOKEN" => Some("test-token".into()),
            "STATE_DIR" => Some(folder.path().into()),
            _ => None,
        })
        .unwrap();
        let clock = ManualClock::new("2026-01-01T12:00:00Z".parse().unwrap());
        let usage = Arc::new(Usage::open_at(&config, clock.clone()).unwrap());
        let written = || {
            read_days(&usage.usage_path)
                .unwrap()
                .get("2026-01-01")
                .copied()
        };
        let start = |action: fn(&Usage)| {
            let (done, ended) = mpsc::channel();
            let usage = Arc::clone(&usage);
            thread::spawn(move || {
                action(&usage);
                done.send(()).unwrap();
            });
            ended
        };

        usage.add(5);
        clock.advance(FLUSH_INTERVAL);
        let running = lock(&usage.write_lock);
        for _ in 0..8 {
            start(Usage::tick).recv_timeout(WAIT).unwrap();
        }
        let at_the_stop = start(|usage| usage.flush().unwrap());
        assert!(
            at_the_stop
                .recv_timeout(Duration::from_millis(100))
                .is_err()
        );
        usage.add(7);
        assert_eq!(written(), None);
        drop(running);
        at_the_stop.recv_timeout(WAIT).unwrap();
        assert_eq!(written(), Some(12));

        usage.add(1);
        clock.advance(FLUSH_INTERVAL);
        let running = lock(&usage.write_lock);
        usage.tick();
        lock(&usage.state).flush_failed = true;
        drop(running);
        usage.tick();
        assert_eq!(written(), Some(13));
        assert_eq!(lock(&usage.state).unflushed, 0);
    }
}
