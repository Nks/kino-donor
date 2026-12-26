use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use jiff::{Timestamp, civil::Date, tz::TimeZone};

use crate::config::Config;

const REASON_OWNER: u8 = 1;
const REASON_DAILY: u8 = 2;
const REASON_MONTHLY: u8 = 4;
const REASON_OUTSIDE: u8 = 8;
const REASON_STATE: u8 = 16;
const FLUSH_INTERVAL_SEC: i64 = 60;
const FLUSH_RETRY_SEC: i64 = 10;
const FLUSH_BYTES: u64 = 1_000_000_000;
const MAX_DAYS: usize = 64;

pub trait Clock: Send + Sync {
    fn now(&self) -> Timestamp;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }
}

#[derive(Clone)]
pub struct ManualClock {
    now: Arc<Mutex<Timestamp>>,
}

impl ManualClock {
    pub fn new(now: Timestamp) -> Self {
        Self {
            now: Arc::new(Mutex::new(now)),
        }
    }

    pub fn set(&self, now: Timestamp) {
        *lock(&self.now) = now;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Timestamp {
        *lock(&self.now)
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
        windows.push(Window::new(parse_clock(start)?, parse_clock(end)?));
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseReason {
    Owner,
    DailyQuota,
    MonthlyQuota,
    OutsideHours,
    StateUnwritable,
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
}

struct State {
    days: BTreeMap<String, u64>,
    unflushed: u64,
    last_attempt: Timestamp,
    flush_failed: bool,
}

impl Usage {
    pub fn open(config: &Config) -> io::Result<Self> {
        Self::open_at(config, SystemClock)
    }

    pub fn open_at(config: &Config, clock: impl Clock + 'static) -> io::Result<Self> {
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
        let usage_path = state_dir.join("usage.json");
        let pause_path = state_dir.join("paused");
        let start = clock.now();
        let days = load_days(&usage_path, &state_dir.join("usage.json.bad"));
        let usage = Self {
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
                flush_failed: false,
            }),
        };
        let result = {
            let mut state = lock(&usage.state);
            usage.write_locked(&mut state, usage.clock.now())
        };
        if let Err(error) = result {
            if usage.daily_limit_gb > 0.0 && usage.daily_limit_gb.is_finite()
                || usage.monthly_limit_gb > 0.0 && usage.monthly_limit_gb.is_finite()
            {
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
        let key = date_key(now.to_zoned(self.timezone.clone()).date());
        let entry = state.days.entry(key).or_insert(0);
        *entry = entry.saturating_add(bytes);
        state.unflushed = state.unflushed.saturating_add(bytes);
        prune(&mut state.days);
        self.refresh(&state, now);
    }

    pub fn tick(&self) {
        let mut state = lock(&self.state);
        let now = self.clock.now();
        self.refresh(&state, now);
        if self.due(&state, now) {
            if let Err(error) = self.write_locked(&mut state, now) {
                log::warn!("could not flush usage counters: {error}");
            }
        }
    }

    pub fn is_blocked(&self) -> bool {
        self.reasons.load(Ordering::Acquire) != 0
    }

    pub fn blocked(&self) -> Option<PauseReason> {
        reason_from_bits(self.reasons.load(Ordering::Acquire))
    }

    pub fn snapshot(&self) -> UsageSnapshot {
        let state = lock(&self.state);
        let date = self.clock.now().to_zoned(self.timezone.clone()).date();
        let (day_bytes, month_bytes) = day_month_bytes(&state.days, date);
        UsageSnapshot {
            day: date_key(date),
            day_bytes,
            month: date_key(date).chars().take(7).collect::<String>(),
            month_bytes,
        }
    }

    pub fn flush(&self) -> io::Result<()> {
        let mut state = lock(&self.state);
        self.write_locked(&mut state, self.clock.now())
    }

    fn write_locked(&self, state: &mut State, now: Timestamp) -> io::Result<()> {
        let result = write_days(&self.state_dir, &self.usage_path, &state.days);
        state.flush_failed = result.is_err();
        if result.is_ok() {
            state.unflushed = 0;
        }
        state.last_attempt = now;
        self.refresh(state, now);
        result
    }

    fn due(&self, state: &State, now: Timestamp) -> bool {
        if state.flush_failed {
            return now
                .as_second()
                .saturating_sub(state.last_attempt.as_second())
                >= FLUSH_RETRY_SEC;
        }
        state.unflushed > 0
            && (state.unflushed >= FLUSH_BYTES
                || now
                    .as_second()
                    .saturating_sub(state.last_attempt.as_second())
                    >= FLUSH_INTERVAL_SEC)
    }

    fn refresh(&self, state: &State, now: Timestamp) {
        let zoned = now.to_zoned(self.timezone.clone());
        let (day_bytes, month_bytes) = day_month_bytes(&state.days, zoned.date());
        let minute = zoned.hour() as u32 * 60 + zoned.minute() as u32;
        let outside =
            !self.windows.is_empty() && !self.windows.iter().any(|window| window.contains(minute));
        let unwritable = state.flush_failed
            && (self.daily_limit_gb > 0.0 && self.daily_limit_gb.is_finite()
                || self.monthly_limit_gb > 0.0 && self.monthly_limit_gb.is_finite());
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
        self.reasons.store(bits, Ordering::Release);
    }
}

fn load_days(usage_path: &Path, bad_path: &Path) -> BTreeMap<String, u64> {
    let Ok(data) = fs::read(usage_path) else {
        return BTreeMap::new();
    };
    let Ok(mut days) = serde_json::from_slice::<BTreeMap<String, u64>>(&data) else {
        return damaged(usage_path, bad_path, "invalid usage file");
    };
    let valid = days
        .keys()
        .all(|key| key.len() == 10 && key.parse::<Date>().is_ok());
    if !valid {
        return damaged(usage_path, bad_path, "invalid usage dates");
    }
    prune(&mut days);
    days
}

fn damaged(usage_path: &Path, bad_path: &Path, message: &str) -> BTreeMap<String, u64> {
    log::warn!(
        "keeping damaged usage file {} aside as {}: {message}",
        usage_path.display(),
        bad_path.display()
    );
    let _ = fs::rename(usage_path, bad_path);
    BTreeMap::new()
}

fn prune(days: &mut BTreeMap<String, u64>) {
    for _ in 0..days.len().saturating_sub(MAX_DAYS) {
        if let Some(first) = days.keys().next().cloned() {
            days.remove(&first);
        }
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

fn quota_reached(bytes: u64, limit: f64) -> bool {
    limit > 0.0 && limit.is_finite() && bytes as f64 >= limit * 1_000_000_000.0
}

fn reason_from_bits(bits: u8) -> Option<PauseReason> {
    [
        (REASON_OWNER, PauseReason::Owner),
        (REASON_STATE, PauseReason::StateUnwritable),
        (REASON_DAILY, PauseReason::DailyQuota),
        (REASON_MONTHLY, PauseReason::MonthlyQuota),
        (REASON_OUTSIDE, PauseReason::OutsideHours),
    ]
    .into_iter()
    .find(|(mask, _)| bits & mask != 0)
    .map(|(_, reason)| reason)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
