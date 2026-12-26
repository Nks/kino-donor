use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use log::LevelFilter;
use zeroize::Zeroize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubUrl {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub base: String,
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
pub struct Config {
    pub hub: HubUrl,
    pub token: Secret,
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
    pub log_format: String,
    pub ffmpeg_path: PathBuf,
    pub ffprobe_path: PathBuf,
    pub probe_timeout: Duration,
    pub sub_min_read_mbytes_per_sec: f64,
    pub sub_timeout_max: Duration,
    pub scan_yield_to_streams: bool,
    pub root_missing_grace: Duration,
    pub hub_ca_file: Option<PathBuf>,
    pub landlock: String,
    pub allow_root: bool,
    pub child_memory_limit_mb: u64,
}
