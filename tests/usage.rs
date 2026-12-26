#![allow(clippy::expect_used)]

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::thread;

use jiff::Timestamp;
use kino_donor::usage::{PauseReason, Usage, UsageSettings, Window, parse_active_hours};
use tempfile::tempdir;

fn timestamp(value: &str) -> Timestamp {
    value.parse().expect("valid timestamp")
}

fn settings(path: &Path) -> UsageSettings {
    UsageSettings {
        state_dir: path.to_path_buf(),
        ..UsageSettings::default()
    }
}

fn open(settings: &UsageSettings, now: &str) -> Usage {
    Usage::open_with_settings_at(settings, timestamp(now)).expect("usage opens")
}

#[test]
fn active_windows_cross_midnight_and_include_boundaries() {
    let windows = parse_active_hours("22:00-02:00, 09:00-10:00").expect("valid windows");
    assert_eq!(windows, vec![Window::new(1320, 120), Window::new(540, 600)]);
    let directory = tempdir().expect("temporary directory");
    let mut settings = settings(directory.path());
    settings.active_hours = "22:00-02:00, 09:00-10:00".to_owned();
    let usage = open(&settings, "2026-01-15T12:00:00Z");
    assert!(usage.is_blocked_at(timestamp("2026-01-15T21:59:59Z")));
    assert!(!usage.is_blocked_at(timestamp("2026-01-15T22:00:00Z")));
    assert!(!usage.is_blocked_at(timestamp("2026-01-16T01:59:59Z")));
    assert!(usage.is_blocked_at(timestamp("2026-01-16T02:00:00Z")));
    assert!(usage.is_blocked_at(timestamp("2026-01-16T08:59:59Z")));
    assert!(!usage.is_blocked_at(timestamp("2026-01-16T09:00:00Z")));
    assert!(usage.is_blocked_at(timestamp("2026-01-16T10:00:00Z")));
}

#[test]
fn day_rollover_uses_the_zones_dst_calendar() {
    let directory = tempdir().expect("temporary directory");
    let mut settings = settings(directory.path());
    settings.timezone = "America/New_York".to_owned();
    let usage = open(&settings, "2026-03-08T04:30:00Z");
    usage.add_at(100, timestamp("2026-03-08T04:30:00Z"));
    usage.add_at(25, timestamp("2026-03-08T07:30:00Z"));
    let snapshot = usage.snapshot();
    assert_eq!(snapshot.day, "2026-03-08");
    assert_eq!(snapshot.day_bytes, 25);
    assert_eq!(snapshot.month, "2026-03");
    assert_eq!(snapshot.month_bytes, 125);
}

#[test]
fn month_rollover_resets_both_counters() {
    let directory = tempdir().expect("temporary directory");
    let mut settings = settings(directory.path());
    settings.timezone = "America/New_York".to_owned();
    let usage = open(&settings, "2026-04-30T03:59:59Z");
    usage.add_at(100, timestamp("2026-04-30T03:59:59Z"));
    usage.add_at(25, timestamp("2026-05-01T04:00:00Z"));
    let snapshot = usage.snapshot();
    assert_eq!(snapshot.day, "2026-05-01");
    assert_eq!(snapshot.day_bytes, 25);
    assert_eq!(snapshot.month, "2026-05");
    assert_eq!(snapshot.month_bytes, 25);
}

#[test]
fn daily_quota_is_immediate_and_lifts_the_next_day() {
    let directory = tempdir().expect("temporary directory");
    let mut settings = settings(directory.path());
    settings.daily_limit_gb = 0.000_000_001;
    let usage = open(&settings, "2026-01-01T12:00:00Z");
    usage.add_at(1, timestamp("2026-01-01T12:00:00Z"));
    assert!(usage.is_blocked());
    assert_eq!(usage.blocked(), Some(PauseReason::DailyQuota));
    usage.tick_at(timestamp("2026-01-01T13:00:00Z"));
    assert!(usage.is_blocked());
    usage.tick_at(timestamp("2026-01-02T12:00:00Z"));
    assert!(!usage.is_blocked());
    assert_eq!(usage.snapshot().day_bytes, 0);
}

#[test]
fn monthly_quota_survives_day_rollover() {
    let directory = tempdir().expect("temporary directory");
    let mut settings = settings(directory.path());
    settings.monthly_limit_gb = 0.000_000_001;
    let usage = open(&settings, "2026-01-01T12:00:00Z");
    usage.add_at(1, timestamp("2026-01-01T12:00:00Z"));
    usage.tick_at(timestamp("2026-01-02T12:00:00Z"));
    assert_eq!(usage.blocked(), Some(PauseReason::MonthlyQuota));
    assert_eq!(usage.snapshot().day_bytes, 0);
    assert_eq!(usage.snapshot().month_bytes, 1);
    usage.tick_at(timestamp("2026-02-01T12:00:00Z"));
    assert!(!usage.is_blocked());
    assert_eq!(usage.snapshot().month_bytes, 0);
}

#[test]
fn pause_file_is_observed_and_survives_reopen() {
    let directory = tempdir().expect("temporary directory");
    let settings = settings(directory.path());
    let usage = open(&settings, "2026-01-01T12:00:00Z");
    assert!(!usage.is_blocked());
    fs::write(settings.pause_path(), b"paused").expect("pause file");
    usage.tick_at(timestamp("2026-01-01T12:00:00Z"));
    assert_eq!(usage.blocked(), Some(PauseReason::Owner));
    drop(usage);
    let reopened = open(&settings, "2026-01-01T12:00:00Z");
    assert_eq!(reopened.blocked(), Some(PauseReason::Owner));
    fs::remove_file(settings.pause_path()).expect("remove pause file");
    reopened.tick_at(timestamp("2026-01-01T12:00:00Z"));
    assert!(!reopened.is_blocked());
}

#[test]
fn counters_survive_reopen() {
    let directory = tempdir().expect("temporary directory");
    let settings = settings(directory.path());
    let usage = open(&settings, "2026-01-01T12:00:00Z");
    usage.add_at(123, timestamp("2026-01-01T12:00:00Z"));
    usage.try_flush().expect("flush counters");
    drop(usage);
    let reopened = open(&settings, "2026-01-01T12:00:00Z");
    let snapshot = reopened.snapshot();
    assert_eq!(snapshot.day_bytes, 123);
    assert_eq!(snapshot.month_bytes, 123);
}

#[test]
fn damaged_usage_file_is_kept_aside() {
    let directory = tempdir().expect("temporary directory");
    let settings = settings(directory.path());
    fs::write(settings.usage_path(), b"{broken").expect("damaged file");
    let usage = open(&settings, "2026-01-01T12:00:00Z");
    assert_eq!(
        fs::read(settings.bad_path()).expect("preserved file"),
        b"{broken"
    );
    assert_eq!(usage.snapshot().day_bytes, 0);
    assert_eq!(usage.snapshot().month_bytes, 0);
}

#[test]
fn backwards_clock_never_lowers_counters() {
    let directory = tempdir().expect("temporary directory");
    let settings = settings(directory.path());
    let usage = open(&settings, "2026-01-02T12:00:00Z");
    usage.add_at(100, timestamp("2026-01-02T12:00:00Z"));
    usage.tick_at(timestamp("2026-01-02T11:00:00Z"));
    assert_eq!(usage.snapshot().day_bytes, 100);
    usage.tick_at(timestamp("2026-01-01T12:00:00Z"));
    assert_eq!(usage.snapshot().day_bytes, 100);
    assert_eq!(usage.snapshot().day, "2026-01-02");
    usage.add_at(25, timestamp("2026-01-01T12:00:00Z"));
    assert_eq!(usage.snapshot().day_bytes, 125);
}

#[test]
fn thirty_two_threads_do_not_lose_chunks() {
    let directory = tempdir().expect("temporary directory");
    let settings = settings(directory.path());
    let usage = Arc::new(open(&settings, "2026-01-01T12:00:00Z"));
    let mut handles = Vec::new();
    for _ in 0..32 {
        let usage = Arc::clone(&usage);
        handles.push(thread::spawn(move || {
            let now = timestamp("2026-01-01T12:00:00Z");
            for _ in 0..100 {
                usage.add_at(262_144, now);
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker thread");
    }
    let expected = 32_u64 * 100_u64 * 262_144_u64;
    assert_eq!(usage.snapshot().day_bytes, expected);
    assert_eq!(usage.snapshot().month_bytes, expected);
}

#[test]
fn malformed_active_hours_are_rejected() {
    assert!(parse_active_hours("09:00").is_err());
    assert!(parse_active_hours("24:01-25:00").is_err());
    assert!(parse_active_hours("09:00-10:00,").is_err());
}

#[test]
fn tick_flushes_after_sixty_seconds() {
    let directory = tempdir().expect("temporary directory");
    let settings = settings(directory.path());
    let usage = open(&settings, "2026-01-01T12:00:00Z");
    usage.add_at(10, timestamp("2026-01-01T12:00:00Z"));
    assert!(!settings.usage_path().exists());
    usage.tick_at(timestamp("2026-01-01T12:01:01Z"));
    assert!(settings.usage_path().exists());
}

#[test]
fn one_gigabyte_of_changes_flushes() {
    let directory = tempdir().expect("temporary directory");
    let settings = settings(directory.path());
    let usage = open(&settings, "2026-01-01T12:00:00Z");
    usage.add_at(1_000_000_000, timestamp("2026-01-01T12:00:00Z"));
    assert!(settings.usage_path().exists());
}
