#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use kino_donor::config::{Config, ConfigError, parse_pledged_mbps};
use log::LevelFilter;
use serde_json::Value;

fn parse(entries: &[(&str, &str)]) -> Result<(Config, Vec<String>), ConfigError> {
    let values: HashMap<&str, &str> = entries.iter().copied().collect();
    Config::from_lookup(&|name| values.get(name).map(|value| OsString::from(*value)))
}

fn parse_with_token(entries: &[(&str, &str)]) -> Result<(Config, Vec<String>), ConfigError> {
    let mut all = vec![("DONOR_TOKEN", "test-token")];
    all.extend_from_slice(entries);
    parse(&all)
}

#[test]
fn defaults_cover_every_variable() {
    let (config, warnings) = parse_with_token(&[]).unwrap();
    assert!(warnings.is_empty());
    assert!(config.hub.https);
    assert_eq!(config.hub.host, "kino.vas3k.cloud");
    assert_eq!(config.hub.port, 443);
    assert_eq!(config.hub.base, "https://kino.vas3k.cloud");
    assert_eq!(config.token.expose(), "test-token");
    assert!(!config.allow_insecure_http);
    assert_eq!(config.pledged_mbps, 300.0);
    assert!(config.rate_limit_enabled);
    assert_eq!(config.pool_size, 8);
    assert_eq!(config.max_active_transfers, 8);
    assert_eq!(config.max_sub_extractions, 2);
    assert_eq!(config.transfer_semaphore_timeout, Duration::from_secs(2));
    assert_eq!(config.heartbeat_interval, Duration::from_secs(60));
    assert_eq!(config.rescan_interval, Duration::from_secs(86_400));
    assert_eq!(config.mtime_check_interval, Duration::from_secs(3_600));
    assert_eq!(config.catalog_refresh_interval, Duration::from_secs(86_400));
    assert_eq!(config.paused_catalog_retry, Duration::from_secs(600));
    assert_eq!(config.probe_cache_flush_every, 25);
    assert_eq!(config.probe_fail_retry, Duration::from_secs(600));
    assert_eq!(config.sub_fail_retry, Duration::from_secs(1_800));
    assert_eq!(config.pool_backoff_base, Duration::from_secs(1));
    assert_eq!(config.pool_backoff_max, Duration::from_secs(60));
    assert_eq!(config.auth_revoked_retry, Duration::from_secs(300));
    assert_eq!(config.movies_dir, PathBuf::from("/media/movies"));
    assert_eq!(config.tv_dir, PathBuf::from("/media/tv"));
    assert_eq!(config.exclude_dirs, "");
    assert_eq!(config.plex_db, None);
    assert_eq!(config.jellyfin_db, None);
    assert_eq!(config.probe_cache, None);
    assert_eq!(config.allowlist_cache, None);
    assert_eq!(config.log_level, LevelFilter::Info);
    assert_eq!(config.state_dir, PathBuf::from("/state"));
    assert_eq!(config.tmpdir, PathBuf::from("/tmp"));
    assert_eq!(config.log_format, "text");
    assert_eq!(config.ffmpeg_path, PathBuf::from("/usr/local/bin/ffmpeg"));
    assert_eq!(config.ffprobe_path, PathBuf::from("/usr/local/bin/ffprobe"));
    assert_eq!(config.probe_timeout, Duration::from_secs(20));
    assert_eq!(config.sub_min_read_mbytes_per_sec, 30.0);
    assert_eq!(config.sub_timeout_max, Duration::from_secs(3_600));
    assert!(config.scan_yield_to_streams);
    assert_eq!(config.root_missing_grace, Duration::from_secs(21_600));
    assert_eq!(config.hub_ca_file, None);
    assert_eq!(config.landlock, "auto");
    assert!(!config.allow_root);
    assert_eq!(config.child_memory_limit_mb, 512);
    assert_eq!(config.daily_limit_gb, 0.0);
    assert_eq!(config.monthly_limit_gb, 0.0);
    assert_eq!(config.active_hours, "");
    assert_eq!(config.tz, "UTC");
    assert!(config.access_log);
}

#[test]
fn integer_clamps_warn_and_bounds_are_applied() {
    for (raw, expected) in [("1", 2), ("25", 24)] {
        let (config, warnings) = parse_with_token(&[("POOL_SIZE", raw)]).unwrap();
        assert_eq!(config.pool_size, expected);
        assert!(warnings.iter().any(|warning| warning.contains("POOL_SIZE")));
    }
    let (config, warnings) = parse_with_token(&[("MAX_ACTIVE_TRANSFERS", "0")]).unwrap();
    assert_eq!(config.max_active_transfers, 1);
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("MAX_ACTIVE_TRANSFERS"))
    );
    let (config, warnings) = parse_with_token(&[("MAX_SUB_EXTRACTIONS", "0")]).unwrap();
    assert_eq!(config.max_sub_extractions, 1);
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("MAX_SUB_EXTRACTIONS"))
    );
    let (config, warnings) = parse_with_token(&[("PROBE_CACHE_FLUSH_EVERY", "0")]).unwrap();
    assert_eq!(config.probe_cache_flush_every, 1);
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("PROBE_CACHE_FLUSH_EVERY"))
    );
}

fn duration_field(config: &Config, name: &str) -> Duration {
    match name {
        "TRANSFER_SEMAPHORE_TIMEOUT_SEC" => config.transfer_semaphore_timeout,
        "HEARTBEAT_INTERVAL_SEC" => config.heartbeat_interval,
        "RESCAN_INTERVAL_SEC" => config.rescan_interval,
        "MTIME_CHECK_INTERVAL_SEC" => config.mtime_check_interval,
        "CATALOG_REFRESH_INTERVAL_SEC" => config.catalog_refresh_interval,
        "PAUSED_CATALOG_RETRY_SEC" => config.paused_catalog_retry,
        "PROBE_FAIL_RETRY_SEC" => config.probe_fail_retry,
        "SUB_FAIL_RETRY_SEC" => config.sub_fail_retry,
        "POOL_BACKOFF_BASE_SEC" => config.pool_backoff_base,
        "POOL_BACKOFF_MAX_SEC" => config.pool_backoff_max,
        "AUTH_REVOKED_RETRY_SEC" => config.auth_revoked_retry,
        "PROBE_TIMEOUT_SEC" => config.probe_timeout,
        "SUB_TIMEOUT_MAX_SEC" => config.sub_timeout_max,
        "ROOT_MISSING_GRACE_SEC" => config.root_missing_grace,
        _ => panic!("unknown duration"),
    }
}

#[test]
fn duration_clamps_warn_and_bounds_are_applied() {
    let cases = [
        ("TRANSFER_SEMAPHORE_TIMEOUT_SEC", "0", 0.1),
        ("HEARTBEAT_INTERVAL_SEC", "1", 10.0),
        ("RESCAN_INTERVAL_SEC", "1", 60.0),
        ("MTIME_CHECK_INTERVAL_SEC", "1", 30.0),
        ("CATALOG_REFRESH_INTERVAL_SEC", "1", 300.0),
        ("PAUSED_CATALOG_RETRY_SEC", "1", 60.0),
        ("PROBE_FAIL_RETRY_SEC", "1", 30.0),
        ("SUB_FAIL_RETRY_SEC", "1", 60.0),
        ("POOL_BACKOFF_BASE_SEC", "0", 0.1),
        ("POOL_BACKOFF_MAX_SEC", "0", 1.0),
        ("AUTH_REVOKED_RETRY_SEC", "1", 5.0),
    ];
    for (name, raw, expected) in cases {
        let (config, warnings) = parse_with_token(&[(name, raw)]).unwrap();
        assert_eq!(
            duration_field(&config, name),
            Duration::from_secs_f64(expected)
        );
        assert!(warnings.iter().any(|warning| warning.contains(name)));
    }
}

#[test]
fn bad_values_name_the_variable() {
    let booleans = [
        "ALLOW_INSECURE_HTTP",
        "RATE_LIMIT_ENABLED",
        "SCAN_YIELD_TO_STREAMS",
        "ALLOW_ROOT",
        "ACCESS_LOG",
    ];
    for name in booleans {
        let error = parse_with_token(&[(name, "maybe")]).unwrap_err();
        assert_eq!(error.variable, name);
        assert_eq!(error.exit_code(), 2);
    }
    let numbers = [
        "POOL_SIZE",
        "MAX_ACTIVE_TRANSFERS",
        "MAX_SUB_EXTRACTIONS",
        "TRANSFER_SEMAPHORE_TIMEOUT_SEC",
        "HEARTBEAT_INTERVAL_SEC",
        "RESCAN_INTERVAL_SEC",
        "MTIME_CHECK_INTERVAL_SEC",
        "CATALOG_REFRESH_INTERVAL_SEC",
        "PAUSED_CATALOG_RETRY_SEC",
        "PROBE_CACHE_FLUSH_EVERY",
        "PROBE_FAIL_RETRY_SEC",
        "SUB_FAIL_RETRY_SEC",
        "POOL_BACKOFF_BASE_SEC",
        "POOL_BACKOFF_MAX_SEC",
        "AUTH_REVOKED_RETRY_SEC",
        "PROBE_TIMEOUT_SEC",
        "SUB_MIN_READ_MBYTES_PER_SEC",
        "SUB_TIMEOUT_MAX_SEC",
        "ROOT_MISSING_GRACE_SEC",
        "CHILD_MEMORY_LIMIT_MB",
        "DAILY_LIMIT_GB",
        "MONTHLY_LIMIT_GB",
    ];
    for name in numbers {
        let error = parse_with_token(&[(name, "not-a-number")]).unwrap_err();
        assert_eq!(error.variable, name);
    }
    for (name, value) in [
        ("LOG_LEVEL", "verbose"),
        ("LOG_FORMAT", "yaml"),
        ("LANDLOCK", "sometimes"),
        ("ACTIVE_HOURS", "25:00-26:00"),
        ("TZ", "/invalid"),
        ("FFMPEG_PATH", "relative/ffmpeg"),
        ("FFPROBE_PATH", "relative/ffprobe"),
    ] {
        let error = parse_with_token(&[(name, value)]).unwrap_err();
        assert_eq!(error.variable, name);
    }
}

#[test]
fn booleans_accept_all_documented_spellings() {
    for value in ["1", "true", "yes", "on", "TRUE", " Yes "] {
        let (config, _) = parse_with_token(&[("ACCESS_LOG", value)]).unwrap();
        assert!(config.access_log);
    }
    for value in ["0", "false", "no", "off", "FALSE", " Off "] {
        let (config, _) = parse_with_token(&[("ACCESS_LOG", value)]).unwrap();
        assert!(!config.access_log);
    }
}

#[test]
fn pledged_aliases_and_precedence_match_python() {
    for (name, raw, expected) in [
        ("RATE_LIMIT_MBPS", "100.5", 100.5),
        ("MAX_MBPS", "200,25mbps", 200.25),
    ] {
        let (config, _) = parse_with_token(&[(name, raw)]).unwrap();
        assert_eq!(config.pledged_mbps, expected);
    }
    let (config, _) = parse_with_token(&[
        ("PLEDGED_MBPS", "100"),
        ("RATE_LIMIT_MBPS", "200"),
        ("MAX_MBPS", "300"),
    ])
    .unwrap();
    assert_eq!(config.pledged_mbps, 100.0);
    let (config, _) = parse_with_token(&[
        ("PLEDGED_MBPS", ""),
        ("RATE_LIMIT_MBPS", "200"),
        ("MAX_MBPS", "300"),
    ])
    .unwrap();
    assert_eq!(config.pledged_mbps, 200.0);
}

#[test]
fn all_pledged_vector_cases_pass() {
    let vectors: Vec<Value> = serde_json::from_str(include_str!("vectors/mbps.json")).unwrap();
    for vector in vectors {
        let input = vector.get("in").unwrap();
        let default = input.get("default").unwrap().as_f64().unwrap();
        let expected = vector.get("out").unwrap().as_f64().unwrap();
        let raw = match input.get("raw").unwrap() {
            Value::Null => None,
            Value::String(value) => Some(value.clone()),
            Value::Bool(false) => Some(String::new()),
            Value::Number(number) if number.as_f64() == Some(0.0) => Some(String::new()),
            _ => panic!("unsupported vector input"),
        };
        assert_eq!(
            parse_pledged_mbps(raw.as_deref(), default),
            expected,
            "vector {vector}"
        );
    }
}

#[test]
fn token_file_wins_and_probe_cache_supplies_state_dir() {
    let temp = tempfile::tempdir().unwrap();
    let token_path = temp.path().join("donor-token");
    std::fs::write(&token_path, " file-token\n").unwrap();
    let (config, _) = parse(&[
        ("DONOR_TOKEN", "direct-token"),
        ("DONOR_TOKEN_FILE", token_path.to_str().unwrap()),
    ])
    .unwrap();
    assert_eq!(config.token.expose(), "file-token");

    let (config, _) = parse_with_token(&[("PROBE_CACHE", "/cache/probe.json")]).unwrap();
    assert_eq!(config.state_dir, PathBuf::from("/cache"));
    let (config, _) = parse_with_token(&[
        ("PROBE_CACHE", "/cache/probe.json"),
        ("STATE_DIR", "/other-state"),
    ])
    .unwrap();
    assert_eq!(config.state_dir, PathBuf::from("/other-state"));
}

#[test]
fn render_and_debug_redact_the_token() {
    let (config, _) = parse(&[("DONOR_TOKEN", "super-secret")]).unwrap();
    let rendered = config.render();
    let debug = format!("{config:?}");
    assert!(rendered.contains("DONOR_TOKEN=[redacted]"));
    assert!(!rendered.contains("super-secret"));
    assert!(!debug.contains("super-secret"));
    assert!(debug.contains("[redacted]"));
}

#[test]
fn hub_validation_rejects_userinfo_query_and_fragment_without_echoing_input() {
    for hub in [
        "https://user:password@example.com",
        "https://example.com/path?token=super-secret",
        "https://example.com/path#super-secret",
        "http://example.com",
    ] {
        let error = parse(&[("DONOR_TOKEN", "super-secret"), ("HUB_URL", hub)]).unwrap_err();
        assert_eq!(error.variable, "HUB_URL");
        assert!(!error.to_string().contains("super-secret"));
        assert!(!error.to_string().contains(hub));
    }
}
