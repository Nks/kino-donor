#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs as unix_fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use jiff::Timestamp;
use kino_donor::config::Config;
use kino_donor::usage::{ManualClock, PauseReason, Usage, Window, parse_active_hours};
use log::{Log, Metadata, Record};
use serde_json::Value;
use tempfile::tempdir;

static LOG_RECORDS: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct TestLogger;

impl Log for TestLogger {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &Record<'_>) {
        LOG_RECORDS
            .lock()
            .expect("log records")
            .push(record.args().to_string());
    }

    fn flush(&self) {}
}

static TEST_LOGGER: TestLogger = TestLogger;

fn ts(value: &str) -> Timestamp {
    value.parse().expect("valid timestamp")
}

fn config(state_dir: &Path, extra: &[(&str, &str)]) -> Config {
    let mut values: HashMap<&str, &str> = HashMap::new();
    values.insert("DONOR_TOKEN", "test-token");
    values.insert("STATE_DIR", state_dir.to_str().expect("utf-8 path"));
    for (name, value) in extra {
        values.insert(name, value);
    }
    let (config, _) =
        Config::from_lookup(&|name| values.get(name).map(|value| OsString::from(*value)))
            .expect("config parses");
    config
}

fn open_at(config: &Config, clock: &ManualClock) -> Usage {
    Usage::open_at(config, clock.clone()).expect("usage opens")
}

fn usage_path(dir: &Path) -> PathBuf {
    dir.join("usage.json")
}

fn pause_path(dir: &Path) -> PathBuf {
    dir.join("paused")
}

#[test]
fn active_windows_cross_midnight_and_include_boundaries() {
    let windows = parse_active_hours("22:00-02:00, 09:00-10:00").expect("valid windows");
    assert_eq!(windows, vec![Window::new(1320, 120), Window::new(540, 600)]);
    let directory = tempdir().expect("temporary directory");
    let config = config(
        directory.path(),
        &[("ACTIVE_HOURS", "22:00-02:00, 09:00-10:00")],
    );
    let clock = ManualClock::new(ts("2026-01-15T12:00:00Z"));
    let usage = open_at(&config, &clock);
    clock.set(ts("2026-01-15T21:59:59Z"));
    usage.tick();
    assert!(usage.is_blocked());
    clock.set(ts("2026-01-15T22:00:00Z"));
    usage.tick();
    assert!(!usage.is_blocked());
    clock.set(ts("2026-01-16T01:59:59Z"));
    usage.tick();
    assert!(!usage.is_blocked());
    clock.set(ts("2026-01-16T02:00:00Z"));
    usage.tick();
    assert!(usage.is_blocked());
    clock.set(ts("2026-01-16T08:59:59Z"));
    usage.tick();
    assert!(usage.is_blocked());
    clock.set(ts("2026-01-16T09:00:00Z"));
    usage.tick();
    assert!(!usage.is_blocked());
    clock.set(ts("2026-01-16T10:00:00Z"));
    usage.tick();
    assert!(usage.is_blocked());
}

#[test]
fn day_rollover_uses_the_zones_dst_calendar() {
    let directory = tempdir().expect("temporary directory");
    let config = config(directory.path(), &[("TZ", "America/New_York")]);
    let clock = ManualClock::new(ts("2026-03-08T04:30:00Z"));
    let usage = open_at(&config, &clock);
    usage.add(100);
    clock.set(ts("2026-03-09T04:30:00Z"));
    usage.add(25);
    let snapshot = usage.snapshot();
    assert_eq!(snapshot.day, "2026-03-09");
    assert_eq!(snapshot.day_bytes, 25);
    assert_eq!(snapshot.month, "2026-03");
    assert_eq!(snapshot.month_bytes, 125);
}

#[test]
fn active_hours_follow_the_local_clock_when_it_changes() {
    let directory = tempdir().expect("temporary directory");
    let config = config(
        directory.path(),
        &[("TZ", "America/New_York"), ("ACTIVE_HOURS", "01:30-02:30")],
    );
    let clock = ManualClock::new(ts("2026-03-08T05:00:00Z"));
    let usage = open_at(&config, &clock);
    for (now, blocked) in [
        // 02:00 becomes 03:00: the window ends early.
        ("2026-03-08T06:29:59Z", true),
        ("2026-03-08T06:30:00Z", false),
        ("2026-03-08T06:59:59Z", false),
        ("2026-03-08T07:00:00Z", true),
        // 02:00 becomes 01:00: the window begins twice.
        ("2026-11-01T05:29:59Z", true),
        ("2026-11-01T05:30:00Z", false),
        ("2026-11-01T05:59:59Z", false),
        ("2026-11-01T06:00:00Z", true),
        ("2026-11-01T06:30:00Z", false),
        ("2026-11-01T07:29:59Z", false),
        ("2026-11-01T07:30:00Z", true),
    ] {
        clock.set(ts(now));
        usage.tick();
        assert_eq!(usage.is_blocked(), blocked, "{now}");
    }
}

#[test]
fn daily_quota_lifts_at_local_midnight_when_the_clock_changes() {
    for (midnight, last_second, next_midnight) in [
        (
            "2026-03-08T05:00:00Z",
            "2026-03-09T03:59:59Z",
            "2026-03-09T04:00:00Z",
        ),
        (
            "2026-11-01T04:00:00Z",
            "2026-11-02T04:59:59Z",
            "2026-11-02T05:00:00Z",
        ),
    ] {
        let directory = tempdir().expect("temporary directory");
        let config = config(
            directory.path(),
            &[
                ("TZ", "America/New_York"),
                ("DAILY_LIMIT_GB", "0.000000001"),
            ],
        );
        let clock = ManualClock::new(ts(midnight));
        let usage = open_at(&config, &clock);
        usage.add(1);
        assert_eq!(usage.blocked(), Some(PauseReason::DailyQuota));
        clock.set(ts(last_second));
        usage.tick();
        assert_eq!(usage.blocked(), Some(PauseReason::DailyQuota));
        clock.set(ts(next_midnight));
        usage.tick();
        assert_eq!(usage.blocked(), None);
    }
}

#[test]
fn month_rollover_resets_both_counters() {
    let directory = tempdir().expect("temporary directory");
    let config = config(directory.path(), &[("TZ", "America/New_York")]);
    let clock = ManualClock::new(ts("2026-04-30T03:59:59Z"));
    let usage = open_at(&config, &clock);
    usage.add(100);
    clock.set(ts("2026-05-01T04:00:00Z"));
    usage.add(25);
    let snapshot = usage.snapshot();
    assert_eq!(snapshot.day, "2026-05-01");
    assert_eq!(snapshot.day_bytes, 25);
    assert_eq!(snapshot.month, "2026-05");
    assert_eq!(snapshot.month_bytes, 25);
}

#[test]
fn daily_quota_is_immediate_and_lifts_the_next_day() {
    let directory = tempdir().expect("temporary directory");
    let config = config(directory.path(), &[("DAILY_LIMIT_GB", "0.000000001")]);
    let clock = ManualClock::new(ts("2026-01-01T12:00:00Z"));
    let usage = open_at(&config, &clock);
    usage.add(1);
    assert!(usage.is_blocked());
    assert_eq!(usage.blocked(), Some(PauseReason::DailyQuota));
    clock.set(ts("2026-01-01T13:00:00Z"));
    usage.tick();
    assert!(usage.is_blocked());
    clock.set(ts("2026-01-02T12:00:00Z"));
    usage.tick();
    assert!(!usage.is_blocked());
    assert_eq!(usage.snapshot().day_bytes, 0);
}

#[test]
fn monthly_quota_survives_day_rollover() {
    let directory = tempdir().expect("temporary directory");
    let config = config(directory.path(), &[("MONTHLY_LIMIT_GB", "0.000000001")]);
    let clock = ManualClock::new(ts("2026-01-01T12:00:00Z"));
    let usage = open_at(&config, &clock);
    usage.add(1);
    clock.set(ts("2026-01-02T12:00:00Z"));
    usage.tick();
    assert_eq!(usage.blocked(), Some(PauseReason::MonthlyQuota));
    assert_eq!(usage.snapshot().day_bytes, 0);
    assert_eq!(usage.snapshot().month_bytes, 1);
    clock.set(ts("2026-02-01T12:00:00Z"));
    usage.tick();
    assert!(!usage.is_blocked());
    assert_eq!(usage.snapshot().month_bytes, 0);
}

#[test]
fn pause_file_is_observed_and_survives_reopen() {
    let directory = tempdir().expect("temporary directory");
    let config = config(directory.path(), &[]);
    let clock = ManualClock::new(ts("2026-01-01T12:00:00Z"));
    let usage = open_at(&config, &clock);
    assert!(!usage.is_blocked());
    fs::write(pause_path(directory.path()), b"paused").expect("pause file");
    usage.tick();
    assert_eq!(usage.blocked(), Some(PauseReason::Owner));
    drop(usage);
    let reopened = open_at(&config, &clock);
    assert_eq!(reopened.blocked(), Some(PauseReason::Owner));
    fs::remove_file(pause_path(directory.path())).expect("remove pause file");
    reopened.tick();
    assert!(!reopened.is_blocked());
}

#[test]
fn counters_survive_reopen() {
    let directory = tempdir().expect("temporary directory");
    let config = config(directory.path(), &[]);
    let clock = ManualClock::new(ts("2026-01-01T12:00:00Z"));
    let usage = open_at(&config, &clock);
    usage.add(123);
    usage.flush().expect("flush counters");
    drop(usage);
    let reopened = open_at(&config, &clock);
    let snapshot = reopened.snapshot();
    assert_eq!(snapshot.day_bytes, 123);
    assert_eq!(snapshot.month_bytes, 123);
}

#[test]
fn damaged_usage_file_is_kept_aside() {
    let directory = tempdir().expect("temporary directory");
    let config = config(directory.path(), &[]);
    fs::write(usage_path(directory.path()), b"{broken").expect("damaged file");
    let clock = ManualClock::new(ts("2026-01-01T12:00:00Z"));
    let usage = open_at(&config, &clock);
    assert_eq!(
        fs::read(directory.path().join("usage.json.bad")).expect("preserved file"),
        b"{broken"
    );
    assert_eq!(usage.snapshot().day_bytes, 0);
    assert_eq!(usage.snapshot().month_bytes, 0);
}

#[test]
fn a_huge_usage_file_is_damaged() {
    let directory = tempdir().expect("temporary directory");
    let config = config(directory.path(), &[]);
    let huge = format!("{}{}", r#"{"2026-01-01":5}"#, " ".repeat(64 * 1024));
    fs::write(usage_path(directory.path()), huge).expect("huge file");
    let usage = open_at(&config, &ManualClock::new(ts("2026-01-01T12:00:00Z")));
    assert_eq!(usage.snapshot().day_bytes, 0);
    assert!(directory.path().join("usage.json.bad").exists());
}

#[test]
fn backwards_clock_never_lowers_counters() {
    let directory = tempdir().expect("temporary directory");
    let config = config(directory.path(), &[]);
    let clock = ManualClock::new(ts("2026-01-02T12:00:00Z"));
    let usage = open_at(&config, &clock);
    usage.add(100);
    clock.set(ts("2026-01-01T12:00:00Z"));
    usage.tick();
    usage.add(25);
    assert_eq!(usage.snapshot().day, "2026-01-01");
    assert_eq!(usage.snapshot().day_bytes, 25);
    assert_eq!(usage.snapshot().month_bytes, 125);
    clock.set(ts("2026-01-02T12:00:00Z"));
    usage.tick();
    assert_eq!(usage.snapshot().day_bytes, 100);
}

#[test]
fn eight_threads_across_midnight_lose_nothing() {
    let directory = tempdir().expect("temporary directory");
    let config = config(directory.path(), &[]);
    let clock = ManualClock::new(ts("2026-01-01T12:00:00Z"));
    let usage = Arc::new(open_at(&config, &clock));
    let started = Arc::new(Barrier::new(9));
    let ready = Arc::new(AtomicUsize::new(0));
    let rollover = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let usage = Arc::clone(&usage);
        let started = Arc::clone(&started);
        let ready = Arc::clone(&ready);
        let rollover = Arc::clone(&rollover);
        handles.push(thread::spawn(move || {
            started.wait();
            let mut bytes = 0_u64;
            while !rollover.load(Ordering::Acquire) {
                usage.add(262_144);
                bytes += 262_144;
                if bytes == 262_144 {
                    ready.fetch_add(1, Ordering::Release);
                }
            }
            usage.add(262_144);
            bytes += 262_144;
            bytes
        }));
    }
    started.wait();
    while ready.load(Ordering::Acquire) < 8 {
        thread::yield_now();
    }
    clock.set(ts("2026-01-02T12:00:00Z"));
    rollover.store(true, Ordering::Release);
    let mut expected = 0_u64;
    for handle in handles {
        expected += handle.join().expect("worker thread");
    }
    usage.flush().expect("flush counters");
    let snapshot = usage.snapshot();
    assert_eq!(snapshot.day, "2026-01-02");
    assert_eq!(snapshot.month_bytes, expected);
    let stored: Value = serde_json::from_str(
        &fs::read_to_string(usage_path(directory.path())).expect("usage file"),
    )
    .expect("usage file parses");
    let object = stored.as_object().expect("usage file is an object");
    let first = object
        .get("2026-01-01")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let second = object
        .get("2026-01-02")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    assert_eq!(first + second, expected);
    assert!(first > 0);
    assert!(second > 0);
    assert_eq!(snapshot.day_bytes, second);
}

#[test]
fn malformed_active_hours_are_rejected() {
    assert!(parse_active_hours("09:00").is_err());
    assert!(parse_active_hours("24:01-25:00").is_err());
    assert!(parse_active_hours("09:00-10:00,").is_err());
    assert!(parse_active_hours("9:00-10:00").is_err());
}

#[test]
fn empty_active_hours_windows_are_rejected() {
    for raw in ["00:00-00:00", "09:00-09:00", "24:00-24:00", "24:00-00:00"] {
        let error = parse_active_hours(raw).unwrap_err();
        assert!(error.contains(raw) && error.contains("empty"), "{error}");
    }
    let windows = parse_active_hours("00:00-24:00, 24:00-01:00").unwrap();
    assert!((0..24 * 60).all(|minute| windows[0].contains(minute)));
    assert!(windows[1].contains(59) && !windows[1].contains(60));
}

#[test]
fn open_writes_the_usage_file_once() {
    let directory = tempdir().expect("temporary directory");
    let config = config(directory.path(), &[]);
    let clock = ManualClock::new(ts("2026-01-01T12:00:00Z"));
    let _usage = open_at(&config, &clock);
    assert_eq!(
        fs::read_to_string(usage_path(directory.path())).expect("usage file"),
        "{}"
    );
}

#[test]
fn tick_flushes_after_sixty_seconds() {
    let directory = tempdir().expect("temporary directory");
    let config = config(directory.path(), &[]);
    let clock = ManualClock::new(ts("2026-01-01T12:00:00Z"));
    let usage = open_at(&config, &clock);
    usage.add(10);
    assert_eq!(
        fs::read_to_string(usage_path(directory.path())).expect("usage file before tick"),
        "{}"
    );
    clock.set(ts("2026-01-01T12:01:01Z"));
    clock.advance(Duration::from_secs(61));
    usage.tick();
    assert!(
        fs::read_to_string(usage_path(directory.path()))
            .expect("usage file after tick")
            .contains("\"2026-01-01\":10")
    );
}

#[test]
fn one_gigabyte_of_changes_flushes_only_on_tick() {
    let directory = tempdir().expect("temporary directory");
    let config = config(directory.path(), &[]);
    let clock = ManualClock::new(ts("2026-01-01T12:00:00Z"));
    let usage = open_at(&config, &clock);
    usage.add(1_000_000_000);
    assert_eq!(
        fs::read_to_string(usage_path(directory.path())).expect("usage file before tick"),
        "{}"
    );
    usage.tick();
    assert!(
        fs::read_to_string(usage_path(directory.path()))
            .expect("usage file after tick")
            .contains("\"2026-01-01\":1000000000")
    );
}

#[test]
fn open_with_limit_blocks_at_the_limit_and_survives_a_reopen() {
    let directory = tempdir().expect("temporary directory");
    let config = config(directory.path(), &[("DAILY_LIMIT_GB", "0.000000001")]);
    let clock = ManualClock::new(ts("2026-01-01T12:00:00Z"));
    let usage = open_at(&config, &clock);
    usage.add(1);
    assert_eq!(usage.blocked(), Some(PauseReason::DailyQuota));
    usage.flush().expect("flush counters");
    drop(usage);
    let reopened = open_at(&config, &clock);
    assert_eq!(reopened.blocked(), Some(PauseReason::DailyQuota));
    assert_eq!(reopened.snapshot().day_bytes, 1);
}

#[test]
fn forward_jump_and_back_keeps_the_spent_quota() {
    let directory = tempdir().expect("temporary directory");
    let config = config(directory.path(), &[("DAILY_LIMIT_GB", "0.000000001")]);
    let clock = ManualClock::new(ts("2026-01-01T12:00:00Z"));
    let usage = open_at(&config, &clock);
    usage.add(1);
    assert_eq!(usage.blocked(), Some(PauseReason::DailyQuota));
    clock.set(ts("2026-01-10T12:00:00Z"));
    usage.tick();
    assert!(!usage.is_blocked());
    assert_eq!(usage.snapshot().day_bytes, 0);
    clock.set(ts("2026-01-01T12:00:00Z"));
    usage.tick();
    assert_eq!(usage.blocked(), Some(PauseReason::DailyQuota));
    assert_eq!(usage.snapshot().day_bytes, 1);
}

#[test]
fn unwritable_folder_with_a_limit_errors_and_without_a_limit_opens() {
    let directory = tempdir().expect("temporary directory");
    let blocker = directory.path().join("state");
    fs::write(&blocker, b"not a directory").expect("blocker file");
    let with_limit = config(&blocker, &[("DAILY_LIMIT_GB", "1")]);
    let opened = Usage::open_at(&with_limit, ManualClock::new(ts("2026-01-01T12:00:00Z")));
    assert!(opened.is_err());
    let error = opened.err().expect("open fails with a limit");
    assert!(
        error
            .to_string()
            .contains(&blocker.to_string_lossy().into_owned()),
        "error names the folder: {error}"
    );
    let without_limit = config(&blocker, &[]);
    let _usage = Usage::open_at(&without_limit, ManualClock::new(ts("2026-01-01T12:00:00Z")))
        .expect("opens without a limit");
}

#[test]
fn unreadable_usage_file_is_not_replaced() {
    let directory = tempdir().expect("temporary directory");
    fs::create_dir(usage_path(directory.path())).expect("usage path as directory");
    let clock = ManualClock::new(ts("2026-01-01T12:00:00Z"));
    let with_limit = config(directory.path(), &[("DAILY_LIMIT_GB", "1")]);
    let opened = Usage::open_at(&with_limit, clock.clone());
    assert!(opened.is_err());
    assert!(!directory.path().join("usage.json.tmp").exists());
    let without_limit = config(directory.path(), &[]);
    let usage = open_at(&without_limit, &clock);
    assert!(!usage.is_blocked());
    usage.add(5);
    assert_eq!(usage.snapshot().day_bytes, 5);
    assert!(usage_path(directory.path()).is_dir());
    assert!(!directory.path().join("usage.json.tmp").exists());
    assert!(!directory.path().join("usage.json.bad").exists());
}

#[test]
fn unreadable_memory_only_state_does_not_retry_flushes() {
    log::set_logger(&TEST_LOGGER).expect("logger installs");
    log::set_max_level(log::LevelFilter::Warn);
    LOG_RECORDS.lock().expect("log records").clear();
    let directory = tempdir().expect("temporary directory");
    fs::create_dir(usage_path(directory.path())).expect("usage path as directory");
    let clock = ManualClock::new(ts("2026-01-01T12:00:00Z"));
    let config = config(directory.path(), &[]);
    let usage = open_at(&config, &clock);
    for _ in 0..3 {
        clock.advance(Duration::from_secs(11));
        usage.tick();
    }
    let directory_name = directory.path().to_string_lossy().into_owned();
    let records = LOG_RECORDS.lock().expect("log records").clone();
    let open_warnings = records
        .iter()
        .filter(|message| {
            message.contains("could not read usage state in")
                && message.contains(directory_name.as_str())
        })
        .count();
    let flush_warnings = records
        .iter()
        .filter(|message| {
            message.contains("could not flush usage counters: usage state is unreadable")
        })
        .count();
    assert_eq!(open_warnings, 1);
    assert_eq!(flush_warnings, 0);
}

#[test]
fn flush_failure_blocks_with_state_unwritable_until_a_flush_succeeds() {
    let directory = tempdir().expect("temporary directory");
    let config = config(directory.path(), &[("DAILY_LIMIT_GB", "1")]);
    let clock = ManualClock::new(ts("2026-01-02T12:00:00Z"));
    let usage = open_at(&config, &clock);
    usage.add(10);
    assert!(!usage.is_blocked());
    fs::remove_file(usage_path(directory.path())).expect("remove usage file");
    fs::create_dir(usage_path(directory.path())).expect("usage file as directory");
    clock.set(ts("2026-01-01T12:00:00Z"));
    clock.advance(Duration::from_secs(61));
    usage.tick();
    assert_eq!(usage.blocked(), Some(PauseReason::StateUnwritable));
    fs::remove_dir(usage_path(directory.path())).expect("remove usage directory");
    clock.advance(Duration::from_secs(10));
    usage.tick();
    assert!(!usage.is_blocked());
    assert!(
        fs::read_to_string(usage_path(directory.path()))
            .expect("usage file after retry")
            .contains("\"2026-01-02\":10")
    );
}

#[test]
fn pause_path_as_a_symlink_loop_means_paused() {
    let directory = tempdir().expect("temporary directory");
    let config = config(directory.path(), &[]);
    let clock = ManualClock::new(ts("2026-01-01T12:00:00Z"));
    let usage = open_at(&config, &clock);
    assert!(!usage.is_blocked());
    unix_fs::symlink(pause_path(directory.path()), pause_path(directory.path()))
        .expect("pause symlink loop");
    usage.tick();
    assert_eq!(usage.blocked(), Some(PauseReason::Owner));
    fs::remove_file(pause_path(directory.path())).expect("remove pause symlink");
    usage.tick();
    assert!(!usage.is_blocked());
}

#[test]
fn only_the_newest_sixty_four_days_are_kept() {
    let directory = tempdir().expect("temporary directory");
    let config = config(directory.path(), &[]);
    let clock = ManualClock::new(ts("2026-01-01T12:00:00Z"));
    let usage = open_at(&config, &clock);
    let days_in_month = [31, 28, 31];
    let mut added = 0;
    for (index, days) in days_in_month.iter().enumerate() {
        for day in 1..=*days {
            clock.set(ts(&format!("2026-{:02}-{:02}T12:00:00Z", index + 1, day)));
            usage.add(1);
            added += 1;
            if added == 70 {
                break;
            }
        }
        if added == 70 {
            break;
        }
    }
    usage.flush().expect("flush counters");
    let stored: Value = serde_json::from_str(
        &fs::read_to_string(usage_path(directory.path())).expect("usage file"),
    )
    .expect("usage file parses");
    let object = stored.as_object().expect("usage file is an object");
    assert_eq!(object.len(), 64);
    assert!(!object.contains_key("2026-01-01"));
    assert!(object.contains_key("2026-01-07"));
    assert!(object.contains_key("2026-03-11"));
    clock.set(ts("2025-12-01T12:00:00Z"));
    usage.add(7);
    assert_eq!(usage.snapshot().day_bytes, 7);
    usage.flush().expect("flush counters");
    let stored_after: Value = serde_json::from_str(
        &fs::read_to_string(usage_path(directory.path())).expect("usage file"),
    )
    .expect("usage file parses");
    let object_after = stored_after.as_object().expect("usage file is an object");
    assert_eq!(object_after.len(), 64);
    assert!(object_after.contains_key("2025-12-01"));
}

fn reasons_after(usage: &Usage, clock: &ManualClock, seconds: u64) -> Vec<PauseReason> {
    clock.advance(Duration::from_secs(seconds));
    usage.tick();
    usage.reasons()
}

fn usage_at_the_end_of_a_block(directory: &Path, random: f64) -> (Usage, ManualClock) {
    let config = config(directory, &[("ACTIVE_HOURS", "08:00-10:00")]);
    let clock = ManualClock::new(ts("2026-01-01T07:59:59Z"));
    clock.set_random(random);
    let usage = open_at(&config, &clock);
    assert_eq!(usage.blocked(), Some(PauseReason::OutsideHours));
    clock.set(ts("2026-01-01T08:00:00Z"));
    (usage, clock)
}

#[test]
fn the_return_after_the_active_hours_begin_is_spread_over_a_minute() {
    for (random, wait) in [(0.25, 15), (1.0, 60)] {
        let directory = tempdir().expect("temporary directory");
        let (usage, clock) = usage_at_the_end_of_a_block(directory.path(), random);
        assert_eq!(reasons_after(&usage, &clock, 0), [PauseReason::Returning]);
        clock.set_random(0.0);
        assert_eq!(
            reasons_after(&usage, &clock, wait - 1),
            [PauseReason::Returning]
        );
        assert!(usage.is_blocked());
        assert_eq!(reasons_after(&usage, &clock, 1), []);
        clock.set_random(1.0);
        assert_eq!(reasons_after(&usage, &clock, 1), []);
    }
}

#[test]
fn the_return_after_a_quota_is_spread_too() {
    for (name, next) in [
        ("DAILY_LIMIT_GB", "2026-01-02T00:00:00Z"),
        ("MONTHLY_LIMIT_GB", "2026-02-01T00:00:00Z"),
    ] {
        let directory = tempdir().expect("temporary directory");
        let config = config(directory.path(), &[(name, "1")]);
        let clock = ManualClock::new(ts("2026-01-01T12:00:00Z"));
        clock.set_random(0.5);
        let usage = open_at(&config, &clock);
        usage.add(1_000_000_000);
        assert!(usage.is_blocked());
        clock.set(ts(next));
        assert_eq!(reasons_after(&usage, &clock, 29), [PauseReason::Returning]);
        assert_eq!(reasons_after(&usage, &clock, 30), []);
    }
}

#[test]
fn the_owners_resume_is_never_delayed() {
    let directory = tempdir().expect("temporary directory");
    let (usage, clock) = usage_at_the_end_of_a_block(directory.path(), 1.0);
    assert_eq!(reasons_after(&usage, &clock, 0), [PauseReason::Returning]);
    fs::write(pause_path(directory.path()), b"").expect("pause");
    assert_eq!(reasons_after(&usage, &clock, 1), [PauseReason::Owner]);
    fs::remove_file(pause_path(directory.path())).expect("resume");
    assert_eq!(reasons_after(&usage, &clock, 1), []);
}

#[test]
fn a_new_block_during_the_return_starts_a_new_wait() {
    let directory = tempdir().expect("temporary directory");
    let (usage, clock) = usage_at_the_end_of_a_block(directory.path(), 1.0);
    assert_eq!(reasons_after(&usage, &clock, 0), [PauseReason::Returning]);
    clock.set(ts("2026-01-01T10:00:00Z"));
    assert_eq!(
        reasons_after(&usage, &clock, 59),
        [PauseReason::OutsideHours]
    );
    clock.set(ts("2026-01-02T08:00:00Z"));
    assert_eq!(reasons_after(&usage, &clock, 2), [PauseReason::Returning]);
    assert_eq!(reasons_after(&usage, &clock, 59), [PauseReason::Returning]);
    assert_eq!(reasons_after(&usage, &clock, 1), []);
}
