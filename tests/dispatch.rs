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
use std::fs;
use std::path::Path;
use std::sync::{Mutex, Once};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use kino_donor::app::App;
use kino_donor::catalog::index::{Entry, Index};
use kino_donor::config::Config;
use kino_donor::serve::handle_line;
use kino_donor::types::Kind;
use serde_json::Value;
use tempfile::TempDir;

struct Fixture {
    app: App,
    _temp: TempDir,
}

fn build_app(
    movies: &Path,
    tv: &Path,
    temp: &Path,
    exclude: &str,
    access_log: bool,
    daily_limit: Option<&str>,
) -> App {
    let state = temp.join("state");
    let tmp = temp.join("tmp");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&tmp).unwrap();
    let mut values = HashMap::<String, OsString>::new();
    let entries = [
        ("DONOR_TOKEN", "test-token".to_owned()),
        ("PLEDGED_MBPS", "0".to_owned()),
        ("RATE_LIMIT_ENABLED", "0".to_owned()),
        ("MAX_ACTIVE_TRANSFERS", "1".to_owned()),
        ("MAX_SUB_EXTRACTIONS", "1".to_owned()),
        ("TRANSFER_SEMAPHORE_TIMEOUT_SEC", "0.1".to_owned()),
        ("PROBE_TIMEOUT_SEC", "1".to_owned()),
        ("EXCLUDE_DIRS", exclude.to_owned()),
        ("STATE_DIR", state.to_string_lossy().into_owned()),
        ("TMPDIR", tmp.to_string_lossy().into_owned()),
        ("MOVIES_DIR", movies.to_string_lossy().into_owned()),
        ("TV_DIR", tv.to_string_lossy().into_owned()),
        ("ACCESS_LOG", if access_log { "1" } else { "0" }.to_owned()),
    ];
    for (name, value) in entries {
        values.insert(name.to_owned(), OsString::from(value));
    }
    if let Some(limit) = daily_limit {
        values.insert("DAILY_LIMIT_GB".to_owned(), OsString::from(limit));
    }
    let (config, _) = Config::from_lookup(&|name| values.get(name).cloned()).unwrap();
    App::new(config).unwrap()
}

fn build_fixture(case: &Value) -> Fixture {
    let input = case.get("in").unwrap();
    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("media");
    let movies = media.join("movies");
    let tv = media.join("tv");
    fs::create_dir_all(&movies).unwrap();
    fs::create_dir_all(&tv).unwrap();
    let setup = input.get("setup").unwrap();
    for directory in setup.get("dirs").and_then(Value::as_array).unwrap() {
        fs::create_dir_all(media.join(directory.as_str().unwrap())).unwrap();
    }
    let files = setup.get("files").and_then(Value::as_array).unwrap();
    for file in files {
        let path = media.join(file.get("path").unwrap().as_str().unwrap());
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        if let Some(data) = file.get("data_b64").and_then(Value::as_str) {
            fs::write(path, STANDARD.decode(data).unwrap()).unwrap();
        } else {
            let size = usize::try_from(file.get("size").unwrap().as_u64().unwrap()).unwrap();
            fs::write(path, vec![b'x'; size]).unwrap();
        }
    }
    for link in setup.get("symlinks").and_then(Value::as_array).unwrap() {
        let path = media.join(link.get("path").unwrap().as_str().unwrap());
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        std::os::unix::fs::symlink(link.get("target").unwrap().as_str().unwrap(), path).unwrap();
    }
    let roots = input.get("roots").and_then(Value::as_str).unwrap_or("both");
    let configured_movies = if roots == "tv_only" {
        media.join("absent-movies")
    } else {
        movies
    };
    let configured_tv = if roots == "movies_only" {
        media.join("absent-tv")
    } else {
        tv
    };
    let patterns = input
        .get("env_patterns")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .map(|pattern| pattern.as_str().unwrap().to_owned())
        .collect::<Vec<_>>()
        .join(",");
    let app = build_app(
        &configured_movies,
        &configured_tv,
        temp.path(),
        &patterns,
        false,
        None,
    );
    let mut index = Index::new();
    for allowed in setup.get("allowlist").and_then(Value::as_array).unwrap() {
        let pair = allowed.as_array().unwrap();
        let kind = Kind::parse(pair[0].as_str().unwrap()).unwrap();
        let rel = pair[1].as_str().unwrap();
        let full_path = format!("{}/{}", kind.as_str(), rel);
        let size = files
            .iter()
            .find(|file| file.get("path").and_then(Value::as_str) == Some(full_path.as_str()))
            .and_then(|file| file.get("size"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        index.insert(
            kind,
            rel,
            Entry {
                size,
                mtime_ns: 0,
                offset: 0,
                probe_failed: false,
            },
        );
    }
    app.index.store(index);
    Fixture { app, _temp: temp }
}

fn command_bytes(input: &Value) -> Vec<u8> {
    if let Some(command) = input.get("command_b64").and_then(Value::as_str) {
        return STANDARD.decode(command).unwrap();
    }
    if let Some(command) = input.get("command").and_then(Value::as_str) {
        return command.as_bytes().to_vec();
    }
    serde_json::to_vec(input.get("command_json").unwrap()).unwrap()
}

fn single_file_app(
    temp: &TempDir,
    name: &str,
    data: Vec<u8>,
    access_log: bool,
    daily_limit: Option<&str>,
) -> App {
    let movies = temp.path().join("movies");
    let tv = temp.path().join("tv");
    fs::create_dir_all(&movies).unwrap();
    fs::create_dir_all(&tv).unwrap();
    let path = movies.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, &data).unwrap();
    let app = build_app(&movies, &tv, temp.path(), "", access_log, daily_limit);
    let mut index = Index::new();
    index.insert(
        Kind::Movies,
        name,
        Entry {
            size: u64::try_from(data.len()).unwrap(),
            mtime_ns: 0,
            offset: 0,
            probe_failed: false,
        },
    );
    app.index.store(index);
    app
}

fn range_command(path: &str, start: u64, end: u64) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "op": "range",
        "kind": "movies",
        "path": path,
        "start": start,
        "end": end
    }))
    .unwrap()
}

fn subs_command(path: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "op": "extract_subs",
        "kind": "movies",
        "path": path,
        "max_bytes": 65536
    }))
    .unwrap()
}

#[test]
fn reply_vectors_match_handle_line() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/reply.json");
    let bytes = fs::read(path).unwrap();
    let cases: Vec<Value> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(cases.len(), 54);
    let mut checked = 0;
    for (index, case) in cases.iter().enumerate() {
        let fixture = build_fixture(case);
        let input = case.get("in").unwrap();
        let busy = input.get("busy").and_then(Value::as_str);
        let transfer_permit = if matches!(busy, Some("transfer" | "both")) {
            Some(fixture.app.transfers.acquire(Duration::ZERO).unwrap())
        } else {
            None
        };
        let sub_permit = if matches!(busy, Some("sub" | "both")) {
            Some(fixture.app.subs.acquire(Duration::ZERO).unwrap())
        } else {
            None
        };
        let command = command_bytes(input);
        let expected = case
            .get("out")
            .and_then(Value::as_array)
            .and_then(|lines| lines.first())
            .and_then(Value::as_str)
            .unwrap();
        let mut output = Vec::new();
        handle_line(&fixture.app, &mut output, &command).unwrap();
        let newline = output.iter().position(|byte| *byte == b'\n').unwrap();
        let expected_line = format!("{expected}\n");
        assert_eq!(
            &output[..=newline],
            expected_line.as_bytes(),
            "case {index}: {command:?}"
        );
        checked += 1;
        drop(transfer_permit);
        drop(sub_permit);
    }
    assert_eq!(checked, 54);
}

#[test]
fn dispatch_usage_counts_range_and_subtitle_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let app = single_file_app(&temp, "movie.mkv", b"abcdef".to_vec(), false, None);
    let before = app.usage.snapshot().day_bytes;
    let mut range_output = Vec::new();
    handle_line(&app, &mut range_output, &range_command("movie.mkv", 1, 3)).unwrap();
    let expected = u64::try_from(range_output.len()).unwrap();
    assert_eq!(app.usage.snapshot().day_bytes - before, expected);
    let before = app.usage.snapshot().day_bytes;
    let mut subs_output = Vec::new();
    handle_line(&app, &mut subs_output, &subs_command("movie.mkv")).unwrap();
    assert!(!subs_output.is_empty());
    let expected = u64::try_from(subs_output.len()).unwrap();
    assert_eq!(app.usage.snapshot().day_bytes - before, expected);
}

#[test]
fn dispatch_blocked_usage_stops_at_the_next_range_chunk() {
    let temp = tempfile::tempdir().unwrap();
    let chunk = 256 * 1024;
    let data = vec![b'x'; chunk * 3];
    let app = single_file_app(&temp, "movie.mkv", data.clone(), false, Some("0.000262100"));
    let before = app.usage.snapshot().day_bytes;
    let mut output = Vec::new();
    handle_line(
        &app,
        &mut output,
        &range_command("movie.mkv", 0, u64::try_from(data.len()).unwrap() - 1),
    )
    .unwrap();
    let newline = output.iter().position(|byte| *byte == b'\n').unwrap();
    assert_eq!(output[newline + 1..].len(), chunk);
    let expected = u64::try_from(newline + 1 + chunk).unwrap();
    assert_eq!(app.usage.snapshot().day_bytes - before, expected);
    assert!(app.usage.is_blocked());
    let before = app.usage.snapshot().day_bytes;
    let mut blocked_output = Vec::new();
    handle_line(&app, &mut blocked_output, &range_command("movie.mkv", 0, 2)).unwrap();
    assert!(blocked_output.is_empty());
    assert_eq!(app.usage.snapshot().day_bytes, before);
}

#[test]
fn dispatch_busy_and_stop_do_not_count_or_write_payload() {
    let temp = tempfile::tempdir().unwrap();
    let app = single_file_app(&temp, "movie.mkv", b"abcdef".to_vec(), false, None);
    let permit = app.transfers.acquire(Duration::ZERO).unwrap();
    let before = app.usage.snapshot().day_bytes;
    let mut output = Vec::new();
    handle_line(&app, &mut output, &range_command("movie.mkv", 0, 2)).unwrap();
    assert_eq!(output, b"{\"ok\": false, \"error\": \"busy\"}\n");
    assert_eq!(app.usage.snapshot().day_bytes, before);
    drop(permit);
    app.stop.request();
    let mut stopped = Vec::new();
    handle_line(&app, &mut stopped, &range_command("movie.mkv", 0, 2)).unwrap();
    assert!(stopped.is_empty());
    assert_eq!(app.usage.snapshot().day_bytes, before);
}

struct CaptureLogger {
    records: Mutex<Vec<String>>,
}

static CAPTURE_LOGGER: CaptureLogger = CaptureLogger {
    records: Mutex::new(Vec::new()),
};
static LOGGER_ONCE: Once = Once::new();

impl log::Log for CaptureLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() == log::Level::Info
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            let mut records = self
                .records
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            records.push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

fn install_capture_logger() {
    LOGGER_ONCE.call_once(|| {
        log::set_logger(&CAPTURE_LOGGER).unwrap();
        log::set_max_level(log::LevelFilter::Info);
    });
}

fn take_access_records() -> Vec<String> {
    let mut records = CAPTURE_LOGGER
        .records
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let access = records
        .iter()
        .filter(|record| record.contains("access kind="))
        .cloned()
        .collect();
    records.clear();
    access
}

#[test]
fn dispatch_access_log_escapes_newlines_and_honors_the_switch() {
    install_capture_logger();
    take_access_records();
    let temp = tempfile::tempdir().unwrap();
    let app = single_file_app(&temp, "bad\nname.mkv", b"abcdef".to_vec(), true, None);
    let mut output = Vec::new();
    handle_line(&app, &mut output, &range_command("bad\nname.mkv", 0, 2)).unwrap();
    let records = take_access_records();
    assert_eq!(records.len(), 1);
    assert!(records[0].contains("bad\\nname.mkv"));
    assert!(!records[0].contains("bad\nname.mkv"));
    drop(app);
    let app = single_file_app(&temp, "bad\nname.mkv", b"abcdef".to_vec(), false, None);
    let mut output = Vec::new();
    handle_line(&app, &mut output, &range_command("bad\nname.mkv", 0, 2)).unwrap();
    assert!(take_access_records().is_empty());
}
