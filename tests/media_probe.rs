#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::fs::File;
use std::path::PathBuf;
use std::time::Duration;

use std::sync::Once;

use kino_donor::config::{Config, HubUrl, LandlockMode, LogFormat, Secret};
use kino_donor::media::probe::{parse, probe};
use kino_donor::media::sandbox::set_test_sandbox_exe;
use kino_donor::types::ProbeOutcome;

static SANDBOX_EXE_INIT: Once = Once::new();

fn ensure_sandbox_exe() {
    SANDBOX_EXE_INIT.call_once(|| {
        let path = std::env::var("CARGO_BIN_EXE_kino-donor")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                std::env::current_exe()
                    .ok()
                    .and_then(|exe| {
                        exe.parent()
                            .and_then(|deps| deps.parent())
                            .map(|dir| dir.join("kino-donor"))
                    })
                    .unwrap_or_else(|| PathBuf::from("/proc/self/exe"))
            });
        set_test_sandbox_exe(path);
    });
}

fn test_config() -> Config {
    Config {
        hub: HubUrl {
            https: true,
            host: "localhost".to_owned(),
            port: 443,
            base: String::new(),
        },
        token: Secret::from("test-token"),
        allow_insecure_http: false,
        pledged_mbps: 300.0,
        rate_limit_enabled: true,
        pool_size: 8,
        max_active_transfers: 8,
        max_sub_extractions: 2,
        transfer_semaphore_timeout: Duration::from_secs(2),
        heartbeat_interval: Duration::from_secs(60),
        rescan_interval: Duration::from_secs(86_400),
        mtime_check_interval: Duration::from_secs(3_600),
        catalog_refresh_interval: Duration::from_secs(86_400),
        paused_catalog_retry: Duration::from_secs(600),
        probe_cache_flush_every: 25,
        probe_fail_retry: Duration::from_secs(600),
        sub_fail_retry: Duration::from_secs(1_800),
        pool_backoff_base: Duration::from_secs(1),
        pool_backoff_max: Duration::from_secs(60),
        auth_revoked_retry: Duration::from_secs(300),
        movies_dir: PathBuf::from("/tmp/movies"),
        tv_dir: PathBuf::from("/tmp/tv"),
        exclude_dirs: String::new(),
        plex_db: None,
        jellyfin_db: None,
        probe_cache: None,
        allowlist_cache: None,
        log_level: log::LevelFilter::Info,
        state_dir: PathBuf::from("/tmp/state"),
        tmpdir: PathBuf::from("/tmp"),
        log_format: LogFormat::Text,
        ffmpeg_path: PathBuf::from("/usr/bin/ffmpeg"),
        ffprobe_path: PathBuf::from("/usr/bin/ffprobe"),
        probe_timeout: Duration::from_secs(10),
        sub_min_read_mbytes_per_sec: 1.0,
        sub_timeout_max: Duration::from_secs(300),
        scan_yield_to_streams: false,
        root_missing_grace: Duration::from_secs(60),
        hub_ca_file: None,
        landlock: LandlockMode::Auto,
        allow_root: false,
        child_memory_limit_mb: 512,
        daily_limit_gb: 0.0,
        monthly_limit_gb: 0.0,
        active_hours: String::new(),
        tz: "UTC".to_owned(),
        access_log: false,
    }
}

#[test]
fn probe_json_vectors() {
    let text = include_str!("vectors/probe.json");
    let cases: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();
    for (index, case) in cases.iter().enumerate() {
        let raw = case["in"]["raw"].as_str().unwrap();
        let expected = &case["out"];
        let failed = expected
            .get("probe_failed")
            .is_some_and(|v| v.as_bool() == Some(true));
        if failed {
            assert!(parse(raw.as_bytes()).is_err(), "case {index} should fail");
            continue;
        }
        let meta =
            parse(raw.as_bytes()).unwrap_or_else(|_| panic!("case {index} should parse: {raw}"));
        assert_eq!(meta.br, expected["br"].as_f64().unwrap(), "case {index} br");
        assert_eq!(
            meta.dur,
            expected["dur"].as_f64().unwrap(),
            "case {index} dur"
        );
        assert_eq!(
            meta.h,
            expected["h"].as_u64().unwrap() as u32,
            "case {index} h"
        );
        assert_eq!(
            meta.w,
            expected["w"].as_u64().unwrap() as u32,
            "case {index} w"
        );
        assert_eq!(
            meta.res,
            expected["res"].as_str().unwrap(),
            "case {index} res"
        );
        assert_eq!(
            meta.tags,
            expected["tags"].as_str().unwrap(),
            "case {index} tags"
        );
    }
}

#[test]
fn duration_rounds_half_even() {
    let meta = parse(br#"{"format": {"duration": "1.25"}}"#).unwrap();
    assert_eq!(meta.dur, 1.2);
    let meta = parse(br#"{"format": {"duration": "1.35"}}"#).unwrap();
    assert_eq!(meta.dur, 1.4);
}

#[test]
fn non_finite_numbers_are_absent() {
    let meta = parse(br#"{"format": {"duration": "inf", "bit_rate": "nan"}}"#).unwrap();
    assert_eq!(meta.dur, 0.0);
    assert_eq!(meta.br, 12.0);
    let meta = parse(br#"{"format": {"duration": "-inf"}}"#).unwrap();
    assert_eq!(meta.dur, 0.0);
}

#[test]
fn duplicate_tag_key_keeps_first_place_last_value() {
    let meta =
        parse(br#"{"format": {"tags": {"artist": "first", "title": "x", "artist": "last"}}}"#)
            .unwrap();
    assert_eq!(meta.tags, "artist=last | title=x");
}

#[test]
fn na_values_fail() {
    assert!(parse(br#"{"format": {"bit_rate": "N/A", "duration": "12"}}"#).is_err());
    assert!(parse(br#"{"format": {"duration": "N/A"}}"#).is_err());
    assert!(parse(b"").is_err());
    assert!(parse(b"{}").is_err());
}

#[test]
fn real_ffprobe_reports_generated_file() {
    ensure_sandbox_exe();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sample.mp4");
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=320x240:rate=10",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1",
            "-c:v",
            "mpeg4",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    let file = File::open(&path).unwrap();
    let outcome = probe(&test_config(), file);
    let ProbeOutcome::Ok(meta) = outcome else {
        panic!("probe failed: {outcome:?}");
    };
    assert_eq!((meta.w, meta.h), (320, 240));
    assert_eq!(meta.res, "240p");
    assert!((meta.dur - 1.0).abs() < 0.2);
}

#[test]
fn garbage_input_fails() {
    ensure_sandbox_exe();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("garbage.bin");
    std::fs::write(&path, b"not a media file").unwrap();
    let outcome = probe(&test_config(), File::open(&path).unwrap());
    assert!(matches!(outcome, ProbeOutcome::Failed { .. }));
}
