use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use jiff::tz::TimeZone;
use log::LevelFilter;
use zeroize::{Zeroize, Zeroizing};

use crate::usage::{Window, parse_active_hours};

pub const BUILT_IN_HUB_URL: &str = "https://kino.vas3k.cloud";
const MAX_SECRET_BYTES: usize = 16 * 1024;
const DEFAULT_MBPS: f64 = 300.0;
const MAX_DURATION_SECONDS: f64 = 366.0 * 24.0 * 60.0 * 60.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubUrl {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub base: String,
}

#[derive(Debug, Clone)]
pub struct HubAddress {
    inner: Arc<HubAddressInner>,
}

#[derive(Debug)]
struct HubAddressInner {
    configured: HubUrl,
    built_in: OnceLock<HubUrl>,
}

impl HubAddress {
    pub fn switch_to_built_in(&self) -> bool {
        parse_hub_url(BUILT_IN_HUB_URL, false)
            .is_ok_and(|built_in| self.inner.built_in.set(built_in).is_ok())
    }
}

impl From<HubUrl> for HubAddress {
    fn from(configured: HubUrl) -> Self {
        Self {
            inner: Arc::new(HubAddressInner {
                configured,
                built_in: OnceLock::new(),
            }),
        }
    }
}

impl Deref for HubAddress {
    type Target = HubUrl;

    fn deref(&self) -> &HubUrl {
        self.inner.built_in.get().unwrap_or(&self.inner.configured)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubRelay {
    pub host: String,
    pub port: u16,
}

impl fmt::Display for HubRelay {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.host.contains(':') {
            write!(formatter, "[{}]:{}", self.host, self.port)
        } else {
            write!(formatter, "{}:{}", self.host, self.port)
        }
    }
}

pub struct Secret(String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for Secret {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[redacted]")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Text,
    Json,
}

impl LogFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LandlockMode {
    Auto,
    Off,
    Require,
}

impl LandlockMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Off => "off",
            Self::Require => "require",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub variable: String,
    pub message: String,
}

impl ConfigError {
    pub fn exit_code(&self) -> i32 {
        2
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.variable, self.message)
    }
}

impl std::error::Error for ConfigError {}

#[derive(Debug)]
pub struct Webhook {
    pub port: u16,
    pub token: Secret,
}

#[derive(Debug)]
pub struct Config {
    pub hub: HubAddress,
    pub token: Secret,
    pub webhook: Option<Webhook>,
    pub allow_insecure_http: bool,
    pub pledged_mbps: f64,
    pub rate_limit_enabled: bool,
    pub pool_size: usize,
    pub max_active_transfers: usize,
    pub max_sub_extractions: usize,
    pub transfer_semaphore_timeout: Duration,
    pub heartbeat_interval: Duration,
    pub rescan_interval: Duration,
    pub mtime_check_interval: Duration,
    pub media_db_check_interval: Duration,
    pub catalog_refresh_interval: Duration,
    pub paused_catalog_retry: Duration,
    pub probe_cache_flush_every: usize,
    pub probe_fail_retry: Duration,
    pub sub_fail_retry: Duration,
    pub pool_backoff_base: Duration,
    pub pool_backoff_max: Duration,
    pub auth_revoked_retry: Duration,
    pub movies_dir: PathBuf,
    pub tv_dir: PathBuf,
    pub exclude_dirs: String,
    pub plex_db: Option<PathBuf>,
    pub jellyfin_db: Option<PathBuf>,
    pub probe_cache: Option<PathBuf>,
    pub allowlist_cache: Option<PathBuf>,
    pub log_level: LevelFilter,
    pub state_dir: PathBuf,
    pub tmpdir: PathBuf,
    pub log_format: LogFormat,
    pub ffmpeg_path: PathBuf,
    pub ffprobe_path: PathBuf,
    pub probe_timeout: Duration,
    pub sub_min_read_mbytes_per_sec: f64,
    pub sub_timeout_max: Duration,
    pub scan_yield_to_streams: bool,
    pub root_missing_grace: Duration,
    pub hub_ca_file: Option<PathBuf>,
    pub hub_relay: Option<HubRelay>,
    pub paranoid_mode: bool,
    pub landlock: LandlockMode,
    pub allow_root: bool,
    pub child_memory_limit_mb: u64,
    pub daily_limit_gb: f64,
    pub monthly_limit_gb: f64,
    pub active_hours: Vec<Window>,
    pub tz: TimeZone,
    pub access_log: bool,
}

impl Config {
    pub fn from_lookup(
        lookup: &dyn Fn(&str) -> Option<OsString>,
    ) -> Result<(Config, Vec<String>), ConfigError> {
        let mut parser = Parser::new(lookup);
        let allow_insecure_http = parser.bool("ALLOW_INSECURE_HTTP", false)?;
        let hub_value = parser
            .string("HUB_URL")?
            .unwrap_or_else(|| BUILT_IN_HUB_URL.to_owned());
        let hub = HubAddress::from(parse_hub_url(&hub_value, allow_insecure_http)?);
        let hub_relay = parser.hub_relay(&hub)?;
        let token = parser.token()?;
        let webhook = parser.webhook()?;
        let pledged_mbps = parser.pledged_mbps()?;
        let rate_limit_enabled = parser.bool("RATE_LIMIT_ENABLED", true)?;
        let pool_size = parser.usize("POOL_SIZE", 8, 2, Some(24))?;
        let max_active_transfers = parser.usize("MAX_ACTIVE_TRANSFERS", 8, 1, None)?;
        let max_sub_extractions = parser.usize("MAX_SUB_EXTRACTIONS", 2, 1, None)?;
        let transfer_semaphore_timeout =
            parser.duration("TRANSFER_SEMAPHORE_TIMEOUT_SEC", 2.0, 0.1)?;
        let heartbeat_interval = parser.duration("HEARTBEAT_INTERVAL_SEC", 60.0, 10.0)?;
        let rescan_interval = parser.duration("RESCAN_INTERVAL_SEC", 86_400.0, 60.0)?;
        let mtime_check_interval = parser.duration("MTIME_CHECK_INTERVAL_SEC", 3_600.0, 30.0)?;
        let media_db_check_interval =
            parser.duration_or_off("MEDIA_DB_CHECK_INTERVAL_SEC", 60.0, 10.0)?;
        let catalog_refresh_interval =
            parser.duration("CATALOG_REFRESH_INTERVAL_SEC", 86_400.0, 300.0)?;
        let paused_catalog_retry = parser.duration("PAUSED_CATALOG_RETRY_SEC", 600.0, 60.0)?;
        let probe_cache_flush_every = parser.usize("PROBE_CACHE_FLUSH_EVERY", 25, 1, None)?;
        let probe_fail_retry = parser.duration("PROBE_FAIL_RETRY_SEC", 600.0, 30.0)?;
        let sub_fail_retry = parser.duration("SUB_FAIL_RETRY_SEC", 1_800.0, 60.0)?;
        let pool_backoff_base = parser.duration("POOL_BACKOFF_BASE_SEC", 1.0, 0.1)?;
        let pool_backoff_max = parser.duration("POOL_BACKOFF_MAX_SEC", 60.0, 1.0)?;
        let auth_revoked_retry = parser.duration("AUTH_REVOKED_RETRY_SEC", 300.0, 5.0)?;
        let movies_dir = parser.path_or("MOVIES_DIR", "/media/movies")?;
        let tv_dir = parser.path_or("TV_DIR", "/media/tv")?;
        let exclude_dirs = parser.string("EXCLUDE_DIRS")?.unwrap_or_default();
        let plex_db = parser.optional_path("PLEX_DB")?;
        let jellyfin_db = parser.optional_path("JELLYFIN_DB")?;
        let probe_cache = parser.optional_path("PROBE_CACHE")?;
        let allowlist_cache: Option<PathBuf> = match parser.optional_path("ALLOWLIST_CACHE")? {
            Some(_) => {
                parser
                    .warnings
                    .push("ALLOWLIST_CACHE is ignored".to_owned());
                None
            }
            None => None,
        };
        let log_level = parser.log_level()?;
        let state_dir_value = parser.optional_path("STATE_DIR")?;
        let state_dir = match state_dir_value {
            Some(path) => path,
            None => match probe_cache.as_ref().and_then(|path| path.parent()) {
                Some(parent) if parent.as_os_str().is_empty() => PathBuf::from("."),
                Some(parent) if is_file_system_root(parent) => {
                    return Err(config_error(
                        "PROBE_CACHE",
                        "must not lie directly in the root folder / unless STATE_DIR is set",
                    ));
                }
                Some(parent) => parent.to_path_buf(),
                None => PathBuf::from("/state"),
            },
        };
        let tmpdir = parser.tmpdir()?;
        let log_format = parser.log_format()?;
        let ffmpeg_path = parser.path_or("FFMPEG_PATH", "/usr/local/bin/ffmpeg")?;
        if !ffmpeg_path.is_absolute() {
            return Err(config_error("FFMPEG_PATH", "must be an absolute path"));
        }
        let ffprobe_path = parser.path_or("FFPROBE_PATH", "/usr/local/bin/ffprobe")?;
        if !ffprobe_path.is_absolute() {
            return Err(config_error("FFPROBE_PATH", "must be an absolute path"));
        }
        let probe_timeout = parser.duration("PROBE_TIMEOUT_SEC", 20.0, 1.0)?;
        let sub_min_read_mbytes_per_sec = parser.float("SUB_MIN_READ_MBYTES_PER_SEC", 30.0, 1.0)?;
        let sub_timeout_max = parser.duration("SUB_TIMEOUT_MAX_SEC", 3_600.0, 90.0)?;
        let scan_yield_to_streams = parser.bool("SCAN_YIELD_TO_STREAMS", true)?;
        let root_missing_grace = parser.duration("ROOT_MISSING_GRACE_SEC", 21_600.0, 0.0)?;
        let hub_ca_file = parser.optional_path("HUB_CA_FILE")?;
        for (name, path) in [
            ("MOVIES_DIR", Some(&movies_dir)),
            ("TV_DIR", Some(&tv_dir)),
            ("PLEX_DB", plex_db.as_ref()),
            ("JELLYFIN_DB", jellyfin_db.as_ref()),
            ("PROBE_CACHE", probe_cache.as_ref()),
            ("STATE_DIR", Some(&state_dir)),
            ("TMPDIR", Some(&tmpdir)),
            ("FFMPEG_PATH", Some(&ffmpeg_path)),
            ("FFPROBE_PATH", Some(&ffprobe_path)),
            ("HUB_CA_FILE", hub_ca_file.as_ref()),
        ] {
            if path.is_some_and(|path| is_file_system_root(path)) {
                return Err(config_error(name, "must not be the root folder /"));
            }
        }
        let paranoid_mode = parser.bool("PARANOID_MODE", false)?;
        let landlock = parser.landlock_mode()?;
        let allow_root = parser.bool("ALLOW_ROOT", false)?;
        let child_memory_limit_mb = parser.u64("CHILD_MEMORY_LIMIT_MB", 512, 64, None)?;
        let daily_limit_gb = parser.nonnegative_float("DAILY_LIMIT_GB", 0.0)?;
        let monthly_limit_gb = parser.nonnegative_float("MONTHLY_LIMIT_GB", 0.0)?;
        let active_hours = parser.string("ACTIVE_HOURS")?.unwrap_or_default();
        let active_hours = parse_active_hours(&active_hours)
            .map_err(|message| config_error("ACTIVE_HOURS", &message))?;
        let tz = parser.string("TZ")?.unwrap_or_else(|| "UTC".to_owned());
        let tz =
            time_zone(tz.trim()).ok_or_else(|| config_error("TZ", "invalid IANA time zone"))?;
        let access_log = parser.bool("ACCESS_LOG", true)?;
        let config = Config {
            hub,
            token,
            webhook,
            allow_insecure_http,
            pledged_mbps,
            rate_limit_enabled,
            pool_size,
            max_active_transfers,
            max_sub_extractions,
            transfer_semaphore_timeout,
            heartbeat_interval,
            rescan_interval,
            mtime_check_interval,
            media_db_check_interval,
            catalog_refresh_interval,
            paused_catalog_retry,
            probe_cache_flush_every,
            probe_fail_retry,
            sub_fail_retry,
            pool_backoff_base,
            pool_backoff_max,
            auth_revoked_retry,
            movies_dir,
            tv_dir,
            exclude_dirs,
            plex_db,
            jellyfin_db,
            probe_cache,
            allowlist_cache,
            log_level,
            state_dir,
            tmpdir,
            log_format,
            ffmpeg_path,
            ffprobe_path,
            probe_timeout,
            sub_min_read_mbytes_per_sec,
            sub_timeout_max,
            scan_yield_to_streams,
            root_missing_grace,
            hub_ca_file,
            hub_relay,
            paranoid_mode,
            landlock,
            allow_root,
            child_memory_limit_mb,
            daily_limit_gb,
            monthly_limit_gb,
            active_hours,
            tz,
            access_log,
        };
        Ok((config, parser.warnings))
    }

    pub fn from_env() -> Result<(Config, Vec<String>), ConfigError> {
        Self::from_lookup(&|name| std::env::var_os(name))
    }

    pub fn render(&self) -> String {
        let mut lines = Vec::new();
        lines.push(format!("HUB_URL={}", self.hub.base));
        lines.push(format!(
            "ALLOW_INSECURE_HTTP={}",
            render_bool(self.allow_insecure_http)
        ));
        lines.push("DONOR_TOKEN=[redacted]".to_owned());
        lines.push(format!("PLEDGED_MBPS={}", self.pledged_mbps));
        lines.push(format!(
            "RATE_LIMIT_ENABLED={}",
            render_bool(self.rate_limit_enabled)
        ));
        lines.push(format!("POOL_SIZE={}", self.pool_size));
        lines.push(format!(
            "MAX_ACTIVE_TRANSFERS={}",
            self.max_active_transfers
        ));
        lines.push(format!("MAX_SUB_EXTRACTIONS={}", self.max_sub_extractions));
        lines.push(format!(
            "TRANSFER_SEMAPHORE_TIMEOUT_SEC={}",
            render_duration(self.transfer_semaphore_timeout)
        ));
        lines.push(format!(
            "HEARTBEAT_INTERVAL_SEC={}",
            render_duration(self.heartbeat_interval)
        ));
        lines.push(format!(
            "RESCAN_INTERVAL_SEC={}",
            render_duration(self.rescan_interval)
        ));
        lines.push(format!(
            "MTIME_CHECK_INTERVAL_SEC={}",
            render_duration(self.mtime_check_interval)
        ));
        lines.push(format!(
            "MEDIA_DB_CHECK_INTERVAL_SEC={}",
            render_duration(self.media_db_check_interval)
        ));
        lines.push(format!(
            "CATALOG_REFRESH_INTERVAL_SEC={}",
            render_duration(self.catalog_refresh_interval)
        ));
        lines.push(format!(
            "PAUSED_CATALOG_RETRY_SEC={}",
            render_duration(self.paused_catalog_retry)
        ));
        lines.push(format!(
            "PROBE_CACHE_FLUSH_EVERY={}",
            self.probe_cache_flush_every
        ));
        lines.push(format!(
            "PROBE_FAIL_RETRY_SEC={}",
            render_duration(self.probe_fail_retry)
        ));
        lines.push(format!(
            "SUB_FAIL_RETRY_SEC={}",
            render_duration(self.sub_fail_retry)
        ));
        lines.push(format!(
            "POOL_BACKOFF_BASE_SEC={}",
            render_duration(self.pool_backoff_base)
        ));
        lines.push(format!(
            "POOL_BACKOFF_MAX_SEC={}",
            render_duration(self.pool_backoff_max)
        ));
        lines.push(format!(
            "AUTH_REVOKED_RETRY_SEC={}",
            render_duration(self.auth_revoked_retry)
        ));
        lines.push(format!("MOVIES_DIR={}", render_path(&self.movies_dir)));
        lines.push(format!("TV_DIR={}", render_path(&self.tv_dir)));
        lines.push(format!("EXCLUDE_DIRS={}", self.exclude_dirs));
        lines.push(format!("PLEX_DB={}", render_optional_path(&self.plex_db)));
        lines.push(format!(
            "JELLYFIN_DB={}",
            render_optional_path(&self.jellyfin_db)
        ));
        lines.push(format!(
            "PROBE_CACHE={}",
            render_optional_path(&self.probe_cache)
        ));
        lines.push(format!(
            "ALLOWLIST_CACHE={}",
            render_optional_path(&self.allowlist_cache)
        ));
        match &self.webhook {
            Some(webhook) => {
                lines.push(format!("WEBHOOK_PORT={}", webhook.port));
                lines.push("WEBHOOK_TOKEN=[redacted]".to_owned());
            }
            None => lines.push("WEBHOOK_PORT=".to_owned()),
        }
        lines.push(format!("LOG_LEVEL={}", self.log_level.as_str()));
        lines.push(format!("STATE_DIR={}", render_path(&self.state_dir)));
        lines.push(format!("TMPDIR={}", render_path(&self.tmpdir)));
        lines.push(format!("LOG_FORMAT={}", self.log_format.as_str()));
        lines.push(format!("FFMPEG_PATH={}", render_path(&self.ffmpeg_path)));
        lines.push(format!("FFPROBE_PATH={}", render_path(&self.ffprobe_path)));
        lines.push(format!(
            "PROBE_TIMEOUT_SEC={}",
            render_duration(self.probe_timeout)
        ));
        lines.push(format!(
            "SUB_MIN_READ_MBYTES_PER_SEC={}",
            self.sub_min_read_mbytes_per_sec
        ));
        lines.push(format!(
            "SUB_TIMEOUT_MAX_SEC={}",
            render_duration(self.sub_timeout_max)
        ));
        lines.push(format!(
            "SCAN_YIELD_TO_STREAMS={}",
            render_bool(self.scan_yield_to_streams)
        ));
        lines.push(format!(
            "ROOT_MISSING_GRACE_SEC={}",
            render_duration(self.root_missing_grace)
        ));
        lines.push(format!(
            "HUB_CA_FILE={}",
            render_optional_path(&self.hub_ca_file)
        ));
        lines.push(format!(
            "HUB_RELAY={}",
            self.hub_relay
                .as_ref()
                .map_or_else(String::new, HubRelay::to_string)
        ));
        lines.push(format!("PARANOID_MODE={}", render_bool(self.paranoid_mode)));
        lines.push(format!("LANDLOCK={}", self.landlock.as_str()));
        lines.push(format!("ALLOW_ROOT={}", render_bool(self.allow_root)));
        lines.push(format!(
            "CHILD_MEMORY_LIMIT_MB={}",
            self.child_memory_limit_mb
        ));
        lines.push(format!("DAILY_LIMIT_GB={}", self.daily_limit_gb));
        lines.push(format!("MONTHLY_LIMIT_GB={}", self.monthly_limit_gb));
        let hours = self.active_hours.iter().map(Window::to_string);
        lines.push(format!(
            "ACTIVE_HOURS={}",
            hours.collect::<Vec<_>>().join(",")
        ));
        lines.push(format!("TZ={}", self.tz.iana_name().unwrap_or_default()));
        lines.push(format!("ACCESS_LOG={}", render_bool(self.access_log)));
        lines.join("\n")
    }
}

struct Parser<'a> {
    lookup: &'a dyn Fn(&str) -> Option<OsString>,
    warnings: Vec<String>,
}

impl<'a> Parser<'a> {
    fn new(lookup: &'a dyn Fn(&str) -> Option<OsString>) -> Self {
        Self {
            lookup,
            warnings: Vec::new(),
        }
    }

    fn string(&self, name: &str) -> Result<Option<String>, ConfigError> {
        match (self.lookup)(name) {
            None => Ok(None),
            Some(value) => match value.into_string() {
                Ok(value) if value.trim().is_empty() => Ok(None),
                Ok(value) => Ok(Some(value)),
                Err(_) => Err(config_error(name, "value must be valid UTF-8")),
            },
        }
    }

    fn path(&self, name: &str) -> Result<Option<PathBuf>, ConfigError> {
        Ok(self.string(name)?.map(PathBuf::from))
    }

    fn optional_path(&self, name: &str) -> Result<Option<PathBuf>, ConfigError> {
        let value = self.string(name)?;
        Ok(value.and_then(|value| {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(PathBuf::from(trimmed))
            }
        }))
    }

    fn path_or(&self, name: &str, default: &str) -> Result<PathBuf, ConfigError> {
        match self.path(name)? {
            Some(path) => Ok(path),
            None => Ok(PathBuf::from(default)),
        }
    }

    fn tmpdir(&self) -> Result<PathBuf, ConfigError> {
        self.path_or("TMPDIR", "/tmp")
    }

    fn bool(&self, name: &str, default: bool) -> Result<bool, ConfigError> {
        let raw = self.string(name)?;
        let Some(raw) = raw else {
            return Ok(default);
        };
        parse_bool(&raw).ok_or_else(|| config_error(name, "expected a boolean"))
    }

    fn integer(
        &mut self,
        name: &str,
        default: i128,
        minimum: i128,
        maximum: Option<i128>,
    ) -> Result<i128, ConfigError> {
        let raw = self.string(name)?;
        let Some(raw) = raw else {
            return Ok(default);
        };
        let trimmed = raw.trim();
        let mut value = trimmed
            .parse::<i128>()
            .map_err(|_| config_error(name, "expected an integer"))?;
        if value < minimum {
            value = minimum;
            self.warnings.push(format!("{name} clamped to {value}"));
        }
        if let Some(maximum) = maximum
            && value > maximum
        {
            value = maximum;
            self.warnings.push(format!("{name} clamped to {value}"));
        }
        Ok(value)
    }

    fn usize(
        &mut self,
        name: &str,
        default: usize,
        minimum: usize,
        maximum: Option<usize>,
    ) -> Result<usize, ConfigError> {
        let maximum = maximum.unwrap_or(usize::MAX);
        let value = self.integer(
            name,
            default as i128,
            minimum as i128,
            Some(maximum as i128),
        )?;
        usize::try_from(value).map_err(|_| config_error(name, "value is out of range"))
    }

    fn u64(
        &mut self,
        name: &str,
        default: u64,
        minimum: u64,
        maximum: Option<u64>,
    ) -> Result<u64, ConfigError> {
        let maximum = maximum.unwrap_or(u64::MAX);
        let value = self.integer(
            name,
            default as i128,
            minimum as i128,
            Some(maximum as i128),
        )?;
        u64::try_from(value).map_err(|_| config_error(name, "value is out of range"))
    }

    fn float_value(&self, name: &str, default: f64) -> Result<f64, ConfigError> {
        let raw = self.string(name)?;
        let Some(raw) = raw else {
            return Ok(default);
        };
        let parsed = raw
            .trim()
            .parse::<f64>()
            .map_err(|_| config_error(name, "expected a number"))?;
        if !parsed.is_finite() {
            return Err(config_error(name, "number must be finite"));
        }
        Ok(parsed)
    }

    fn float(&mut self, name: &str, default: f64, minimum: f64) -> Result<f64, ConfigError> {
        let mut value = self.float_value(name, default)?;
        if value < minimum || (value == 0.0 && value.is_sign_negative()) {
            value = minimum;
            self.warnings.push(format!("{name} clamped to {value}"));
        }
        Ok(value)
    }

    fn nonnegative_float(&self, name: &str, default: f64) -> Result<f64, ConfigError> {
        let value = self.float_value(name, default)?;
        if value.is_sign_negative() {
            return Err(config_error(name, "must not be negative"));
        }
        Ok(value)
    }

    fn duration(
        &mut self,
        name: &str,
        default_seconds: f64,
        minimum_seconds: f64,
    ) -> Result<Duration, ConfigError> {
        let mut seconds = self.float(name, default_seconds, minimum_seconds)?;
        if seconds > MAX_DURATION_SECONDS {
            seconds = MAX_DURATION_SECONDS;
            self.warnings.push(format!("{name} clamped to {seconds}"));
        }
        Duration::try_from_secs_f64(seconds)
            .map_err(|_| config_error(name, "duration is out of range"))
    }

    fn duration_or_off(
        &mut self,
        name: &str,
        default_seconds: f64,
        minimum_seconds: f64,
    ) -> Result<Duration, ConfigError> {
        if self.float_value(name, default_seconds)? == 0.0 {
            return Ok(Duration::ZERO);
        }
        self.duration(name, default_seconds, minimum_seconds)
    }

    fn log_format(&self) -> Result<LogFormat, ConfigError> {
        let raw = self.string("LOG_FORMAT")?;
        let value = raw.unwrap_or_else(|| "text".to_owned());
        match value.trim().to_ascii_lowercase().as_str() {
            "text" => Ok(LogFormat::Text),
            "json" => Ok(LogFormat::Json),
            _ => Err(config_error("LOG_FORMAT", "invalid value")),
        }
    }

    fn landlock_mode(&self) -> Result<LandlockMode, ConfigError> {
        let raw = self.string("LANDLOCK")?;
        let value = raw.unwrap_or_else(|| "auto".to_owned());
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(LandlockMode::Auto),
            "off" => Ok(LandlockMode::Off),
            "require" => Ok(LandlockMode::Require),
            _ => Err(config_error("LANDLOCK", "invalid value")),
        }
    }

    fn log_level(&self) -> Result<LevelFilter, ConfigError> {
        let raw = self.string("LOG_LEVEL")?;
        let value = match raw {
            None => LevelFilter::Info,
            Some(raw) => match raw.trim().to_ascii_uppercase().as_str() {
                "OFF" => LevelFilter::Off,
                "ERROR" | "CRITICAL" | "FATAL" => LevelFilter::Error,
                "WARN" | "WARNING" => LevelFilter::Warn,
                "INFO" => LevelFilter::Info,
                "DEBUG" => LevelFilter::Debug,
                "TRACE" | "NOTSET" => LevelFilter::Trace,
                _ => return Err(config_error("LOG_LEVEL", "unknown log level")),
            },
        };
        Ok(value)
    }

    fn hub_relay(&self, hub: &HubUrl) -> Result<Option<HubRelay>, ConfigError> {
        let Some(value) = self.string("HUB_RELAY")? else {
            return Ok(None);
        };
        if !hub.https {
            return Err(config_error("HUB_RELAY", "needs an https hub"));
        }
        let (host, port, _) =
            parse_authority(value.trim()).map_err(|message| config_error("HUB_RELAY", message))?;
        Ok(Some(HubRelay {
            host,
            port: port.unwrap_or(hub.port),
        }))
    }

    fn secret(&mut self, name: &str, file_name: &str) -> Result<Zeroizing<String>, ConfigError> {
        let file = self.path(file_name)?;
        Ok(match file {
            Some(path) if !path.as_os_str().is_empty() => {
                let contents = read_secret(&path).map_err(|error| {
                    config_error(file_name, &format!("could not be read: {error}"))
                })?;
                #[cfg(unix)]
                if let Ok(metadata) = fs::metadata(&path) {
                    use std::os::unix::fs::PermissionsExt;
                    if metadata.permissions().mode() & 0o044 != 0 {
                        self.warnings
                            .push(format!("{file_name} is readable by group or others"));
                    }
                }
                Zeroizing::new(contents.trim().to_owned())
            }
            _ => {
                let direct = Zeroizing::new(self.string(name)?.unwrap_or_default());
                Zeroizing::new(direct.trim().to_owned())
            }
        })
    }

    fn webhook(&mut self) -> Result<Option<Webhook>, ConfigError> {
        let Some(raw) = self.string("WEBHOOK_PORT")? else {
            return Ok(None);
        };
        let port = raw
            .trim()
            .parse()
            .ok()
            .filter(|port| *port >= 1024)
            .ok_or_else(|| config_error("WEBHOOK_PORT", "must be a number from 1024 to 65535"))?;
        let token = self.secret("WEBHOOK_TOKEN", "WEBHOOK_TOKEN_FILE")?;
        let plain =
            |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'~' | b'-');
        if !(16..=512).contains(&token.len()) || !token.bytes().all(plain) {
            return Err(config_error(
                "WEBHOOK_TOKEN",
                "WEBHOOK_PORT needs a token of 16 to 512 letters, digits, or . _ ~ -",
            ));
        }
        Ok(Some(Webhook {
            port,
            token: Secret::from(token.as_str()),
        }))
    }

    fn token(&mut self) -> Result<Secret, ConfigError> {
        let token = self.secret("DONOR_TOKEN", "DONOR_TOKEN_FILE")?;
        if token.is_empty() {
            return Err(config_error("DONOR_TOKEN", "must be non-empty"));
        }
        if !token.bytes().all(valid_token_byte) {
            return Err(config_error(
                "DONOR_TOKEN",
                "contains disallowed characters",
            ));
        }
        Ok(Secret::from(token.as_str()))
    }

    fn pledged_mbps(&self) -> Result<f64, ConfigError> {
        for name in ["PLEDGED_MBPS", "RATE_LIMIT_MBPS", "MAX_MBPS"] {
            if let Some(raw) = self.string(name)? {
                if raw.trim_start().starts_with('-') {
                    return Err(config_error(name, "must not be negative"));
                }
                if has_thousands_comma(&raw) {
                    return Err(config_error(
                        name,
                        "a number such as 1,000 can mean 1 or 1000. Write 1000 or 1.0",
                    ));
                }
                return leading_mbps(&raw).ok_or_else(|| {
                    config_error(name, "must start with a number, such as 50 or 12.5")
                });
            }
        }
        Ok(DEFAULT_MBPS)
    }
}

pub(crate) fn tmpdir_from_env() -> Result<PathBuf, ConfigError> {
    Parser::new(&|name| std::env::var_os(name)).tmpdir()
}

pub(crate) fn is_file_system_root(path: &Path) -> bool {
    path.canonicalize()
        .is_ok_and(|resolved| resolved.parent().is_none())
}

fn read_secret(path: &Path) -> io::Result<Zeroizing<String>> {
    // The text never grows: a string that moves leaves a copy of the secret in memory.
    let mut contents = Zeroizing::new(String::with_capacity(MAX_SECRET_BYTES.saturating_add(1)));
    fs::File::open(path)?
        .take((MAX_SECRET_BYTES as u64).saturating_add(1))
        .read_to_string(&mut contents)?;
    if contents.len() > MAX_SECRET_BYTES {
        return Err(io::Error::other("too large"));
    }
    Ok(contents)
}

fn config_error(variable: &str, message: &str) -> ConfigError {
    ConfigError {
        variable: variable.to_owned(),
        message: message.to_owned(),
    }
}

fn valid_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
}

pub fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn has_thousands_comma(raw: &str) -> bool {
    let digits = |text: &str| text.bytes().take_while(u8::is_ascii_digit).count();
    raw.trim_start()
        .split_once(',')
        .is_some_and(|(whole, rest)| {
            !whole.is_empty() && digits(whole) == whole.len() && digits(rest) == 3
        })
}

pub fn leading_mbps(raw: &str) -> Option<f64> {
    let mut chars = raw.trim_start().chars().peekable();
    let mut number = String::new();
    while chars.peek().is_some_and(|ch| ch.is_ascii_digit()) {
        if let Some(ch) = chars.next() {
            number.push(ch);
        }
    }
    if number.is_empty() {
        return None;
    }
    if chars.peek().is_some_and(|ch| *ch == '.' || *ch == ',') {
        let _ = chars.next();
        if chars.peek().is_some_and(|ch| ch.is_ascii_digit()) {
            number.push('.');
            while chars.peek().is_some_and(|ch| ch.is_ascii_digit()) {
                if let Some(ch) = chars.next() {
                    number.push(ch);
                }
            }
        }
    }
    number.parse::<f64>().ok()
}

fn parse_hub_url(raw: &str, allow_http: bool) -> Result<HubUrl, ConfigError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
        || trimmed.contains('?')
        || trimmed.contains('#')
    {
        return Err(hub_error("invalid hub URL"));
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(hub_error("must be an absolute URL"));
    };
    let https = match scheme.to_ascii_lowercase().as_str() {
        "https" => true,
        "http" if allow_http => false,
        _ => {
            return Err(hub_error("must use HTTPS or explicitly allowed HTTP"));
        }
    };
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, Some(path)),
        None => (rest, None),
    };
    let (host, explicit_port, bracketed) = parse_authority(authority).map_err(hub_error)?;
    let port = explicit_port.unwrap_or(if https { 443 } else { 80 });
    let url_host = if bracketed {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let mut base = format!("{}://{}", if https { "https" } else { "http" }, url_host);
    if explicit_port.is_some() {
        base.push_str(&format!(":{port}"));
    }
    if let Some(path) = path
        && !path.is_empty()
    {
        base.push('/');
        base.push_str(path);
    }
    let base = base.trim_end_matches('/').to_owned();
    Ok(HubUrl {
        https,
        host,
        port,
        base,
    })
}

fn parse_authority(authority: &str) -> Result<(String, Option<u16>, bool), &'static str> {
    if authority.is_empty() || authority.contains('@') {
        return Err("invalid authority or userinfo");
    }
    let (host, port_text, bracketed) = if let Some(inner) = authority.strip_prefix('[') {
        let Some((host, after)) = inner.split_once(']') else {
            return Err("invalid bracketed host");
        };
        if host.is_empty() || !host.contains(':') || after.contains(']') {
            return Err("invalid bracketed host");
        }
        let port_text = if after.is_empty() {
            None
        } else {
            Some(after.strip_prefix(':').ok_or("invalid port")?)
        };
        (host, port_text, true)
    } else {
        if authority.contains('[') || authority.contains(']') {
            return Err("invalid hostname");
        }
        let (host, port_text) = match authority.rsplit_once(':') {
            Some((host, port)) => {
                if host.contains(':') {
                    return Err("IPv6 hosts must be bracketed");
                }
                (host, Some(port))
            }
            None => (authority, None),
        };
        (host, port_text, false)
    };
    if host.is_empty()
        || host.chars().any(|ch| {
            ch.is_control()
                || ch.is_whitespace()
                || matches!(ch, '@' | '/' | '?' | '#' | '[' | ']' | '\\')
        })
    {
        return Err("missing or invalid hostname");
    }
    let port = match port_text {
        Some(value) => {
            if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err("invalid port");
            }
            match value.parse::<u16>() {
                Ok(0) | Err(_) => return Err("invalid port"),
                Ok(port) => Some(port),
            }
        }
        None => None,
    };
    Ok((host.to_lowercase(), port, bracketed))
}

fn hub_error(message: &str) -> ConfigError {
    config_error("HUB_URL", message)
}

fn time_zone(name: &str) -> Option<TimeZone> {
    if name.is_empty()
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains("..")
        || name.contains("//")
    {
        return None;
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '+' | '/' | '.'))
    {
        return None;
    }
    TimeZone::get(name).ok()
}

fn render_bool(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

fn render_duration(value: Duration) -> String {
    value.as_secs_f64().to_string()
}

fn render_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn render_optional_path(path: &Option<PathBuf>) -> String {
    match path {
        Some(path) => render_path(path),
        None => String::new(),
    }
}
