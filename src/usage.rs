use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};

use crate::config::Config;

const REASON_OWNER: u8 = 1;
const REASON_DAILY: u8 = 2;
const REASON_MONTHLY: u8 = 4;
const REASON_OUTSIDE: u8 = 8;
const FLUSH_INTERVAL_SEC: i64 = 60;
const FLUSH_BYTES: u64 = 1_000_000_000;

#[derive(Debug, Clone, PartialEq)]
pub struct UsageSettings {
    pub daily_limit_gb: f64,
    pub monthly_limit_gb: f64,
    pub active_hours: String,
    pub timezone: String,
    pub state_dir: PathBuf,
    pub access_log: bool,
}

impl Default for UsageSettings {
    fn default() -> Self {
        Self {
            daily_limit_gb: 0.0,
            monthly_limit_gb: 0.0,
            active_hours: String::new(),
            timezone: "UTC".to_owned(),
            state_dir: PathBuf::from("/state"),
            access_log: true,
        }
    }
}

impl UsageSettings {
    pub fn new(state_dir: PathBuf) -> Self {
        Self {
            state_dir,
            ..Self::default()
        }
    }

    pub fn usage_path(&self) -> PathBuf {
        self.state_dir.join("usage.json")
    }

    pub fn pause_path(&self) -> PathBuf {
        self.state_dir.join("paused")
    }

    pub fn bad_path(&self) -> PathBuf {
        self.state_dir.join("usage.json.bad")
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

    pub const fn start_minute(&self) -> u32 {
        self.start
    }

    pub const fn end_minute(&self) -> u32 {
        self.end
    }

    pub fn contains(&self, minute: u32) -> bool {
        if self.start == self.end {
            return false;
        }
        if self.start < self.end {
            minute >= self.start && minute < self.end
        } else {
            minute >= self.start || minute < self.end
        }
    }
}

pub fn parse_active_hours(raw: &str) -> Result<Vec<Window>, String> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut windows = Vec::new();
    for item in raw.split(',') {
        let item = item.trim();
        if item.is_empty() {
            return Err("active hours contain an empty window".to_owned());
        }
        let (start, end) = item
            .split_once('-')
            .ok_or_else(|| format!("invalid active-hours window: {item}"))?;
        windows.push(Window::new(parse_clock(start)?, parse_clock(end)?));
    }
    Ok(windows)
}

fn parse_clock(value: &str) -> Result<u32, String> {
    let value = value.trim();
    let mut parts = value.split(':');
    let hour = parts
        .next()
        .ok_or_else(|| format!("invalid clock value: {value}"))?;
    let minute = parts
        .next()
        .ok_or_else(|| format!("invalid clock value: {value}"))?;
    if parts.next().is_some()
        || hour.len() != 2
        || minute.len() != 2
        || !hour.bytes().all(|byte| byte.is_ascii_digit())
        || !minute.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(format!("invalid clock value: {value}"));
    }
    let hour = hour
        .parse::<u32>()
        .map_err(|_| format!("invalid clock value: {value}"))?;
    let minute = minute
        .parse::<u32>()
        .map_err(|_| format!("invalid clock value: {value}"))?;
    if hour > 24 || minute > 59 || (hour == 24 && minute != 0) {
        return Err(format!("invalid clock value: {value}"));
    }
    Ok(hour * 60 + minute)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageSnapshot {
    pub day: String,
    pub day_bytes: u64,
    pub month: String,
    pub month_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseReason {
    Owner,
    DailyQuota,
    MonthlyQuota,
    OutsideHours,
}

impl PauseReason {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::DailyQuota => "daily_quota",
            Self::MonthlyQuota => "monthly_quota",
            Self::OutsideHours => "outside_hours",
        }
    }
}

pub trait UsageSource {
    fn usage_settings(&self) -> UsageSettings;
}

impl UsageSource for UsageSettings {
    fn usage_settings(&self) -> UsageSettings {
        self.clone()
    }
}

impl UsageSource for Config {
    fn usage_settings(&self) -> UsageSettings {
        UsageSettings {
            state_dir: self.state_dir.clone(),
            ..UsageSettings::default()
        }
    }
}

#[derive(Clone)]
pub struct Usage {
    inner: Arc<UsageInner>,
}

impl Usage {
    pub fn open<S: UsageSource>(source: &S) -> io::Result<Self> {
        Self::open_with_settings(&source.usage_settings())
    }

    pub fn open_at<S: UsageSource>(source: &S, now: Timestamp) -> io::Result<Self> {
        Self::open_with_settings_at(&source.usage_settings(), now)
    }

    pub fn open_with_settings(settings: &UsageSettings) -> io::Result<Self> {
        Self::open_with_settings_at(settings, Timestamp::now())
    }

    pub fn open_with_settings_at(settings: &UsageSettings, now: Timestamp) -> io::Result<Self> {
        let windows = parse_active_hours(&settings.active_hours)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let zone_name = if settings.timezone.trim().is_empty() {
            "UTC"
        } else {
            settings.timezone.trim()
        };
        let timezone = TimeZone::get(zone_name)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
        fs::create_dir_all(&settings.state_dir)?;
        let usage_path = settings.usage_path();
        let pause_path = settings.pause_path();
        let bad_path = settings.bad_path();
        let mut restored = None;
        let mut dirty = true;
        match fs::read(&usage_path) {
            Ok(data) => match serde_json::from_slice::<UsageSnapshot>(&data) {
                Ok(snapshot) => match snapshot_period(&snapshot) {
                    Some((day, month)) => {
                        restored = Some((snapshot, day, month));
                        dirty = false;
                    }
                    None => {
                        preserve_bad(&usage_path, &bad_path, "invalid usage periods".to_owned())?;
                    }
                },
                Err(error) => {
                    preserve_bad(&usage_path, &bad_path, error.to_string())?;
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let (day_bytes, month_bytes, day, month) = match restored {
            Some((snapshot, day, month)) => (snapshot.day_bytes, snapshot.month_bytes, day, month),
            None => (0, 0, 0, 0),
        };
        let total = day_bytes.max(month_bytes);
        let day_base = total.saturating_sub(day_bytes);
        let month_base = total.saturating_sub(month_bytes);
        let inner = Arc::new(UsageInner {
            settings: settings.clone(),
            timezone,
            windows,
            usage_path,
            pause_path,
            day: AtomicU64::new(day),
            month: AtomicU64::new(month),
            total: AtomicU64::new(total),
            day_base: AtomicU64::new(day_base),
            month_base: AtomicU64::new(month_base),
            reasons: AtomicU8::new(0),
            dirty: AtomicBool::new(dirty),
            last_flush: AtomicI64::new(now.as_second()),
            unflushed_bytes: AtomicU64::new(0),
            flush_lock: Mutex::new(()),
        });
        inner.refresh_at(now, Some(inner.pause_path.exists()));
        Ok(Self { inner })
    }

    pub fn add(&self, bytes: u64) {
        self.inner.add_at(bytes, Timestamp::now());
    }

    pub fn add_at(&self, bytes: u64, now: Timestamp) {
        self.inner.add_at(bytes, now);
    }

    pub fn blocked(&self) -> Option<PauseReason> {
        self.inner.blocked()
    }

    pub fn blocked_at(&self, now: Timestamp) -> Option<PauseReason> {
        self.inner.blocked_at(now)
    }

    pub fn is_blocked(&self) -> bool {
        self.inner.is_blocked()
    }

    pub fn is_blocked_at(&self, now: Timestamp) -> bool {
        self.inner.is_blocked_at(now)
    }

    pub fn tick(&self, now: Timestamp) {
        self.inner.tick_at(now);
    }

    pub fn tick_at(&self, now: Timestamp) {
        self.tick(now);
    }

    pub fn tick_now(&self) {
        self.tick(Timestamp::now());
    }

    pub fn snapshot(&self) -> UsageSnapshot {
        self.inner.snapshot()
    }

    pub fn snapshot_at(&self, now: Timestamp) -> UsageSnapshot {
        self.inner.refresh_at(now, None);
        self.inner.snapshot()
    }

    pub fn flush(&self) {
        log_flush_result(self.inner.flush());
    }

    pub fn try_flush(&self) -> io::Result<()> {
        self.inner.flush()
    }

    pub fn flush_at(&self, now: Timestamp) {
        self.inner.refresh_at(now, None);
        log_flush_result(self.inner.flush_at(now));
    }

    pub fn try_flush_at(&self, now: Timestamp) -> io::Result<()> {
        self.inner.refresh_at(now, None);
        self.inner.flush_at(now)
    }

    pub fn settings(&self) -> &UsageSettings {
        &self.inner.settings
    }

    pub fn usage_path(&self) -> &Path {
        &self.inner.usage_path
    }

    pub fn pause_path(&self) -> &Path {
        &self.inner.pause_path
    }
}

struct UsageInner {
    settings: UsageSettings,
    timezone: TimeZone,
    windows: Vec<Window>,
    usage_path: PathBuf,
    pause_path: PathBuf,
    day: AtomicU64,
    month: AtomicU64,
    total: AtomicU64,
    day_base: AtomicU64,
    month_base: AtomicU64,
    reasons: AtomicU8,
    dirty: AtomicBool,
    last_flush: AtomicI64,
    unflushed_bytes: AtomicU64,
    flush_lock: Mutex<()>,
}

impl UsageInner {
    fn add_at(&self, bytes: u64, now: Timestamp) {
        let period = self.period_at(now);
        self.roll_forward(period);
        let added = bytes > 0
            && self
                .total
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                    current.checked_add(bytes)
                })
                .is_ok();
        if added {
            self.dirty.store(true, Ordering::Release);
        }
        self.refresh_reasons(period);
        if added {
            let unflushed = self
                .unflushed_bytes
                .fetch_add(bytes, Ordering::AcqRel)
                .saturating_add(bytes);
            if unflushed >= FLUSH_BYTES {
                log_flush_result(self.flush_at(now));
            }
        }
    }

    fn blocked(&self) -> Option<PauseReason> {
        reason_from_bits(self.reasons.load(Ordering::Acquire))
    }

    fn blocked_at(&self, now: Timestamp) -> Option<PauseReason> {
        self.refresh_at(now, Some(self.pause_path.exists()));
        self.blocked()
    }

    fn is_blocked(&self) -> bool {
        self.reasons.load(Ordering::Acquire) != 0
    }

    fn is_blocked_at(&self, now: Timestamp) -> bool {
        self.refresh_at(now, Some(self.pause_path.exists()));
        self.is_blocked()
    }

    fn tick_at(&self, now: Timestamp) {
        self.refresh_at(now, Some(self.pause_path.exists()));
        self.maybe_flush(now);
    }

    fn snapshot(&self) -> UsageSnapshot {
        let (day_bytes, month_bytes) = self.counters();
        UsageSnapshot {
            day: day_string(self.day.load(Ordering::Acquire)),
            day_bytes,
            month: month_string(self.month.load(Ordering::Acquire)),
            month_bytes,
        }
    }

    fn flush(&self) -> io::Result<()> {
        self.flush_at(Timestamp::now())
    }

    fn flush_at(&self, now: Timestamp) -> io::Result<()> {
        let _guard = lock(&self.flush_lock);
        if !self.dirty.load(Ordering::Acquire) {
            self.last_flush.store(now.as_second(), Ordering::Release);
            return Ok(());
        }
        self.dirty.store(false, Ordering::Release);
        self.unflushed_bytes.store(0, Ordering::Release);
        let result = self.write_snapshot();
        if result.is_err() {
            self.dirty.store(true, Ordering::Release);
            self.unflushed_bytes
                .fetch_max(FLUSH_BYTES, Ordering::AcqRel);
            return result;
        }
        if !self.dirty.load(Ordering::Acquire) {
            self.last_flush.store(now.as_second(), Ordering::Release);
        }
        result
    }

    fn maybe_flush(&self, now: Timestamp) {
        let last_flush = self.last_flush.load(Ordering::Acquire);
        let elapsed = now.as_second().saturating_sub(last_flush);
        if elapsed >= FLUSH_INTERVAL_SEC {
            log_flush_result(self.flush_at(now));
        }
    }

    fn write_snapshot(&self) -> io::Result<()> {
        let data = serde_json::to_vec(&self.snapshot()).map_err(io::Error::other)?;
        fs::create_dir_all(&self.settings.state_dir)?;
        let temporary = self.usage_path.with_file_name("usage.json.tmp");
        let mut options = fs::OpenOptions::new();
        options.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(&data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, &self.usage_path)?;
        Ok(())
    }

    fn period_at(&self, now: Timestamp) -> Period {
        let zoned = now.to_zoned(self.timezone.clone());
        let date = zoned.date();
        let year = if date.year() < 0 {
            0
        } else {
            date.year() as u64
        };
        let month = date.month() as u64;
        let day = date.day() as u64;
        let minute = (zoned.hour() as u32) * 60 + zoned.minute() as u32;
        Period {
            day: year * 10_000 + month * 100 + day,
            month: year * 100 + month,
            minute,
        }
    }

    fn roll_forward(&self, period: Period) {
        let day_advanced = self.advance_day(period.day);
        let month_advanced = self.advance_month(period.month);
        if day_advanced || month_advanced {
            self.dirty.store(true, Ordering::Release);
        }
    }

    fn advance_day(&self, new_key: u64) -> bool {
        let mut current = self.day.load(Ordering::Acquire);
        while new_key > current {
            match self.day.compare_exchange_weak(
                current,
                new_key,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    let total = self.total.load(Ordering::Acquire);
                    self.day_base.fetch_max(total, Ordering::AcqRel);
                    self.clear_reason(REASON_DAILY);
                    return true;
                }
                Err(actual) => current = actual,
            }
        }
        false
    }

    fn advance_month(&self, new_key: u64) -> bool {
        let mut current = self.month.load(Ordering::Acquire);
        while new_key > current {
            match self.month.compare_exchange_weak(
                current,
                new_key,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    let total = self.total.load(Ordering::Acquire);
                    self.month_base.fetch_max(total, Ordering::AcqRel);
                    self.clear_reason(REASON_MONTHLY);
                    return true;
                }
                Err(actual) => current = actual,
            }
        }
        false
    }

    fn refresh_at(&self, now: Timestamp, owner: Option<bool>) {
        let period = self.period_at(now);
        self.roll_forward(period);
        if let Some(paused) = owner {
            self.set_reason(REASON_OWNER, paused);
        }
        self.refresh_reasons(period);
    }

    fn refresh_reasons(&self, period: Period) {
        let (day_bytes, month_bytes) = self.counters();
        if quota_reached(day_bytes, self.settings.daily_limit_gb) {
            self.set_reason(REASON_DAILY, true);
        }
        if quota_reached(month_bytes, self.settings.monthly_limit_gb) {
            self.set_reason(REASON_MONTHLY, true);
        }
        let outside = !self.windows.is_empty()
            && !self
                .windows
                .iter()
                .any(|window| window.contains(period.minute));
        self.set_reason(REASON_OUTSIDE, outside);
    }

    fn counters(&self) -> (u64, u64) {
        let total = self.total.load(Ordering::Acquire);
        let day_base = self.day_base.load(Ordering::Acquire);
        let month_base = self.month_base.load(Ordering::Acquire);
        (
            total.saturating_sub(day_base),
            total.saturating_sub(month_base),
        )
    }

    fn set_reason(&self, reason: u8, enabled: bool) {
        let mut current = self.reasons.load(Ordering::Acquire);
        loop {
            let updated = if enabled {
                current | reason
            } else {
                current & !reason
            };
            if updated == current {
                return;
            }
            match self.reasons.compare_exchange_weak(
                current,
                updated,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }

    fn clear_reason(&self, reason: u8) {
        self.set_reason(reason, false);
    }
}

impl Drop for UsageInner {
    fn drop(&mut self) {
        if let Err(error) = self.flush() {
            log::warn!("could not flush usage counters during shutdown: {error}");
        }
    }
}

#[derive(Clone, Copy)]
struct Period {
    day: u64,
    month: u64,
    minute: u32,
}

fn reason_from_bits(bits: u8) -> Option<PauseReason> {
    if bits & REASON_OWNER != 0 {
        Some(PauseReason::Owner)
    } else if bits & REASON_DAILY != 0 {
        Some(PauseReason::DailyQuota)
    } else if bits & REASON_MONTHLY != 0 {
        Some(PauseReason::MonthlyQuota)
    } else if bits & REASON_OUTSIDE != 0 {
        Some(PauseReason::OutsideHours)
    } else {
        None
    }
}

fn quota_reached(bytes: u64, limit_gb: f64) -> bool {
    limit_gb > 0.0 && limit_gb.is_finite() && bytes as f64 >= limit_gb * 1_000_000_000.0
}

fn snapshot_period(snapshot: &UsageSnapshot) -> Option<(u64, u64)> {
    Some((
        parse_day_key(&snapshot.day)?,
        parse_month_key(&snapshot.month)?,
    ))
}

fn parse_day_key(value: &str) -> Option<u64> {
    let mut parts = value.split('-');
    let year = parts.next()?.parse::<u64>().ok()?;
    let month = parts.next()?.parse::<u64>().ok()?;
    let day = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() || !valid_date(year, month, day) {
        return None;
    }
    year.checked_mul(10_000)?
        .checked_add(month.checked_mul(100)?)?
        .checked_add(day)
}

fn parse_month_key(value: &str) -> Option<u64> {
    let mut parts = value.split('-');
    let year = parts.next()?.parse::<u64>().ok()?;
    let month = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() || month == 0 || month > 12 {
        return None;
    }
    year.checked_mul(100)?.checked_add(month)
}

fn valid_date(year: u64, month: u64, day: u64) -> bool {
    if month == 0 || month > 12 || day == 0 {
        return false;
    }
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
            if leap { 29 } else { 28 }
        }
        _ => return false,
    };
    day <= days
}

fn day_string(key: u64) -> String {
    let year = key / 10_000;
    let month = (key / 100) % 100;
    let day = key % 100;
    format!("{year:04}-{month:02}-{day:02}")
}

fn month_string(key: u64) -> String {
    let year = key / 100;
    let month = key % 100;
    format!("{year:04}-{month:02}")
}

fn preserve_bad(usage_path: &Path, bad_path: &Path, message: String) -> io::Result<()> {
    log::warn!(
        "keeping damaged usage file {} aside as {}: {message}",
        usage_path.display(),
        bad_path.display()
    );
    fs::rename(usage_path, bad_path)
}

fn log_flush_result(result: io::Result<()>) {
    if let Err(error) = result {
        log::warn!("could not flush usage counters: {error}");
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

impl fmt::Display for PauseReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}
