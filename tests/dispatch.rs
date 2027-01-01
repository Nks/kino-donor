#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

mod common;
#[path = "common/program.rs"]
mod program;

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::{Mutex, MutexGuard, Once, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use kino_donor::app::App;
use kino_donor::catalog::index::{Entry, Index};
use kino_donor::config::{Config, HubUrl};
use kino_donor::hub::tunnel::{TlsSetup, Tunnel, connect_with_timeouts};
use kino_donor::serve::handle_line;
use kino_donor::types::{Kind, Verdict};
use program::write_program;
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

fn subs_command_sidecars_only(path: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "op": "extract_subs",
        "kind": "movies",
        "path": path,
        "max_bytes": 65536,
        "sidecars_only": true
    }))
    .unwrap()
}

struct FailAfterWriter {
    accepted: usize,
    fail_after: usize,
}

impl std::io::Write for FailAfterWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if self.accepted >= self.fail_after {
            return Err(std::io::Error::other("injected write failure"));
        }
        let count = buffer.len().min(self.fail_after - self.accepted);
        self.accepted += count;
        Ok(count)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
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
        handle_line(&fixture.app, &mut output, &command, &|_| {}).unwrap();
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
    handle_line(
        &app,
        &mut range_output,
        &range_command("movie.mkv", 1, 3),
        &|_| {},
    )
    .unwrap();
    let expected = u64::try_from(range_output.len()).unwrap();
    assert_eq!(app.usage.snapshot().day_bytes - before, expected);
    let before = app.usage.snapshot().day_bytes;
    let mut subs_output = Vec::new();
    handle_line(&app, &mut subs_output, &subs_command("movie.mkv"), &|_| {}).unwrap();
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
        &|_| {},
    )
    .unwrap();
    let newline = output.iter().position(|byte| *byte == b'\n').unwrap();
    assert_eq!(output[newline + 1..].len(), chunk);
    let expected = u64::try_from(newline + 1 + chunk).unwrap();
    assert_eq!(app.usage.snapshot().day_bytes - before, expected);
    assert!(app.usage.is_blocked());
    let before = app.usage.snapshot().day_bytes;
    let mut blocked_output = Vec::new();
    handle_line(
        &app,
        &mut blocked_output,
        &range_command("movie.mkv", 0, 2),
        &|_| {},
    )
    .unwrap();
    assert!(blocked_output.is_empty());
    assert_eq!(app.usage.snapshot().day_bytes, before);
}

#[test]
fn dispatch_busy_is_counted_and_stop_does_not_write_payload() {
    let temp = tempfile::tempdir().unwrap();
    let app = single_file_app(&temp, "movie.mkv", b"abcdef".to_vec(), false, None);
    let permit = app.transfers.acquire(Duration::ZERO).unwrap();
    let before = app.usage.snapshot().day_bytes;
    let mut output = Vec::new();
    handle_line(
        &app,
        &mut output,
        &range_command("movie.mkv", 0, 2),
        &|_| {},
    )
    .unwrap();
    assert_eq!(output, b"{\"ok\": false, \"error\": \"busy\"}\n");
    let busy_bytes = u64::try_from(output.len()).unwrap();
    assert_eq!(app.usage.snapshot().day_bytes - before, busy_bytes);
    drop(permit);
    let before = app.usage.snapshot().day_bytes;
    app.stop.request();
    let mut stopped = Vec::new();
    handle_line(
        &app,
        &mut stopped,
        &range_command("movie.mkv", 0, 2),
        &|_| {},
    )
    .unwrap();
    assert!(stopped.is_empty());
    assert_eq!(app.usage.snapshot().day_bytes, before);
}

#[test]
fn a_pause_ends_a_running_subtitle_extraction_without_an_answer() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = single_file_app(&temp, "movie.mkv", b"abcdef".to_vec(), false, None);
    let config = std::sync::Arc::get_mut(&mut app.cfg).unwrap();
    let streams = r#"{"streams":[{"index":1,"codec_name":"subrip"}]}"#;
    for (program, name, script) in [
        (
            &mut config.ffprobe_path,
            "fake-ffprobe",
            &*format!("#!/bin/sh\necho '{streams}'\n"),
        ),
        (
            &mut config.ffmpeg_path,
            "slow-ffmpeg",
            "#!/bin/sh\nexec sleep 20\n",
        ),
    ] {
        *program = temp.path().join(name);
        write_program(program, script);
    }
    config.transfer_semaphore_timeout = Duration::from_secs(60);
    config.landlock = kino_donor::config::LandlockMode::Off;
    kino_donor::media::sandbox::set_test_sandbox_exe(env!("CARGO_BIN_EXE_kino-donor").into());
    let mut output = Vec::new();
    std::thread::scope(|scope| {
        let extraction = scope.spawn(|| {
            handle_line(&app, &mut output, &subs_command("movie.mkv"), &|_| {}).unwrap();
        });
        while fs::read_dir(&app.cfg.tmpdir).unwrap().next().is_none() {
            assert!(!extraction.is_finished(), "ffmpeg did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        fs::write(app.cfg.state_dir.join("paused"), b"").unwrap();
        app.usage.tick();
        let paused = std::time::Instant::now();
        extraction.join().unwrap();
        assert!(paused.elapsed() < Duration::from_secs(5));
    });
    assert_eq!(String::from_utf8(output).unwrap(), "");
}

#[test]
fn dispatch_published_link_must_resolve_to_indexed_video() {
    let temp = tempfile::tempdir().unwrap();
    let app = single_file_app(&temp, "movie.mkv", b"abcdef".to_vec(), false, None);
    let movies = temp.path().join("movies");
    fs::write(movies.join("private.mkv"), b"private").unwrap();
    fs::remove_file(movies.join("movie.mkv")).unwrap();
    std::os::unix::fs::symlink("private.mkv", movies.join("movie.mkv")).unwrap();
    for command in [range_command("movie.mkv", 0, 2), subs_command("movie.mkv")] {
        let mut output = Vec::new();
        handle_line(&app, &mut output, &command, &|_| {}).unwrap();
        assert_eq!(output, b"{\"ok\": false, \"error\": \"not_allowed\"}\n");
    }
}

#[test]
fn dispatch_published_link_cannot_change_video_extension() {
    let temp = tempfile::tempdir().unwrap();
    let app = single_file_app(&temp, "movie.mkv", b"abcdef".to_vec(), false, None);
    let movies = temp.path().join("movies");
    fs::write(movies.join("notes.txt"), b"notes").unwrap();
    fs::remove_file(movies.join("movie.mkv")).unwrap();
    std::os::unix::fs::symlink("notes.txt", movies.join("movie.mkv")).unwrap();
    let mut index = Index::new();
    index.insert(
        Kind::Movies,
        "movie.mkv",
        Entry {
            size: 6,
            mtime_ns: 0,
            offset: 0,
            probe_failed: false,
        },
    );
    index.insert(
        Kind::Movies,
        "notes.txt",
        Entry {
            size: 5,
            mtime_ns: 0,
            offset: 0,
            probe_failed: false,
        },
    );
    app.index.store(index);
    let mut output = Vec::new();
    handle_line(
        &app,
        &mut output,
        &range_command("movie.mkv", 0, 2),
        &|_| {},
    )
    .unwrap();
    assert_eq!(output, b"{\"ok\": false, \"error\": \"not_allowed\"}\n");
}

#[test]
fn dispatch_kinoignore_is_rechecked_for_range_and_subs() {
    let temp = tempfile::tempdir().unwrap();
    let app = single_file_app(&temp, "movie.mkv", b"abcdef".to_vec(), false, None);
    fs::write(temp.path().join("movies/.kinoignore"), b"movie.mkv\n").unwrap();
    for command in [range_command("movie.mkv", 0, 2), subs_command("movie.mkv")] {
        let mut output = Vec::new();
        handle_line(&app, &mut output, &command, &|_| {}).unwrap();
        assert_eq!(output, b"{\"ok\": false, \"error\": \"not_allowed\"}\n");
    }
}

fn peak_kib() -> u64 {
    fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|value| value.split_whitespace().next())
        .and_then(|value| value.parse().ok())
        .unwrap()
}

#[test]
#[ignore = "started by dispatch_parallel_requests_share_the_ignore_memory_limit"]
fn dispatch_ignore_memory_child() {
    const REQUESTS: usize = 24;
    let temp = tempfile::tempdir().unwrap();
    let film = format!("{}movie.mkv", "d/".repeat(30));
    let app = single_file_app(&temp, &film, b"abcdef".to_vec(), false, None);
    let mut folder = temp.path().join("movies");
    for depth in 0..=30 {
        let mut text = String::new();
        for index in 0..1_000 {
            text.push_str(&format!("{:x<260}\n", format!("{depth}-{index}-")));
        }
        fs::write(folder.join(".kinoignore"), text).unwrap();
        folder.push("d");
    }
    let before = peak_kib();
    std::thread::scope(|scope| {
        for _ in 0..REQUESTS {
            scope.spawn(|| {
                let mut output = Vec::new();
                handle_line(&app, &mut output, &range_command(&film, 9, 10), &|_| {}).unwrap();
                assert_eq!(
                    output,
                    b"{\"ok\": false, \"error\": \"range_out_of_bounds\"}\n"
                );
            });
        }
    });
    let used = peak_kib() - before;
    println!("{REQUESTS} requests used {used} KiB");
    assert!(used < 48 * 1024, "{used} KiB");
}

#[test]
fn dispatch_parallel_requests_share_the_ignore_memory_limit() {
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "dispatch_ignore_memory_child",
            "--nocapture",
            "--ignored",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    println!("{stdout}");
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn dispatch_ignore_files_of_one_path_share_the_step_limit() {
    let temp = tempfile::tempdir().unwrap();
    let name = "a".repeat(200);
    let film = format!("{}film.mkv", format!("{name}/").repeat(8));
    let app = single_file_app(&temp, &film, b"abcdef".to_vec(), false, None);
    let rules = format!("/*{}\u{2603}\n", "?".repeat(100)).repeat(10);
    let folders: Vec<_> = (0..4)
        .map(|depth| {
            let folder = temp
                .path()
                .join("movies")
                .join(format!("{name}/").repeat(depth));
            folder.join(".kinoignore")
        })
        .collect();
    let served = || {
        let mut output = Vec::new();
        handle_line(&app, &mut output, &range_command(&film, 0, 5), &|_| {}).unwrap();
        if output.ends_with(b"abcdef") {
            return true;
        }
        assert_eq!(output, b"{\"ok\": false, \"error\": \"not_allowed\"}\n");
        false
    };
    for file in &folders {
        fs::write(file, &rules).unwrap();
        assert!(served(), "{}", file.display());
        fs::remove_file(file).unwrap();
    }
    for file in &folders {
        fs::write(file, &rules).unwrap();
    }
    assert!(!served());
}

#[test]
fn dispatch_oversized_rule_list_refuses_the_film() {
    let temp = tempfile::tempdir().unwrap();
    let app = single_file_app(&temp, "movie.mkv", b"abcdef".to_vec(), false, None);
    let rules = temp.path().join("movies/.kinoignore");
    fs::write(&rules, "a\n".repeat(1_000)).unwrap();
    let mut output = Vec::new();
    handle_line(
        &app,
        &mut output,
        &range_command("movie.mkv", 0, 5),
        &|_| {},
    )
    .unwrap();
    assert!(output.ends_with(b"abcdef"));
    fs::write(&rules, "a\n".repeat(1_001)).unwrap();
    for command in [range_command("movie.mkv", 0, 5), subs_command("movie.mkv")] {
        let mut output = Vec::new();
        handle_line(&app, &mut output, &command, &|_| {}).unwrap();
        assert_eq!(output, b"{\"ok\": false, \"error\": \"not_allowed\"}\n");
    }
}

#[test]
fn dispatch_kinoignore_filters_sidecars_after_index_load() {
    let temp = tempfile::tempdir().unwrap();
    let app = single_file_app(&temp, "movie.mkv", b"abcdef".to_vec(), false, None);
    let movies = temp.path().join("movies");
    fs::write(
        movies.join("movie.en.srt"),
        b"1\n00:00:00,000 --> 00:00:01,000\nHello\n",
    )
    .unwrap();
    let mut before = Vec::new();
    handle_line(&app, &mut before, &subs_command("movie.mkv"), &|_| {}).unwrap();
    assert!(String::from_utf8_lossy(&before).contains("\"source\": \"external\""));
    fs::write(movies.join(".kinoignore"), b"movie.en.srt\n").unwrap();
    let mut after = Vec::new();
    handle_line(&app, &mut after, &subs_command("movie.mkv"), &|_| {}).unwrap();
    assert!(!String::from_utf8_lossy(&after).contains("\"source\": \"external\""));
}

#[test]
fn dispatch_linked_subtitle_folder_checks_the_linked_path() {
    let temp = tempfile::tempdir().unwrap();
    let app = single_file_app(&temp, "Movie/movie.mkv", b"abcdef".to_vec(), false, None);
    let movies = temp.path().join("movies");
    fs::create_dir_all(movies.join("pool")).unwrap();
    fs::write(
        movies.join("pool/secret.srt"),
        b"1\n00:00:00,000 --> 00:00:01,000\nHello\n",
    )
    .unwrap();
    std::os::unix::fs::symlink("../pool", movies.join("Movie/Subs")).unwrap();

    let mut before = Vec::new();
    handle_line(&app, &mut before, &subs_command("Movie/movie.mkv"), &|_| {}).unwrap();
    assert!(String::from_utf8_lossy(&before).contains("\"source\": \"external\""));

    fs::write(movies.join("Movie/.kinoignore"), b"secret.srt\n").unwrap();
    let mut after = Vec::new();
    handle_line(&app, &mut after, &subs_command("Movie/movie.mkv"), &|_| {}).unwrap();
    assert!(!String::from_utf8_lossy(&after).contains("\"source\": \"external\""));
}

#[test]
fn dispatch_every_error_reply_counts_as_traffic() {
    let temp = tempfile::tempdir().unwrap();
    let app = single_file_app(&temp, "movie.mkv", b"abcdef".to_vec(), false, None);
    for (line, error) in [
        (&b"junk"[..], "invalid_command"),
        (br#"{"op":"dance"}"#, "unknown_op"),
        (br#"{"op":"range","path":"movie.mkv"}"#, "invalid_range"),
        (
            br#"{"op":"extract_subs","path":"movie.mkv","max_bytes":0}"#,
            "invalid_max_bytes",
        ),
        (
            br#"{"op":"range","path":"gone.mkv","start":0,"end":1}"#,
            "not_allowed",
        ),
    ] {
        let before = app.usage.snapshot().day_bytes;
        let mut output = Vec::new();
        handle_line(&app, &mut output, line, &|_| {}).unwrap();
        let expected = format!("{{\"ok\": false, \"error\": \"{error}\"}}\n");
        assert_eq!(String::from_utf8_lossy(&output), expected);
        let counted = app.usage.snapshot().day_bytes - before;
        assert_eq!(counted, expected.len() as u64, "{error}");
    }
}

#[test]
fn dispatch_a_system_error_is_refused_and_its_cause_is_logged() {
    let _guard = capture_access();
    let temp = tempfile::tempdir().unwrap();
    let app = single_file_app(&temp, "broken-disk.mkv", b"abcdef".to_vec(), false, None);
    let film = temp.path().join("movies/broken-disk.mkv");
    let warnings = |target: &str| {
        fs::remove_file(&film).unwrap();
        std::os::unix::fs::symlink(target, &film).unwrap();
        let mut output = Vec::new();
        let command = range_command("broken-disk.mkv", 0, 2);
        handle_line(&app, &mut output, &command, &|_| {}).unwrap();
        assert_eq!(output, b"{\"ok\": false, \"error\": \"not_allowed\"}\n");
        let mut records = CAPTURE_LOGGER.records.lock().unwrap();
        records.retain(|record| record.contains("broken-disk.mkv"));
        std::mem::take(&mut *records)
    };
    let logged = warnings(&"x".repeat(300));
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(logged[0].contains("(os error 36)"), "{logged:?}");
    assert!(warnings("broken-disk.mkv").is_empty());
    assert!(warnings("../../outside.mkv").is_empty());
}

fn sidecar_texts_with_command(app: &App, command: &[u8]) -> Vec<String> {
    let mut output = Vec::new();
    handle_line(app, &mut output, command, &|_| {}).unwrap();
    let reply: Value = serde_json::from_slice(&output).unwrap();
    let mut texts: Vec<String> = reply["tracks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|track| {
            STANDARD
                .decode(track["data_b64"].as_str().unwrap())
                .unwrap()
        })
        .map(|data| String::from_utf8(data).unwrap())
        .collect();
    texts.sort();
    texts
}

fn sidecar_texts(app: &App, film: &str) -> Vec<String> {
    sidecar_texts_with_command(app, &subs_command(film))
}

#[test]
fn dispatch_sidecars_only_skips_media_tools_and_keeps_hidden_files_hidden() {
    // Keep the inherited trace descriptor away from tests that spawn this binary.
    if std::env::var_os("KINO_SIDECAR_TRACE_CHILD").is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "dispatch_sidecars_only_skips_media_tools_and_keeps_hidden_files_hidden",
                "--nocapture",
            ])
            .env("KINO_SIDECAR_TRACE_CHILD", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let mut app = single_file_app(&temp, "movie.mkv", b"abcdef".to_vec(), false, None);
    let movies = temp.path().join("movies");
    fs::write(movies.join("movie.en.srt"), b"visible").unwrap();
    fs::write(movies.join("movie.fr.srt"), b"hidden").unwrap();
    fs::write(movies.join(".kinoignore"), b"movie.fr.srt\n").unwrap();

    let streams = r#"{"streams":[{"index":1,"codec_name":"subrip"}]}"#;
    let config = std::sync::Arc::get_mut(&mut app.cfg).unwrap();
    let ffprobe = temp.path().join("fake-ffprobe");
    let ffmpeg = temp.path().join("fake-ffmpeg");
    let ffprobe_runs = temp.path().join("ffprobe-started");
    let ffprobe_held = temp.path().join("ffprobe-held");
    let ffmpeg_runs = temp.path().join("ffmpeg-started");
    fs::write(&ffprobe_held, "").unwrap();
    // The ffprobe sandbox cannot open a trace file, so inherit a writable descriptor.
    let ffprobe_trace = rustix::fs::open(
        &ffprobe_held,
        rustix::fs::OFlags::WRONLY,
        rustix::fs::Mode::empty(),
    )
    .unwrap();
    let ffprobe_fd = std::os::fd::AsRawFd::as_raw_fd(&ffprobe_trace);
    write_program(
        &ffprobe,
        &format!("#!/bin/sh\necho run >&{ffprobe_fd}\necho '{streams}'\n"),
    );
    write_program(
        &ffmpeg,
        &format!(
            "#!/bin/sh\necho run > '{}'\nfor last; do :; done\necho embedded-subtitle > \"$last\"\n",
            ffmpeg_runs.display()
        ),
    );
    config.ffprobe_path = ffprobe;
    config.ffmpeg_path = ffmpeg;
    config.landlock = kino_donor::config::LandlockMode::Off;
    kino_donor::media::sandbox::set_test_sandbox_exe(env!("CARGO_BIN_EXE_kino-donor").into());

    let texts = sidecar_texts_with_command(&app, &subs_command_sidecars_only("movie.mkv"));
    assert_eq!(texts, vec!["visible".to_owned()]);
    assert!(!ffprobe_runs.exists());
    assert_eq!(fs::read_to_string(&ffprobe_held).unwrap(), "");
    assert!(!ffmpeg_runs.exists());
    // Keep the trace path absent until the full request.
    fs::rename(&ffprobe_held, &ffprobe_runs).unwrap();

    let texts = sidecar_texts(&app, "movie.mkv");
    assert_eq!(
        texts,
        vec!["embedded-subtitle\n".to_owned(), "visible".to_owned()]
    );
    assert!(ffprobe_runs.exists());
    assert_eq!(fs::read_to_string(&ffprobe_runs).unwrap(), "run\n");
    assert!(ffmpeg_runs.exists());
}

#[test]
fn dispatch_sidecars_only_ignores_a_remembered_full_extraction_failure() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = single_file_app(&temp, "movie.mkv", b"abcdef".to_vec(), false, None);
    let movies = temp.path().join("movies");
    fs::write(movies.join("movie.en.srt"), b"visible").unwrap();

    let config = std::sync::Arc::get_mut(&mut app.cfg).unwrap();
    let ffprobe = temp.path().join("fake-ffprobe");
    write_program(&ffprobe, "#!/bin/sh\nexit 1\n");
    config.ffprobe_path = ffprobe;
    config.landlock = kino_donor::config::LandlockMode::Off;
    kino_donor::media::sandbox::set_test_sandbox_exe(env!("CARGO_BIN_EXE_kino-donor").into());

    let mut output = Vec::new();
    handle_line(&app, &mut output, &subs_command("movie.mkv"), &|_| {}).unwrap();
    let reply: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"], "ffprobe_failed");
    assert_eq!(app.failures.len(), 1);

    let mut output = Vec::new();
    handle_line(
        &app,
        &mut output,
        &subs_command_sidecars_only("movie.mkv"),
        &|_| {},
    )
    .unwrap();
    let reply: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(reply["ok"], true);
    let tracks = reply["tracks"].as_array().unwrap();
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0]["source"], "external");
    let data = STANDARD
        .decode(tracks[0]["data_b64"].as_str().unwrap())
        .unwrap();
    assert_eq!(data, b"visible".to_vec());
}

#[test]
fn dispatch_a_hidden_subtitle_of_the_film_is_never_read() {
    let temp = tempfile::tempdir().unwrap();
    let app = single_file_app(&temp, "Film/film.mkv", b"abcdef".to_vec(), false, None);
    let movies = temp.path().join("movies");
    let link = std::os::unix::fs::symlink::<&str, std::path::PathBuf>;
    fs::write(movies.join("Film/other.mkv"), b"other").unwrap();
    for (path, text) in [
        ("Film/film.en.srt", "beside"),
        ("pool/linked.srt", "linked"),
        ("Film/Subs/film.fr.srt", "folder"),
        ("store/film.it.srt", "linked folder"),
    ] {
        fs::create_dir_all(movies.join(path).parent().unwrap()).unwrap();
        fs::write(movies.join(path), text).unwrap();
    }
    link("../pool/linked.srt", movies.join("Film/film.ru.srt")).unwrap();
    link("../store", movies.join("Film/Sub")).unwrap();
    let all = ["beside", "folder", "linked", "linked folder"];
    assert_eq!(sidecar_texts(&app, "Film/film.mkv"), all);
    for (ignore, rule, hidden) in [
        (".kinoignore", "film.en.srt", "beside"),
        ("Film/.kinoignore", "/film.en.srt", "beside"),
        (".kinoignore", "film.ru.srt", "linked"),
        (".kinoignore", "/pool/linked.srt", "linked"),
        (".kinoignore", "pool/", "linked"),
        ("pool/.kinoignore", "", "linked"),
        (".kinoignore", "film.fr.srt", "folder"),
        (".kinoignore", "/Film/Subs/", "folder"),
        ("Film/Subs/.kinoignore", "", "folder"),
        ("Film/.kinoignore", "/Sub/film.it.srt", "linked folder"),
        ("Film/.kinoignore", "/Sub/", "linked folder"),
        (".kinoignore", "/store/film.it.srt", "linked folder"),
        (".kinoignore", "store/", "linked folder"),
        ("store/.kinoignore", "", "linked folder"),
    ] {
        fs::write(movies.join(ignore), rule).unwrap();
        let left: Vec<_> = all.into_iter().filter(|text| *text != hidden).collect();
        assert_eq!(
            sidecar_texts(&app, "Film/film.mkv"),
            left,
            "{ignore}: {rule}"
        );
        fs::remove_file(movies.join(ignore)).unwrap();
    }
    drop(app);
    for (rules, left) in [
        ("film.en.srt,Subs", &["linked", "linked folder"][..]),
        ("pool,store", &["beside", "folder"][..]),
    ] {
        let app = build_app(
            &movies,
            &temp.path().join("tv"),
            temp.path(),
            rules,
            false,
            None,
        );
        let mut index = Index::new();
        index.insert(
            Kind::Movies,
            "Film/film.mkv",
            Entry {
                size: 6,
                mtime_ns: 0,
                offset: 0,
                probe_failed: false,
            },
        );
        app.index.store(index);
        assert_eq!(sidecar_texts(&app, "Film/film.mkv"), left, "{rules}");
    }
}

#[test]
fn dispatch_failed_subtitle_send_counts_only_accepted_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let app = single_file_app(&temp, "movie.mkv", b"abcdef".to_vec(), false, None);
    fs::write(temp.path().join("movies/movie.en.srt"), vec![b'x'; 20_000]).unwrap();
    let before = app.usage.snapshot().day_bytes;
    let mut writer = FailAfterWriter {
        accepted: 0,
        fail_after: 8 * 1024,
    };
    let result = handle_line(&app, &mut writer, &subs_command("movie.mkv"), &|_| {});
    assert!(result.is_err());
    let expected = u64::try_from(writer.accepted).unwrap();
    assert_eq!(app.usage.snapshot().day_bytes - before, expected);
}

#[test]
fn dispatch_empty_file_is_planned_before_permits() {
    let temp = tempfile::tempdir().unwrap();
    let app = single_file_app(&temp, "empty.mkv", Vec::new(), false, None);
    let _transfer_permit = app.transfers.acquire(Duration::ZERO).unwrap();
    let _sub_permit = app.subs.acquire(Duration::ZERO).unwrap();
    let mut output = Vec::new();
    handle_line(
        &app,
        &mut output,
        &range_command("empty.mkv", 0, 0),
        &|_| {},
    )
    .unwrap();
    assert_eq!(output, b"{\"ok\": false, \"error\": \"empty_file\"}\n");
}

struct CaptureLogger {
    records: Mutex<Vec<String>>,
}

static CAPTURE_LOGGER: CaptureLogger = CaptureLogger {
    records: Mutex::new(Vec::new()),
};
static LOGGER_ONCE: Once = Once::new();
static ACCESS_LOG_TEST_LOCK: Mutex<()> = Mutex::new(());

impl log::Log for CaptureLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Info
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
    let _guard = ACCESS_LOG_TEST_LOCK.lock().unwrap();
    install_capture_logger();
    take_access_records();
    let temp = tempfile::tempdir().unwrap();
    let app = single_file_app(&temp, "bad\nname.mkv", b"abcdef".to_vec(), true, None);
    let mut output = Vec::new();
    handle_line(
        &app,
        &mut output,
        &range_command("bad\nname.mkv", 0, 2),
        &|_| {},
    )
    .unwrap();
    let records = take_access_records();
    assert_eq!(records.len(), 1);
    assert!(records[0].contains("bad\\nname.mkv"));
    assert!(!records[0].contains("bad\nname.mkv"));
    drop(app);
    let app = single_file_app(&temp, "bad\nname.mkv", b"abcdef".to_vec(), false, None);
    let mut output = Vec::new();
    handle_line(
        &app,
        &mut output,
        &range_command("bad\nname.mkv", 0, 2),
        &|_| {},
    )
    .unwrap();
    assert!(take_access_records().is_empty());
}

#[test]
fn dispatch_access_log_quotes_paths_with_spaces() {
    let _guard = ACCESS_LOG_TEST_LOCK.lock().unwrap();
    install_capture_logger();
    take_access_records();
    let temp = tempfile::tempdir().unwrap();
    let app = single_file_app(
        &temp,
        "x bytes=0 result=busy.mkv",
        b"abcdef".to_vec(),
        true,
        None,
    );
    let _permit = app.transfers.acquire(Duration::ZERO).unwrap();
    let mut output = Vec::new();
    handle_line(
        &app,
        &mut output,
        &range_command("x bytes=0 result=busy.mkv", 0, 2),
        &|_| {},
    )
    .unwrap();
    assert_eq!(output, b"{\"ok\": false, \"error\": \"busy\"}\n");
    let records = take_access_records();
    assert_eq!(records.len(), 1);
    assert!(records[0].contains("path=\"x bytes=0 result=busy.mkv\""));
    assert!(records[0].contains("result=busy"));
}

const LONG_FILM_BYTES: u64 = 64 * 1024 * 1024;

type TlsHub = rustls::StreamOwned<rustls::ServerConnection, TcpStream>;

trait HubStream: Read + Write {
    fn send_key_update(&mut self) {}
}

impl HubStream for TcpStream {}

impl HubStream for TlsHub {
    fn send_key_update(&mut self) {
        self.conn.refresh_traffic_keys().unwrap();
        self.flush().unwrap();
    }
}

struct FailingWriter<F>(F);

impl<F: FnMut() -> io::Error> Write for FailingWriter<F> {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err((self.0)())
    }

    fn flush(&mut self) -> io::Result<()> {
        Err((self.0)())
    }
}

fn capture_access() -> MutexGuard<'static, ()> {
    let guard = ACCESS_LOG_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    install_capture_logger();
    take_access_records();
    guard
}

fn failed_access(app: &App, out: &mut dyn Write, command: &[u8]) -> (ErrorKind, String) {
    let error = handle_line(app, out, command, &|_| {}).unwrap_err();
    let records = take_access_records();
    assert_eq!(records.len(), 1, "{records:?}");
    let (_, result) = records[0].rsplit_once(" result=").unwrap();
    (error.kind(), result.to_owned())
}

fn long_film_app(temp: &TempDir) -> App {
    let app = single_file_app(temp, "movie.mkv", b"abcdef".to_vec(), true, None);
    fs::File::options()
        .write(true)
        .open(temp.path().join("movies/movie.mkv"))
        .unwrap()
        .set_len(LONG_FILM_BYTES)
        .unwrap();
    app
}

fn open_tunnel(
    https: bool,
    write_timeout: Duration,
    hub: impl FnOnce(Box<dyn HubStream>) + Send + 'static,
) -> (Tunnel, JoinHandle<()>) {
    let cert = common::make_cert();
    let server = common::server_config(&cert);
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    socket2::SockRef::from(&listener)
        .set_recv_buffer_size(64 * 1024)
        .unwrap();
    let mut config = common::make_config(&cert, listener.local_addr().unwrap().port());
    config.hub = HubUrl {
        https,
        ..HubUrl::clone(&config.hub)
    }
    .into();
    let hub = std::thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        let mut stream: Box<dyn HubStream> = if https {
            let connection = rustls::ServerConnection::new(server).unwrap();
            Box::new(TlsHub::new(connection, socket))
        } else {
            Box::new(socket)
        };
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            head.extend(byte);
        }
        stream
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
            .unwrap();
        stream.flush().unwrap();
        hub(stream);
    });
    let tunnel = connect_with_timeouts(
        &config,
        &TlsSetup::new(&config).unwrap(),
        Instant::now() + Duration::from_secs(10),
        write_timeout,
    )
    .unwrap();
    (tunnel, hub)
}

#[test]
fn dispatch_access_log_says_that_the_hub_closed_a_running_range() {
    let _guard = capture_access();
    let temp = tempfile::tempdir().unwrap();
    let app = long_film_app(&temp);
    let (mut tunnel, hub) = open_tunnel(true, Duration::from_secs(30), |mut stream| {
        stream.read_exact(&mut vec![0; 300_000]).unwrap();
    });
    let command = range_command("movie.mkv", 0, LONG_FILM_BYTES - 1);
    let (kind, result) = failed_access(&app, &mut tunnel, &command);
    hub.join().unwrap();
    assert_eq!(result, "closed_by_hub", "{kind:?}");
}

fn assert_a_hanging_hub_ends_the_range_at_the_write_timeout(https: bool) {
    let _guard = capture_access();
    let timeout = Duration::from_secs(2);
    let temp = tempfile::tempdir().unwrap();
    let app = long_film_app(&temp);
    let (release, wait) = mpsc::channel::<()>();
    let (mut tunnel, hub) = open_tunnel(https, timeout, move |_stream| {
        let _ = wait.recv();
    });
    let command = range_command("movie.mkv", 0, LONG_FILM_BYTES - 1);
    let started = Instant::now();
    let (kind, result) = failed_access(&app, &mut tunnel, &command);
    assert_eq!(app.transfers.in_use(), 0);
    tunnel.flush().unwrap_err();
    tunnel.read_command(Duration::from_secs(30)).unwrap_err();
    drop(tunnel);
    let took = started.elapsed();
    drop(release);
    hub.join().unwrap();
    assert_eq!(result, "send_error", "{kind:?}");
    assert!(took >= timeout && took < timeout * 2, "{took:?}");
}

#[test]
fn dispatch_a_range_to_a_hanging_hub_ends_at_the_write_timeout() {
    assert_a_hanging_hub_ends_the_range_at_the_write_timeout(true);
}

#[test]
fn dispatch_a_range_to_a_hanging_plain_hub_ends_at_the_write_timeout() {
    assert_a_hanging_hub_ends_the_range_at_the_write_timeout(false);
}

#[test]
fn dispatch_access_log_does_not_take_a_hanging_hub_that_still_sends_for_a_closed_one() {
    let _guard = capture_access();
    let temp = tempfile::tempdir().unwrap();
    let app = long_film_app(&temp);
    let (release, wait) = mpsc::channel::<()>();
    let (mut tunnel, hub) = open_tunnel(true, Duration::from_secs(1), move |mut stream| {
        while wait.recv_timeout(Duration::from_millis(200)) == Err(mpsc::RecvTimeoutError::Timeout)
        {
            stream.send_key_update();
        }
    });
    let command = range_command("movie.mkv", 0, LONG_FILM_BYTES - 1);
    let (kind, result) = failed_access(&app, &mut tunnel, &command);
    drop(release);
    hub.join().unwrap();
    assert_eq!(result, "send_error", "{kind:?}");
}

fn assert_a_slow_hub_gets_the_whole_range(https: bool) {
    let _guard = capture_access();
    let temp = tempfile::tempdir().unwrap();
    let app = long_film_app(&temp);
    let (mut tunnel, hub) = open_tunnel(https, Duration::from_secs(4), |stream| {
        let mut stream = BufReader::new(stream);
        stream.read_until(b'\n', &mut Vec::new()).unwrap();
        let mut read = |bytes| {
            let count = io::copy(&mut stream.by_ref().take(bytes), &mut io::sink()).unwrap();
            assert_eq!(count, bytes);
        };
        let little = 128 * 1024;
        for _ in 0..6 {
            std::thread::sleep(Duration::from_secs(1));
            read(little);
        }
        read(LONG_FILM_BYTES - 6 * little);
    });
    let command = range_command("movie.mkv", 0, LONG_FILM_BYTES - 1);
    let result = handle_line(&app, &mut tunnel, &command, &|_| {});
    drop(tunnel);
    hub.join().unwrap();
    result.unwrap();
}

#[test]
fn dispatch_a_slow_hub_gets_the_whole_range() {
    assert_a_slow_hub_gets_the_whole_range(true);
}

#[test]
fn dispatch_a_slow_plain_hub_gets_the_whole_range() {
    assert_a_slow_hub_gets_the_whole_range(false);
}

#[test]
fn dispatch_access_log_keeps_stopped_when_the_agent_closes_the_tunnel() {
    let _guard = capture_access();
    let temp = tempfile::tempdir().unwrap();
    let app = long_film_app(&temp);
    let (release, wait) = mpsc::channel::<()>();
    let (mut tunnel, hub) = open_tunnel(true, Duration::from_secs(30), move |_stream| {
        let _ = wait.recv();
    });
    let closer = tunnel.closer();
    let command = range_command("movie.mkv", 0, LONG_FILM_BYTES - 1);
    let (kind, result) = std::thread::scope(|scope| {
        let transfer = scope.spawn(|| failed_access(&app, &mut tunnel, &command));
        let mut sent = 0;
        while sent == 0 || sent != app.usage.snapshot().day_bytes {
            sent = app.usage.snapshot().day_bytes;
            std::thread::sleep(Duration::from_millis(300));
        }
        app.stop.request();
        let closed = Instant::now();
        closer.close();
        let ended = transfer.join().unwrap();
        assert!(closed.elapsed() < Duration::from_secs(5));
        ended
    });
    drop(release);
    hub.join().unwrap();
    assert_eq!(result, "stopped", "{kind:?}");
}

#[test]
fn dispatch_access_log_names_the_cause_of_a_failed_send() {
    let _guard = capture_access();
    let temp = tempfile::tempdir().unwrap();
    let app = single_file_app(&temp, "movie.mkv", b"abcdef".to_vec(), true, None);
    for command in [range_command("movie.mkv", 0, 5), subs_command("movie.mkv")] {
        for (kind, expected) in [
            (ErrorKind::BrokenPipe, "closed_by_hub"),
            (ErrorKind::ConnectionReset, "closed_by_hub"),
            (ErrorKind::ConnectionAborted, "closed_by_hub"),
            (ErrorKind::UnexpectedEof, "closed_by_hub"),
            (ErrorKind::NotConnected, "closed_by_hub"),
            (ErrorKind::WriteZero, "closed_by_hub"),
            (ErrorKind::WouldBlock, "send_error"),
            (ErrorKind::TimedOut, "send_error"),
            (ErrorKind::Other, "send_error"),
        ] {
            let mut out = FailingWriter(|| kind.into());
            assert_eq!(
                failed_access(&app, &mut out, &command),
                (kind, expected.to_owned())
            );
        }
    }
}

#[test]
fn dispatch_access_log_keeps_stopped_for_a_send_that_fails_at_a_stop_or_pause() {
    let _guard = capture_access();
    let stop = |app: &App| app.stop.request();
    let pause = |app: &App| {
        fs::write(app.cfg.state_dir.join("paused"), b"").unwrap();
        app.usage.tick();
    };
    for end in [&stop as &dyn Fn(&App), &pause] {
        for command in [range_command("movie.mkv", 0, 5), subs_command("movie.mkv")] {
            let temp = tempfile::tempdir().unwrap();
            let app = single_file_app(&temp, "movie.mkv", b"abcdef".to_vec(), true, None);
            let mut out = FailingWriter(|| {
                end(&app);
                ErrorKind::BrokenPipe.into()
            });
            assert_eq!(
                failed_access(&app, &mut out, &command),
                (ErrorKind::BrokenPipe, "stopped".to_owned())
            );
        }
    }
}

#[test]
fn dispatch_judges_every_command_once() {
    let temp = tempfile::tempdir().unwrap();
    let app = single_file_app(&temp, "movie.mkv", b"abcdef".to_vec(), false, None);
    let judge = |line: &[u8]| {
        let verdicts = std::cell::RefCell::new(Vec::new());
        let mut output = Vec::new();
        handle_line(&app, &mut output, line, &|verdict| {
            verdicts.borrow_mut().push(verdict);
        })
        .unwrap();
        (
            verdicts.into_inner(),
            String::from_utf8_lossy(&output).into_owned(),
        )
    };
    let raw = |text: &str| format!("{text}\n").into_bytes();
    let permit = app.transfers.acquire(Duration::ZERO).unwrap();
    let (verdicts, output) = judge(&range_command("movie.mkv", 0, 2));
    drop(permit);
    assert!(output.contains("busy"), "{output}");
    assert_eq!(verdicts, [Verdict::Accepted]);
    for (line, verdict, answer) in [
        (raw(r#"{"op":"ping"}"#), Verdict::Accepted, "pong"),
        (
            range_command("movie.mkv", 0, 2),
            Verdict::Accepted,
            "length",
        ),
        (subs_command("movie.mkv"), Verdict::Accepted, ""),
        (
            range_command("removed.mkv", 0, 2),
            Verdict::Unavailable,
            "not_allowed",
        ),
        (
            subs_command("removed.mkv"),
            Verdict::Unavailable,
            "not_allowed",
        ),
        (
            range_command("movie.mkv", 6, 7),
            Verdict::Unavailable,
            "range_out_of_bounds",
        ),
        (raw("not json"), Verdict::Malformed, "invalid_command"),
        (raw(r#"{"op":"dance"}"#), Verdict::Malformed, "unknown_op"),
        (
            raw(r#"{"op":"range","kind":"music","path":"movie.mkv","start":0,"end":1}"#),
            Verdict::Malformed,
            "invalid_kind",
        ),
        (
            raw(r#"{"op":"range","kind":"movies","start":0,"end":1}"#),
            Verdict::Malformed,
            "invalid_path",
        ),
        (
            range_command("movie.mkv", 2, 1),
            Verdict::Malformed,
            "invalid_range",
        ),
        (
            raw(r#"{"op":"extract_subs","kind":"movies","path":"movie.mkv","max_bytes":0}"#),
            Verdict::Malformed,
            "invalid_max_bytes",
        ),
    ] {
        let (verdicts, output) = judge(&line);
        assert!(output.contains(answer), "{output}");
        assert_eq!(verdicts, [verdict], "{output}");
    }
    fs::remove_file(temp.path().join("movies/movie.mkv")).unwrap();
    for line in [range_command("movie.mkv", 0, 2), subs_command("movie.mkv")] {
        let (verdicts, output) = judge(&line);
        assert!(output.contains("not_found"), "{output}");
        assert_eq!(verdicts, [Verdict::Unavailable]);
    }
}
