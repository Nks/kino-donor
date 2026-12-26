#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::fs;

use kino_donor::health::{self, Status};
use kino_donor::usage::PauseReason;
use tempfile::tempdir;

fn status() -> Status {
    Status {
        written_at: 10_000,
        started_at: 10_000,
        active_since: 9_000,
        last_heartbeat_ok: None,
        interval_sec: 60,
        blocked: None,
        active_streams: 2,
        observed_mbps: 12.5,
        movies: 40,
        tv: 7,
        version: "3.0.0-rust".to_owned(),
    }
}

#[test]
fn verdict_blocked_is_healthy_with_a_stale_heartbeat() {
    let mut value = status();
    value.blocked = Some(PauseReason::Owner);
    value.last_heartbeat_ok = Some(9_000);
    assert!(health::verdict(&value, 10_060).is_ok());
}

#[test]
fn verdict_stale_written_at_is_unhealthy_even_when_blocked() {
    let mut value = status();
    value.blocked = Some(PauseReason::Owner);
    assert!(health::verdict(&value, 10_120).is_ok());
    assert!(health::verdict(&value, 10_121).is_err());
}

#[test]
fn verdict_first_120_seconds_are_healthy_without_a_heartbeat() {
    let mut value = status();
    value.started_at = 9_000;
    value.active_since = 10_000;
    assert!(health::verdict(&value, 10_120).is_ok());
    value.written_at = 10_121;
    assert!(health::verdict(&value, 10_121).is_err());
}

#[test]
fn verdict_recent_heartbeat_is_healthy() {
    let mut value = status();
    value.started_at = 9_000;
    value.last_heartbeat_ok = Some(9_900);
    assert!(health::verdict(&value, 10_079).is_ok());
    assert!(health::verdict(&value, 10_080).is_err());
    assert!(health::verdict(&value, 10_081).is_err());
}

#[test]
fn verdict_missing_heartbeat_after_startup_is_unhealthy() {
    let mut value = status();
    value.started_at = 10_000;
    assert!(health::verdict(&value, 10_000).is_err());
}

#[test]
fn verdict_future_written_at_over_grace_is_unhealthy() {
    let mut value = status();
    value.blocked = Some(PauseReason::Owner);
    value.written_at = 10_120;
    assert!(health::verdict(&value, 10_000).is_ok());
    value.written_at = 10_121;
    assert!(health::verdict(&value, 10_000).is_err());
}

#[test]
fn verdict_ignores_an_active_since_in_the_future() {
    let mut value = status();
    value.active_since = 10_120;
    assert!(health::verdict(&value, 10_000).is_ok());
    value.active_since = 10_121;
    assert!(health::verdict(&value, 10_000).is_err());
    value.last_heartbeat_ok = Some(9_950);
    assert!(health::verdict(&value, 10_000).is_ok());
}

#[test]
fn verdict_ignores_a_heartbeat_in_the_future() {
    let mut value = status();
    value.last_heartbeat_ok = Some(10_120);
    assert!(health::verdict(&value, 10_000).is_ok());
    value.last_heartbeat_ok = Some(10_121);
    assert!(health::verdict(&value, 10_000).is_err());
}

#[test]
fn write_and_read_round_trip() {
    let directory = tempdir().unwrap();
    let dir = directory.path().join("tmp");
    let mut value = status();
    value.last_heartbeat_ok = Some(9_950);
    value.blocked = Some(PauseReason::DailyQuota);
    health::write(&dir, &value).unwrap();
    assert_eq!(health::read(&dir).unwrap(), value);
    let names: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["status.json".to_owned()]);
    let raw = fs::read_to_string(dir.join("status.json")).unwrap();
    assert!(raw.contains("\"written_at\":10000"));
    assert!(raw.contains("\"active_since\":9000"));
    assert!(raw.contains("\"blocked\":\"daily_quota\""));
}

#[test]
fn status_names_a_reason_as_the_text_output_does() {
    for reason in [
        PauseReason::Owner,
        PauseReason::DailyQuota,
        PauseReason::MonthlyQuota,
        PauseReason::OutsideHours,
        PauseReason::StateUnwritable,
    ] {
        assert_eq!(serde_json::to_value(reason).unwrap(), reason.as_str());
    }
}

#[test]
fn failed_rename_removes_the_temporary_file() {
    let directory = tempdir().unwrap();
    let dir = directory.path().join("tmp");
    fs::create_dir_all(dir.join("status.json")).unwrap();
    assert!(health::write(&dir, &status()).is_err());
    let names: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["status.json".to_owned()]);
}

#[test]
fn read_rejects_a_damaged_file() {
    let directory = tempdir().unwrap();
    fs::write(directory.path().join("status.json"), b"{broken").unwrap();
    let error = health::read(directory.path()).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn read_rejects_an_oversized_file() {
    let directory = tempdir().unwrap();
    fs::write(directory.path().join("status.json"), vec![b' '; 65 * 1024]).unwrap();
    let error = health::read(directory.path()).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn read_reports_a_missing_file() {
    let directory = tempdir().unwrap();
    let error = health::read(directory.path()).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
}
