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

use kino_donor::config::{Config, ConfigError, LandlockMode, LogFormat, leading_mbps};
use kino_donor::usage::{Window, parse_active_hours};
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
    assert_eq!(config.media_db_check_interval, Duration::from_secs(60));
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
    assert_eq!(config.log_format, LogFormat::Text);
    assert_eq!(config.ffmpeg_path, PathBuf::from("/usr/local/bin/ffmpeg"));
    assert_eq!(config.ffprobe_path, PathBuf::from("/usr/local/bin/ffprobe"));
    assert_eq!(config.probe_timeout, Duration::from_secs(20));
    assert_eq!(config.sub_min_read_mbytes_per_sec, 30.0);
    assert_eq!(config.sub_timeout_max, Duration::from_secs(3_600));
    assert!(config.scan_yield_to_streams);
    assert_eq!(config.root_missing_grace, Duration::from_secs(21_600));
    assert_eq!(config.hub_ca_file, None);
    assert_eq!(config.landlock, LandlockMode::Auto);
    assert!(!config.allow_root);
    assert_eq!(config.child_memory_limit_mb, 512);
    assert_eq!(config.daily_limit_gb, 0.0);
    assert_eq!(config.monthly_limit_gb, 0.0);
    assert!(config.active_hours.is_empty());
    assert_eq!(config.tz.iana_name(), Some("UTC"));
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
        "MEDIA_DB_CHECK_INTERVAL_SEC" => config.media_db_check_interval,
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
        ("MEDIA_DB_CHECK_INTERVAL_SEC", "1", 10.0),
        ("MEDIA_DB_CHECK_INTERVAL_SEC", "-1", 10.0),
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
fn zero_switches_the_database_check_off() {
    let (config, warnings) = parse_with_token(&[("MEDIA_DB_CHECK_INTERVAL_SEC", "0")]).unwrap();
    assert_eq!(config.media_db_check_interval, Duration::ZERO);
    assert!(warnings.is_empty());
    assert!(
        config
            .render()
            .contains("\nMEDIA_DB_CHECK_INTERVAL_SEC=0\n")
    );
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
        "MEDIA_DB_CHECK_INTERVAL_SEC",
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
fn folders_must_not_be_the_root_folder() {
    let temp = tempfile::tempdir().unwrap();
    let link = temp.path().join("link");
    std::os::unix::fs::symlink("/", &link).unwrap();
    for name in [
        "MOVIES_DIR",
        "TV_DIR",
        "STATE_DIR",
        "TMPDIR",
        "PLEX_DB",
        "JELLYFIN_DB",
        "PROBE_CACHE",
        "HUB_CA_FILE",
        "FFMPEG_PATH",
        "FFPROBE_PATH",
    ] {
        for value in ["/", "//", "/tmp/..", link.to_str().unwrap()] {
            let error = parse_with_token(&[(name, value)]).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("{name}: must not be the root folder /")
            );
            assert_eq!(error.exit_code(), 2);
        }
        assert!(parse_with_token(&[(name, temp.path().to_str().unwrap())]).is_ok());
        let in_root = link.join("kino-missing");
        for value in ["/kino-missing", in_root.to_str().unwrap()] {
            let parsed = parse_with_token(&[("STATE_DIR", "/state"), (name, value)]);
            assert!(parsed.is_ok(), "{name}={value}");
            let without_state = parse_with_token(&[(name, value)]);
            if name == "PROBE_CACHE" {
                assert_eq!(
                    without_state.unwrap_err().to_string(),
                    "PROBE_CACHE: must not lie directly in the root folder / unless STATE_DIR is set"
                );
            } else {
                assert!(without_state.is_ok(), "{name}={value}");
            }
        }
    }
}

#[test]
fn hub_relay_takes_the_port_of_the_hub_unless_it_names_one() {
    for (value, host, port, shown) in [
        ("relay", "relay", 8443, "relay:8443"),
        (" Relay:9000 ", "relay", 9000, "relay:9000"),
        ("10.0.0.2", "10.0.0.2", 8443, "10.0.0.2:8443"),
        ("[fd00::2]", "fd00::2", 8443, "[fd00::2]:8443"),
        ("[fd00::2]:9000", "fd00::2", 9000, "[fd00::2]:9000"),
    ] {
        let (config, _) = parse_with_token(&[
            ("HUB_URL", "https://hub.example:8443"),
            ("HUB_RELAY", value),
        ])
        .unwrap();
        let relay = config.hub_relay.as_ref().unwrap();
        assert_eq!((relay.host.as_str(), relay.port), (host, port), "{value}");
        assert!(config.render().contains(&format!("HUB_RELAY={shown}\n")));
        assert_eq!(config.hub.host, "hub.example");
    }
    let (config, _) = parse_with_token(&[("HUB_RELAY", " ")]).unwrap();
    assert_eq!(config.hub_relay, None);
}

#[test]
fn hub_relay_refuses_what_is_not_an_address_and_a_hub_without_tls() {
    for value in [
        "https://relay",
        "relay/",
        "user@relay",
        "re lay",
        "relay:",
        "relay:0",
        "relay:65536",
        "relay:x",
        "fd00::2",
    ] {
        let error = parse_with_token(&[("HUB_RELAY", value)]).unwrap_err();
        assert_eq!(error.variable, "HUB_RELAY", "{value}");
    }
    let error = parse_with_token(&[
        ("HUB_URL", "http://hub.example"),
        ("ALLOW_INSECURE_HTTP", "1"),
        ("HUB_RELAY", "relay"),
    ])
    .unwrap_err();
    assert_eq!(error.variable, "HUB_RELAY");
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
fn a_speed_limit_that_cannot_be_read_stops_the_start() {
    for name in ["PLEDGED_MBPS", "RATE_LIMIT_MBPS", "MAX_MBPS"] {
        for raw in [".5", "~50", "fast", "+5", ","] {
            let error = parse_with_token(&[(name, raw)]).unwrap_err();
            assert_eq!(error.variable, name, "{raw}");
            assert!(error.message.contains("start with a number"), "{error}");
        }
        for raw in ["1,000", " 1,000 ", "12,345 mbps", "1,000,000", "0,500"] {
            let error = parse_with_token(&[(name, raw)]).unwrap_err();
            assert_eq!(error.variable, name, "{raw}");
            assert!(error.message.contains("1 or 1000"), "{error}");
        }
    }
    for (raw, expected) in [
        ("", 300.0),
        ("0", 0.0),
        ("50 mbps", 50.0),
        ("1,5", 1.5),
        ("1,25", 1.25),
        ("1,0000", 1.0),
        ("1.000", 1.0),
        ("1,", 1.0),
        ("50 to 1,000", 50.0),
    ] {
        let (config, warnings) = parse_with_token(&[("PLEDGED_MBPS", raw)]).unwrap();
        assert_eq!(config.pledged_mbps, expected, "{raw}");
        assert!(warnings.is_empty(), "{warnings:?}");
    }
}

#[test]
fn active_hours_follow_the_usage_parser() {
    for (raw, shown) in [
        ("18:00-24:00", "18:00-24:00"),
        ("00:00-24:00", "00:00-24:00"),
        ("22:00-02:00, 09:05-10:00", "22:00-02:00,09:05-10:00"),
        (" ", ""),
    ] {
        let (config, _) = parse_with_token(&[("ACTIVE_HOURS", raw)]).unwrap();
        let line = format!("\nACTIVE_HOURS={shown}\n");
        assert!(config.render().contains(&line), "{raw}");
        assert_eq!(config.active_hours, parse_active_hours(shown).unwrap());
    }
    for (raw, reason) in [
        ("00:00-00:00", "empty"),
        ("24:01-02:00", "24:01"),
        ("09:00", "09:00"),
    ] {
        let error = parse_with_token(&[("ACTIVE_HOURS", raw)]).unwrap_err();
        assert_eq!(error.variable, "ACTIVE_HOURS");
        assert!(error.message.contains(reason), "{}", error.message);
    }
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
            raw.as_deref().and_then(leading_mbps).unwrap_or(default),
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
fn webhook_port_needs_a_long_token_without_special_characters() {
    let parse_hook = |port: &str, token: &str| {
        parse_with_token(&[("WEBHOOK_PORT", port), ("WEBHOOK_TOKEN", token)])
    };
    let (config, _) = parse_hook("", "0123456789abcdef").unwrap();
    assert!(config.webhook.is_none());
    for port in ["1023", "0", "65536", "-1", "80 80", "http"] {
        let error = parse_hook(port, "0123456789abcdef").unwrap_err();
        assert_eq!(error.variable, "WEBHOOK_PORT", "{port}");
    }
    let long = "x".repeat(513);
    for token in [
        "",
        "0123456789abcde",
        "0123456789abcdef/",
        "0123456789abcdef%",
        "0123456789 abcdef",
        "0123456789abcdefé",
        &long,
    ] {
        let error = parse_hook("8099", token).unwrap_err();
        assert_eq!(error.variable, "WEBHOOK_TOKEN", "{token}");
        assert!(token.is_empty() || !error.to_string().contains(token));
    }
    for port in ["1024", " 65535 "] {
        let (config, _) = parse_hook(port, " 0123.56~89_bc-ef ").unwrap();
        let hook = config.webhook.as_ref().unwrap();
        assert_eq!(hook.port.to_string(), port.trim());
        assert_eq!(hook.token.expose(), "0123.56~89_bc-ef");
        for shown in [config.render(), format!("{config:?}")] {
            assert!(shown.contains(port.trim()));
            assert!(!shown.contains("0123.56"), "{shown}");
        }
        assert!(config.render().contains("\nWEBHOOK_TOKEN=[redacted]\n"));
    }
}

#[test]
fn webhook_token_file_wins() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("webhook-token");
    let entries = [
        ("WEBHOOK_PORT", "8099"),
        ("WEBHOOK_TOKEN", "direct-token-0123"),
        ("WEBHOOK_TOKEN_FILE", path.to_str().unwrap()),
    ];
    let error = parse_with_token(&entries).unwrap_err();
    assert_eq!(error.variable, "WEBHOOK_TOKEN_FILE");
    std::fs::write(&path, "file-token-0123456\n").unwrap();
    let (config, _) = parse_with_token(&entries).unwrap();
    assert_eq!(config.webhook.unwrap().token.expose(), "file-token-0123456");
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

#[test]
fn blank_values_use_defaults() {
    let names = [
        "HUB_URL",
        "ALLOW_INSECURE_HTTP",
        "PLEDGED_MBPS",
        "RATE_LIMIT_MBPS",
        "MAX_MBPS",
        "RATE_LIMIT_ENABLED",
        "POOL_SIZE",
        "MAX_ACTIVE_TRANSFERS",
        "MAX_SUB_EXTRACTIONS",
        "TRANSFER_SEMAPHORE_TIMEOUT_SEC",
        "HEARTBEAT_INTERVAL_SEC",
        "RESCAN_INTERVAL_SEC",
        "MTIME_CHECK_INTERVAL_SEC",
        "MEDIA_DB_CHECK_INTERVAL_SEC",
        "CATALOG_REFRESH_INTERVAL_SEC",
        "PAUSED_CATALOG_RETRY_SEC",
        "PROBE_CACHE_FLUSH_EVERY",
        "PROBE_FAIL_RETRY_SEC",
        "SUB_FAIL_RETRY_SEC",
        "POOL_BACKOFF_BASE_SEC",
        "POOL_BACKOFF_MAX_SEC",
        "AUTH_REVOKED_RETRY_SEC",
        "MOVIES_DIR",
        "TV_DIR",
        "EXCLUDE_DIRS",
        "WEBHOOK_PORT",
        "PLEX_DB",
        "JELLYFIN_DB",
        "PROBE_CACHE",
        "ALLOWLIST_CACHE",
        "LOG_LEVEL",
        "STATE_DIR",
        "TMPDIR",
        "LOG_FORMAT",
        "FFMPEG_PATH",
        "FFPROBE_PATH",
        "PROBE_TIMEOUT_SEC",
        "SUB_MIN_READ_MBYTES_PER_SEC",
        "SUB_TIMEOUT_MAX_SEC",
        "SCAN_YIELD_TO_STREAMS",
        "ROOT_MISSING_GRACE_SEC",
        "HUB_CA_FILE",
        "HUB_RELAY",
        "PARANOID_MODE",
        "LANDLOCK",
        "ALLOW_ROOT",
        "CHILD_MEMORY_LIMIT_MB",
        "DAILY_LIMIT_GB",
        "MONTHLY_LIMIT_GB",
        "ACTIVE_HOURS",
        "TZ",
        "ACCESS_LOG",
        "DONOR_TOKEN_FILE",
    ];
    for name in names {
        let (_, warnings) = parse_with_token(&[(name, " \t")]).unwrap();
        assert!(warnings.is_empty(), "{name}");
    }
    let (config, _) = parse_with_token(&[
        ("POOL_SIZE", ""),
        ("LOG_LEVEL", " "),
        ("TZ", ""),
        ("LANDLOCK", ""),
        ("LOG_FORMAT", ""),
        ("RATE_LIMIT_ENABLED", ""),
        ("ALLOW_ROOT", ""),
    ])
    .unwrap();
    assert_eq!(config.pool_size, 8);
    assert_eq!(config.log_level, LevelFilter::Info);
    assert_eq!(config.tz.iana_name(), Some("UTC"));
    assert_eq!(config.landlock, LandlockMode::Auto);
    assert_eq!(config.log_format, LogFormat::Text);
    assert!(config.rate_limit_enabled);
    assert!(!config.allow_root);
}

#[test]
fn positive_minimums_and_duration_maximum_are_enforced() {
    let (config, warnings) = parse_with_token(&[
        ("PROBE_TIMEOUT_SEC", "0"),
        ("SUB_MIN_READ_MBYTES_PER_SEC", "0"),
        ("SUB_TIMEOUT_MAX_SEC", "0"),
        ("CHILD_MEMORY_LIMIT_MB", "0"),
    ])
    .unwrap();
    assert_eq!(config.probe_timeout, Duration::from_secs(1));
    assert_eq!(config.sub_min_read_mbytes_per_sec, 1.0);
    assert_eq!(config.sub_timeout_max, Duration::from_secs(90));
    assert_eq!(config.child_memory_limit_mb, 64);
    for name in [
        "PROBE_TIMEOUT_SEC",
        "SUB_MIN_READ_MBYTES_PER_SEC",
        "SUB_TIMEOUT_MAX_SEC",
        "CHILD_MEMORY_LIMIT_MB",
    ] {
        assert!(warnings.iter().any(|warning| warning.contains(name)));
    }
    let durations = [
        "TRANSFER_SEMAPHORE_TIMEOUT_SEC",
        "HEARTBEAT_INTERVAL_SEC",
        "RESCAN_INTERVAL_SEC",
        "MTIME_CHECK_INTERVAL_SEC",
        "MEDIA_DB_CHECK_INTERVAL_SEC",
        "CATALOG_REFRESH_INTERVAL_SEC",
        "PAUSED_CATALOG_RETRY_SEC",
        "PROBE_FAIL_RETRY_SEC",
        "SUB_FAIL_RETRY_SEC",
        "POOL_BACKOFF_BASE_SEC",
        "POOL_BACKOFF_MAX_SEC",
        "AUTH_REVOKED_RETRY_SEC",
        "PROBE_TIMEOUT_SEC",
        "SUB_TIMEOUT_MAX_SEC",
        "ROOT_MISSING_GRACE_SEC",
    ];
    for name in durations {
        let (config, warnings) = parse_with_token(&[(name, "1e20")]).unwrap();
        assert_eq!(
            duration_field(&config, name),
            Duration::from_secs(31_622_400),
            "{name}"
        );
        assert!(warnings.iter().any(|warning| warning.contains(name)));
    }
}

#[test]
fn invalid_limits_and_negative_pledges_are_errors() {
    for name in ["DAILY_LIMIT_GB", "MONTHLY_LIMIT_GB"] {
        for value in ["-1", "NaN", "inf", "-inf"] {
            let error = parse_with_token(&[(name, value)]).unwrap_err();
            assert_eq!(error.variable, name);
        }
    }
    for name in ["PLEDGED_MBPS", "RATE_LIMIT_MBPS", "MAX_MBPS"] {
        let error = parse_with_token(&[(name, " -5")]).unwrap_err();
        assert_eq!(error.variable, name);
    }
    let (config, _) = parse_with_token(&[
        ("DAILY_LIMIT_GB", "0"),
        ("MONTHLY_LIMIT_GB", "0"),
        ("PLEDGED_MBPS", "0"),
    ])
    .unwrap();
    assert_eq!(config.daily_limit_gb, 0.0);
    assert_eq!(config.monthly_limit_gb, 0.0);
    assert_eq!(config.pledged_mbps, 0.0);
}

#[test]
fn typed_formats_log_levels_and_time_zones_are_validated() {
    let (config, _) = parse_with_token(&[
        ("LOG_FORMAT", " JSON "),
        ("LANDLOCK", " Require "),
        ("LOG_LEVEL", "critical"),
        ("TZ", "America/New_York"),
        ("ACTIVE_HOURS", "01:00-02:00"),
    ])
    .unwrap();
    assert_eq!(config.log_format, LogFormat::Json);
    assert_eq!(config.landlock, LandlockMode::Require);
    assert_eq!(config.log_level, LevelFilter::Error);
    assert_eq!(config.tz.iana_name(), Some("America/New_York"));
    assert_eq!(config.active_hours, [Window::new(60, 120)]);
    assert!(config.render().contains("LOG_FORMAT=json"));
    assert!(config.render().contains("LANDLOCK=require"));
    assert!(config.render().contains("\nTZ=America/New_York\n"));
    for (raw, expected) in [
        ("CRITICAL", LevelFilter::Error),
        ("FATAL", LevelFilter::Error),
        ("NOTSET", LevelFilter::Trace),
    ] {
        let (config, _) = parse_with_token(&[("LOG_LEVEL", raw)]).unwrap();
        assert_eq!(config.log_level, expected);
    }
    let error = parse_with_token(&[("TZ", "Not/A_Real_Zone")]).unwrap_err();
    assert_eq!(error.variable, "TZ");
    assert!(!error.to_string().contains("Not/A_Real_Zone"));
}

#[test]
fn rejected_tokens_do_not_echo_their_values() {
    for token in ["bad token", "bad\ntoken", "super-secret!"] {
        let error = parse(&[("DONOR_TOKEN", token)]).unwrap_err();
        assert!(!error.to_string().contains(token));
    }
    let error = parse(&[("DONOR_TOKEN", "")]).unwrap_err();
    assert_eq!(error.variable, "DONOR_TOKEN");
    let temp = tempfile::tempdir().unwrap();
    let token_path = temp.path().join("token");
    std::fs::write(&token_path, "bad token").unwrap();
    let error = parse(&[("DONOR_TOKEN_FILE", token_path.to_str().unwrap())]).unwrap_err();
    assert!(!error.to_string().contains("bad token"));
    let missing_path = temp.path().join("missing-token");
    let error = parse(&[
        ("DONOR_TOKEN", "super-secret"),
        ("DONOR_TOKEN_FILE", missing_path.to_str().unwrap()),
    ])
    .unwrap_err();
    assert_eq!(error.variable, "DONOR_TOKEN_FILE");
    assert!(!error.to_string().contains("super-secret"));
    assert!(error.message.contains("No such file"), "{error}");
    let folder = temp.path().to_str().unwrap();
    let error = parse(&[("DONOR_TOKEN_FILE", folder)]).unwrap_err();
    assert!(error.message.contains("Is a directory"), "{error}");
}

#[test]
fn a_token_file_is_read_up_to_a_limit() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("token");
    let read = |bytes: usize| {
        std::fs::write(&path, "x".repeat(bytes)).unwrap();
        parse(&[("DONOR_TOKEN_FILE", path.to_str().unwrap())])
    };
    assert_eq!(read(16 * 1024).unwrap().0.token.expose().len(), 16 * 1024);
    let error = read(16 * 1024 + 1).unwrap_err();
    assert_eq!(error.variable, "DONOR_TOKEN_FILE");
    assert!(error.message.contains("too large"), "{error}");
}

#[cfg(unix)]
#[test]
fn token_file_permission_warning_is_reported() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let token_path = temp.path().join("token");
    std::fs::write(&token_path, "file-token").unwrap();
    let mut permissions = std::fs::metadata(&token_path).unwrap().permissions();
    permissions.set_mode(0o644);
    std::fs::set_permissions(&token_path, permissions).unwrap();
    let (config, warnings) = parse(&[("DONOR_TOKEN_FILE", token_path.to_str().unwrap())]).unwrap();
    assert_eq!(config.token.expose(), "file-token");
    assert!(
        warnings
            .iter()
            .any(|warning| { warning == "DONOR_TOKEN_FILE is readable by group or others" })
    );
}
