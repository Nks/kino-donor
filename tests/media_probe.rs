#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{File, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

use kino_donor::config::{Config, LandlockMode};
use kino_donor::media::probe::{parse, probe};
use kino_donor::media::sandbox::{media_slot, set_test_sandbox_exe};
use kino_donor::shutdown::Stop;
use kino_donor::types::ProbeOutcome;

static SANDBOX_EXE_INIT: Once = Once::new();
static SANDBOX_LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct SandboxLines;

impl log::Log for SandboxLines {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        let line = record.args().to_string();
        if record.level() == log::Level::Warn && line.contains("media sandbox") {
            SANDBOX_LINES.lock().unwrap().push(line);
        }
    }

    fn flush(&self) {}
}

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
    Config::from_lookup(&|name| match name {
        "HUB_URL" => Some(OsString::from("https://localhost")),
        "DONOR_TOKEN" => Some(OsString::from("test-token")),
        "ALLOW_INSECURE_HTTP" => Some(OsString::from("false")),
        "PLEDGED_MBPS" => Some(OsString::from("300")),
        "RATE_LIMIT_ENABLED" => Some(OsString::from("true")),
        "POOL_SIZE" => Some(OsString::from("8")),
        "MAX_ACTIVE_TRANSFERS" => Some(OsString::from("8")),
        "MAX_SUB_EXTRACTIONS" => Some(OsString::from("2")),
        "TRANSFER_SEMAPHORE_TIMEOUT_SEC" => Some(OsString::from("2")),
        "HEARTBEAT_INTERVAL_SEC" => Some(OsString::from("60")),
        "RESCAN_INTERVAL_SEC" => Some(OsString::from("86400")),
        "MTIME_CHECK_INTERVAL_SEC" => Some(OsString::from("3600")),
        "CATALOG_REFRESH_INTERVAL_SEC" => Some(OsString::from("86400")),
        "PAUSED_CATALOG_RETRY_SEC" => Some(OsString::from("600")),
        "PROBE_CACHE_FLUSH_EVERY" => Some(OsString::from("25")),
        "PROBE_FAIL_RETRY_SEC" => Some(OsString::from("600")),
        "SUB_FAIL_RETRY_SEC" => Some(OsString::from("1800")),
        "POOL_BACKOFF_BASE_SEC" => Some(OsString::from("1")),
        "POOL_BACKOFF_MAX_SEC" => Some(OsString::from("60")),
        "AUTH_REVOKED_RETRY_SEC" => Some(OsString::from("300")),
        "MOVIES_DIR" => Some(OsString::from("/tmp/movies")),
        "TV_DIR" => Some(OsString::from("/tmp/tv")),
        "EXCLUDE_DIRS" => Some(OsString::from("")),
        "PLEX_DB" => Some(OsString::from("")),
        "JELLYFIN_DB" => Some(OsString::from("")),
        "PROBE_CACHE" => Some(OsString::from("")),
        "ALLOWLIST_CACHE" => Some(OsString::from("")),
        "LOG_LEVEL" => Some(OsString::from("INFO")),
        "STATE_DIR" => Some(OsString::from("/tmp/state")),
        "TMPDIR" => Some(OsString::from("/tmp")),
        "LOG_FORMAT" => Some(OsString::from("text")),
        "FFMPEG_PATH" => Some(OsString::from("/usr/bin/ffmpeg")),
        "FFPROBE_PATH" => Some(OsString::from("/usr/bin/ffprobe")),
        "PROBE_TIMEOUT_SEC" => Some(OsString::from("10")),
        "SUB_MIN_READ_MBYTES_PER_SEC" => Some(OsString::from("1")),
        "SUB_TIMEOUT_MAX_SEC" => Some(OsString::from("300")),
        "SCAN_YIELD_TO_STREAMS" => Some(OsString::from("false")),
        "ROOT_MISSING_GRACE_SEC" => Some(OsString::from("60")),
        "HUB_CA_FILE" => Some(OsString::from("")),
        "LANDLOCK" => Some(OsString::from("auto")),
        "ALLOW_ROOT" => Some(OsString::from("false")),
        "CHILD_MEMORY_LIMIT_MB" => Some(OsString::from("512")),
        "DAILY_LIMIT_GB" => Some(OsString::from("0")),
        "MONTHLY_LIMIT_GB" => Some(OsString::from("0")),
        "ACTIVE_HOURS" => Some(OsString::from("")),
        "TZ" => Some(OsString::from("UTC")),
        "ACCESS_LOG" => Some(OsString::from("false")),
        _ => None,
    })
    .unwrap()
    .0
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
fn many_distinct_tag_keys_parse_within_one_second() {
    let mut raw = String::with_capacity(2_000_000);
    raw.push_str(r#"{"format":{"tags":{"#);
    for index in 0..100_000 {
        if index > 0 {
            raw.push(',');
        }
        write!(&mut raw, "\"key{index}\":null").unwrap();
    }
    raw.push_str("}}}");
    let started = Instant::now();
    let meta = parse(raw.as_bytes()).unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "parsing took {:?}",
        started.elapsed()
    );
    assert!(meta.tags.is_empty());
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
    let outcome = probe(&test_config(), &Stop::new(), file);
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
    let outcome = probe(&test_config(), &Stop::new(), File::open(&path).unwrap());
    assert!(matches!(outcome, ProbeOutcome::Failed { .. }));
}

#[test]
fn a_probe_that_waits_for_the_slot_sees_the_stop_signal() {
    let _held = media_slot(&|| false, None).unwrap();
    let stop = Stop::new();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn({
        let stop = stop.clone();
        move || {
            sender.send(probe(
                &test_config(),
                &stop,
                File::open("/dev/null").unwrap(),
            ))
        }
    });
    assert!(receiver.recv_timeout(Duration::from_millis(300)).is_err());
    stop.request();
    let outcome = receiver.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(matches!(outcome, ProbeOutcome::Failed { at_unix: 0 }));
}

#[test]
fn sandbox_that_cannot_start_is_one_warn_line() {
    ensure_sandbox_exe();
    log::set_logger(&SandboxLines).unwrap();
    log::set_max_level(log::LevelFilter::Warn);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("garbage.bin");
    std::fs::write(&path, b"not a media file").unwrap();
    let mut config = test_config();
    probe(&config, &Stop::new(), File::open(&path).unwrap());
    assert!(SANDBOX_LINES.lock().unwrap().is_empty());

    let liar = dir.path().join("liar");
    std::fs::write(
        &liar,
        "#!/bin/sh\necho 'sandbox-exec: a lie' >&2\nexit 125\n",
    )
    .unwrap();
    std::fs::set_permissions(&liar, Permissions::from_mode(0o700)).unwrap();
    config.ffprobe_path = liar;
    config.landlock = LandlockMode::Off;
    probe(&config, &Stop::new(), File::open(&path).unwrap());
    assert!(SANDBOX_LINES.lock().unwrap().is_empty());

    config.ffprobe_path = PathBuf::from("/nonexistent-kd-ffprobe");
    for _ in 0..2 {
        let outcome = probe(&config, &Stop::new(), File::open(&path).unwrap());
        assert!(matches!(outcome, ProbeOutcome::Failed { .. }));
    }
    let lines = SANDBOX_LINES.lock().unwrap();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("No such file"), "{lines:?}");
}
