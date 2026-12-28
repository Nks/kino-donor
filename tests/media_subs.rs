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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

use base64::Engine as _;
use kino_donor::config::{Config, LandlockMode};
use kino_donor::fsroot::MediaRoot;
use kino_donor::media::sandbox::{media_slot, set_test_sandbox_exe};
use kino_donor::media::subs::{
    FailureMemory, MAX_SUB_TRACK_BYTES, SubsCtx, SubsError, SubsFailure, SubsReply, cap_stderr,
    extract, guess_lang, subtitle_timeout, sweep_leftovers,
};
use kino_donor::shutdown::Stop;
use kino_donor::types::{Kind, SubTrack};

static SANDBOX_EXE_INIT: Once = Once::new();
static WARNINGS_INIT: Once = Once::new();
static WARNINGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Warnings;

impl log::Log for Warnings {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        if record.level() == log::Level::Warn {
            WARNINGS.lock().unwrap().push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

fn keep_warnings() {
    WARNINGS_INIT.call_once(|| {
        log::set_logger(&Warnings).unwrap();
        log::set_max_level(log::LevelFilter::Warn);
    });
}

fn warnings_with(text: &str) -> Vec<String> {
    WARNINGS
        .lock()
        .unwrap()
        .iter()
        .filter(|line| line.contains(text))
        .cloned()
        .collect()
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

fn test_config(tmpdir: &Path) -> Config {
    ensure_sandbox_exe();
    Config::from_lookup(&|name| match name {
        "HUB_URL" => Some(OsString::from("https://localhost")),
        "DONOR_TOKEN" => Some(OsString::from("test-token")),
        "MOVIES_DIR" => Some(OsString::from("/tmp/movies")),
        "TV_DIR" => Some(OsString::from("/tmp/tv")),
        "STATE_DIR" => Some(OsString::from("/tmp/state")),
        "TMPDIR" => Some(tmpdir.as_os_str().to_owned()),
        "FFMPEG_PATH" => Some(OsString::from("/usr/bin/ffmpeg")),
        "FFPROBE_PATH" => Some(OsString::from("/usr/bin/ffprobe")),
        "PROBE_TIMEOUT_SEC" => Some(OsString::from("10")),
        "SUB_MIN_READ_MBYTES_PER_SEC" => Some(OsString::from("30")),
        "SUB_TIMEOUT_MAX_SEC" => Some(OsString::from("300")),
        "TRANSFER_SEMAPHORE_TIMEOUT_SEC" => Some(OsString::from("60")),
        "SCAN_YIELD_TO_STREAMS" => Some(OsString::from("false")),
        "ROOT_MISSING_GRACE_SEC" => Some(OsString::from("60")),
        _ => None,
    })
    .unwrap()
    .0
}

fn write_srt(path: &Path) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, b"1\n00:00:00,000 --> 00:00:01,000\nHello\n").unwrap();
}

fn write_ass(path: &Path) {
    std::fs::write(
        path,
        b"[Script Info]\nScriptType: v4.00+\nPlayResX: 160\nPlayResY: 120\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,16,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Hello ASS\n",
    )
    .unwrap();
}

fn make_mkv(path: &Path) {
    let inputs = tempfile::tempdir().unwrap();
    let srt = inputs.path().join("input.srt");
    let ass = inputs.path().join("input.ass");
    write_srt(&srt);
    write_ass(&ass);
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=160x120:rate=10",
            "-i",
        ])
        .arg(&srt)
        .arg("-i")
        .arg(&ass)
        .args([
            "-map",
            "0:v",
            "-map",
            "1:s",
            "-map",
            "2:s",
            "-c:v",
            "mpeg4",
            "-c:s:0",
            "srt",
            "-c:s:1",
            "ass",
            "-metadata:s:s:0",
            "language=eng",
            "-metadata:s:s:0",
            "title=English",
            "-metadata:s:s:1",
            "language=rus",
            "-metadata:s:s:1",
            "title=forced",
            "-disposition:s:1",
            "forced",
            "-t",
            "1",
        ])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}

fn make_mp4(path: &Path) {
    let inputs = tempfile::tempdir().unwrap();
    let srt = inputs.path().join("input.srt");
    write_srt(&srt);
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=160x120:rate=10",
            "-i",
        ])
        .arg(&srt)
        .args([
            "-map",
            "0:v",
            "-map",
            "1:s",
            "-c:v",
            "mpeg4",
            "-c:s",
            "mov_text",
            "-metadata:s:s:0",
            "language=eng",
            "-metadata:s:s:0",
            "title=English",
            "-t",
            "1",
        ])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}

fn make_video(path: &Path) {
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=160x120:rate=10",
            "-c:v",
            "mpeg4",
            "-t",
            "1",
        ])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}

fn assert_temp_empty(path: &Path) {
    assert_eq!(std::fs::read_dir(path).unwrap().count(), 0);
}

fn make_large_mkv(path: &Path) {
    let inputs = tempfile::tempdir().unwrap();
    let ass = inputs.path().join("input.ass");
    write_ass(&ass);
    let mut raw = std::fs::read(&ass).unwrap();
    raw.extend_from_slice(b"Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,");
    raw.resize(raw.len() + 7 * 1024 * 1024, b'x');
    raw.extend_from_slice(b"\n");
    std::fs::write(&ass, raw).unwrap();
    let status = std::process::Command::new("/usr/bin/ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=160x120:rate=10",
            "-i",
        ])
        .arg(&ass)
        .args([
            "-map", "0:v", "-map", "1:s", "-c:v", "mpeg4", "-c:s", "copy", "-t", "1",
        ])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}

fn make_twelve_track_mkv(path: &Path) {
    let inputs = tempfile::tempdir().unwrap();
    let mut subtitle_inputs = Vec::new();
    for index in 0..12 {
        let ass = inputs.path().join(format!("input{index}.ass"));
        write_ass(&ass);
        if index == 0 {
            let mut raw = std::fs::read(&ass).unwrap();
            raw.extend_from_slice(b"Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,");
            raw.resize(raw.len() + 1536 * 1024, b'x');
            raw.extend_from_slice(b"\n");
            std::fs::write(&ass, raw).unwrap();
        }
        subtitle_inputs.push(ass);
    }
    let mut command = std::process::Command::new("ffmpeg");
    command.args([
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc=duration=1:size=160x120:rate=10",
    ]);
    for input in &subtitle_inputs {
        command.arg("-i").arg(input);
    }
    command.args(["-map", "0:v"]);
    for index in 1..=12 {
        command.arg("-map").arg(format!("{index}:s"));
    }
    let status = command
        .args(["-c:v", "mpeg4", "-c:s", "copy", "-t", "1"])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}

const FFMPEG_LIMIT_BYTES: u64 = 6 * 1024 * 1024;
const FFMPEG_HARD_LIMIT_BYTES: u64 = FFMPEG_LIMIT_BYTES + 1024 * 1024;

fn temp_folders(path: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(path)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("vkd_sub_"))
        })
        .collect()
}

fn make_limited_mkv(path: &Path) {
    let inputs = tempfile::tempdir().unwrap();
    let large = inputs.path().join("large.srt");
    let small = inputs.path().join("small.srt");
    let mut raw = Vec::new();
    for index in 0..900 {
        raw.extend_from_slice(
            format!("{}\n00:00:00,{index:03} --> 00:00:01,000\n", index + 1).as_bytes(),
        );
        raw.resize(raw.len() + 10_000, b'x');
        raw.extend_from_slice(b"\n\n");
    }
    assert!(raw.len() as u64 > FFMPEG_HARD_LIMIT_BYTES);
    std::fs::write(&large, raw).unwrap();
    write_srt(&small);
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=160x120:rate=10",
            "-i",
        ])
        .arg(&large)
        .arg("-i")
        .arg(&small)
        .args([
            "-map",
            "0:v",
            "-map",
            "1:s",
            "-map",
            "2:s",
            "-c:v",
            "mpeg4",
            "-c:s:0",
            "srt",
            "-c:s:1",
            "srt",
            "-metadata:s:s:0",
            "title=large",
            "-metadata:s:s:1",
            "title=small",
            "-t",
            "1",
        ])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}

fn assert_ffmpeg_writes_past_limit(path: &Path) {
    let output_dir = tempfile::tempdir().unwrap();
    let output = output_dir.path().join("out.ass");
    let result = std::process::Command::new("/usr/bin/ffmpeg")
        .args([
            "-y",
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-i",
        ])
        .arg(path)
        .args(["-map", "0:s:0", "-c:s", "copy", "-fs", "6291456"])
        .arg(&output)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(output.metadata().unwrap().len() > 6 * 1024 * 1024);
}

fn sample_track() -> SubTrack {
    SubTrack {
        ext: ".srt".to_owned(),
        lang: "en".to_owned(),
        title: "English \u{1f600}".to_owned(),
        forced: false,
        default: true,
        source: "external",
        data: b"Hello".to_vec(),
    }
}

#[derive(Default)]
struct CollectWriter {
    bytes: Vec<u8>,
    calls: usize,
    max: usize,
}

impl std::io::Write for CollectWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.calls += 1;
        self.max = self.max.max(buffer.len());
        self.bytes.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn language_vectors_pass() {
    let cases: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("vectors/lang.json")).unwrap();
    for case in cases {
        let input = &case["in"];
        let label = input["label"].as_str().unwrap_or("");
        let fallback = input["fallback_lang"].as_str().unwrap_or("");
        let expected = case["out"].as_array().unwrap();
        let actual = guess_lang(label, fallback);
        assert_eq!(actual.0, expected[0].as_str().unwrap());
        assert_eq!(actual.1, expected[1].as_bool().unwrap());
    }
}

#[test]
fn reply_json_matches_python_shape() {
    let reply = SubsReply {
        ok: false,
        error: Some(SubsFailure::FfmpegFailed),
        tracks: vec![sample_track()],
        partial: true,
    };
    let mut output = Vec::new();
    reply.write_json(&mut output).unwrap();
    let text = String::from_utf8(output).unwrap();
    assert_eq!(
        text,
        "{\"ok\": false, \"partial\": true, \"error\": \"ffmpeg_failed\", \"tracks\": [{\"ext\": \".srt\", \"lang\": \"en\", \"title\": \"English \\ud83d\\ude00\", \"forced\": false, \"default\": true, \"source\": \"external\", \"data_b64\": \"SGVsbG8=\"}]}\n"
    );
}

#[test]
fn embedded_mkv_and_mp4_tracks_are_extracted() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root_path = library.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    make_mkv(&root_path.join("movie.mkv"));
    make_mp4(&root_path.join("movie.mp4"));
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    let config = test_config(scratch.path());
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };

    let mkv = extract(&ctx, &root, "movie.mkv", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(mkv.ok, "{mkv:?}");
    let embedded = mkv
        .tracks
        .iter()
        .filter(|track| track.source == "embedded")
        .collect::<Vec<_>>();
    assert_eq!(embedded.len(), 2);
    assert!(embedded.iter().any(|track| track.ext == ".srt"));
    assert!(
        embedded
            .iter()
            .any(|track| track.ext == ".ass" && track.forced)
    );
    assert_temp_empty(scratch.path());

    let mp4 = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(mp4.ok, "{mp4:?}");
    let embedded = mp4
        .tracks
        .iter()
        .filter(|track| track.source == "embedded")
        .collect::<Vec<_>>();
    assert_eq!(embedded.len(), 1);
    assert_eq!(embedded[0].ext, ".srt");
    assert_eq!(embedded[0].lang, "en");
    assert_temp_empty(scratch.path());
}

#[test]
fn twelve_embedded_tracks_keep_a_track_larger_than_one_mib() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root_path = library.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    make_twelve_track_mkv(&root_path.join("movie.mkv"));
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    let config = test_config(scratch.path());
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };

    let reply = extract(&ctx, &root, "movie.mkv", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(reply.ok, "{reply:?}");
    let embedded = reply
        .tracks
        .iter()
        .filter(|track| track.source == "embedded")
        .collect::<Vec<_>>();
    assert_eq!(embedded.len(), 12);
    assert!(embedded.iter().any(|track| track.data.len() > 1024 * 1024));
    assert_temp_empty(scratch.path());
}

#[test]
fn only_the_track_reaching_the_output_limit_is_dropped() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root_path = library.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    make_limited_mkv(&root_path.join("movie.mkv"));
    let kept = library.path().join("kept.srt");
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    let config = test_config(scratch.path());
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };

    let done = AtomicBool::new(false);
    let reply = std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                for folder in temp_folders(scratch.path()) {
                    if std::fs::hard_link(folder.join("s0.srt"), &kept).is_ok() {
                        return;
                    }
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let reply = extract(&ctx, &root, "movie.mkv", 65_536);
        done.store(true, Ordering::Relaxed);
        reply
    })
    .unwrap();
    assert!(reply.ok, "{reply:?}");
    assert!(!reply.partial);
    let size = std::fs::metadata(&kept).unwrap().len();
    assert!(
        (FFMPEG_LIMIT_BYTES / 2..=FFMPEG_HARD_LIMIT_BYTES).contains(&size),
        "ffmpeg wrote {size} bytes"
    );
    let embedded = reply
        .tracks
        .iter()
        .filter(|track| track.source == "embedded")
        .collect::<Vec<_>>();
    assert_eq!(embedded.len(), 1);
    assert_eq!(embedded[0].title, "small");
    assert!(failures.is_empty());

    let second = extract(&ctx, &root, "movie.mkv", 65_536).unwrap();
    assert!(second.ok, "{second:?}");
    assert!(!second.partial);
    assert!(
        second
            .tracks
            .iter()
            .any(|track| { track.source == "embedded" && track.title == "small" })
    );
    assert!(failures.is_empty());
    assert_temp_empty(scratch.path());
}

#[test]
fn sidecar_rules_and_ffprobe_failure() {
    let library = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root_path = library.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    std::fs::write(root_path.join("movie.mkv"), b"not media").unwrap();
    std::fs::write(root_path.join("other.mkv"), b"not media").unwrap();
    write_srt(&root_path.join("movie.en.srt"));
    write_srt(&root_path.join("other.ru.srt"));
    write_srt(&root_path.join("movie.excluded.srt"));
    write_srt(&root_path.join("Subs/movie.uk.vtt"));
    write_srt(&root_path.join("Subs/other.de.srt"));
    std::fs::write(root_path.join("movie.big.srt"), vec![b'x'; 70_000]).unwrap();
    let outside_file = outside.path().join("movie.fr.srt");
    write_srt(&outside_file);
    std::os::unix::fs::symlink(&outside_file, root_path.join("movie.fr.srt")).unwrap();
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    let config = test_config(scratch.path());
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let is_excluded = |rel: &str, _: bool| rel == "movie.excluded.srt";
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };

    let first = extract(&ctx, &root, "movie.mkv", 65_536).unwrap();
    assert!(!first.ok);
    assert_eq!(first.error.map(SubsFailure::as_str), Some("ffprobe_failed"));
    let titles = first
        .tracks
        .iter()
        .map(|track| track.title.as_str())
        .collect::<Vec<_>>();
    assert!(titles.contains(&"en"));
    assert!(titles.contains(&"uk"));
    assert!(!titles.contains(&"ru"));
    assert!(!titles.contains(&"de"));
    assert!(!titles.contains(&"excluded"));
    assert!(!titles.contains(&"big"));
    assert!(!titles.contains(&"fr"));
    assert_temp_empty(scratch.path());

    let second = extract(&ctx, &root, "movie.mkv", 65_536).unwrap();
    assert_eq!(
        second.error.map(SubsFailure::as_str),
        Some("ffprobe_failed")
    );
    assert_eq!(second.tracks, first.tracks);
    assert_eq!(failures.len(), 1);
    assert_temp_empty(scratch.path());
}

#[test]
fn successful_reply_bytes_stay_unchanged() {
    let reply = SubsReply {
        ok: true,
        error: None,
        tracks: vec![sample_track()],
        partial: false,
    };
    let mut output = Vec::new();
    reply.write_json(&mut output).unwrap();
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "{\"ok\": true, \"tracks\": [{\"ext\": \".srt\", \"lang\": \"en\", \"title\": \"English \\ud83d\\ude00\", \"forced\": false, \"default\": true, \"source\": \"external\", \"data_b64\": \"SGVsbG8=\"}]}\n"
    );
}

#[test]
fn stderr_cap_preserves_the_last_line() {
    let text = format!("discarded\n{}\nfinal error\n", "x".repeat(500));
    let capped = cap_stderr(&text);
    assert_eq!(capped.len(), 300);
    assert!(capped.ends_with("final error\n"));
    assert!(!capped.contains("discarded"));
}

#[test]
fn empty_sidecar_does_not_make_reply_partial() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root_path = library.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    make_video(&root_path.join("movie.mp4"));
    std::fs::write(root_path.join("movie.en.srt"), b"").unwrap();
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    let config = test_config(scratch.path());
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };

    let reply = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(reply.ok, "{reply:?}");
    assert!(!reply.partial);
    assert!(reply.tracks.is_empty());
    let mut output = Vec::new();
    reply.write_json(&mut output).unwrap();
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "{\"ok\": true, \"tracks\": []}\n"
    );
}

#[test]
fn refusals_omit_partial_and_tracks() {
    for failure in [SubsFailure::NotAllowed, SubsFailure::NotFound] {
        let error = failure.as_str();
        let reply = SubsReply {
            ok: false,
            error: Some(failure),
            tracks: vec![sample_track()],
            partial: true,
        };
        let mut output = Vec::new();
        reply.write_json(&mut output).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            format!("{{\"ok\": false, \"error\": \"{error}\"}}\n")
        );
    }
}

#[test]
fn json_writer_coalesces_runs_and_chunks_base64() {
    let plain = SubsReply {
        ok: true,
        error: None,
        tracks: vec![SubTrack {
            title: "x".repeat(100),
            ..sample_track()
        }],
        partial: false,
    };
    let mut plain_output = CollectWriter::default();
    plain.write_json(&mut plain_output).unwrap();
    assert!(plain_output.max >= 100);

    let raw = vec![b'x'; 20_000];
    let mut expected_data = vec![0u8; raw.len().div_ceil(3) * 4];
    let written = base64::engine::general_purpose::STANDARD
        .encode_slice(&raw, &mut expected_data)
        .unwrap();
    expected_data.truncate(written);
    let large = SubsReply {
        ok: true,
        error: None,
        tracks: vec![SubTrack {
            data: raw,
            ..sample_track()
        }],
        partial: false,
    };
    let mut expected = Vec::new();
    large.write_json(&mut expected).unwrap();
    let mut actual = CollectWriter::default();
    large.write_json(&mut actual).unwrap();
    assert_eq!(actual.bytes, expected);
    assert!(
        actual
            .bytes
            .windows(expected_data.len())
            .any(|window| window == expected_data.as_slice())
    );
    assert!(actual.max <= 4 * 1024);
    assert!(actual.calls > 4);
}

#[test]
fn all_small_sidecars_are_returned() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root_path = library.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    make_video(&root_path.join("movie.mp4"));
    for index in 0..40 {
        std::fs::write(root_path.join(format!("sidecar{index}.srt")), b"x").unwrap();
    }
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    let config = test_config(scratch.path());
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };

    let reply = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(reply.ok, "{reply:?}");
    assert!(!reply.partial);
    assert_eq!(reply.tracks.len(), 40);
    assert_temp_empty(scratch.path());
}

#[test]
fn directory_listing_has_no_entry_limit() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root_path = library.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    make_video(&root_path.join("Film.mp4"));
    std::fs::write(root_path.join("Other.mkv"), b"x").unwrap();
    for index in 0..3_000 {
        std::fs::write(root_path.join(format!("filler{index}.txt")), b"x").unwrap();
        std::fs::write(root_path.join(format!("Other.{index}.srt")), b"x").unwrap();
    }
    write_srt(&root_path.join("Film.ru.srt"));
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    let config = test_config(scratch.path());
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let irrelevant_calls = AtomicUsize::new(0);
    let subtitle_calls = AtomicUsize::new(0);
    let is_excluded = |rel: &str, _: bool| {
        if rel.ends_with(".srt") {
            subtitle_calls.fetch_add(1, Ordering::Relaxed);
        }
        if rel.ends_with(".txt") {
            irrelevant_calls.fetch_add(1, Ordering::Relaxed);
        }
        false
    };
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };

    let reply = extract(&ctx, &root, "Film.mp4", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(reply.ok, "{reply:?}");
    assert_eq!(irrelevant_calls.load(Ordering::Relaxed), 0);
    assert_eq!(subtitle_calls.load(Ordering::Relaxed), 1);
    assert!(
        reply.tracks.iter().any(|track| {
            track.source == "external" && track.title == "ru" && track.lang == "ru"
        })
    );
    assert_temp_empty(scratch.path());
}

#[test]
fn a_stop_ends_the_checks_of_a_long_folder() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    std::fs::write(library.path().join("Film.mkv"), b"not media").unwrap();
    for index in 0..300 {
        std::fs::write(library.path().join(format!("Film.{index}.srt")), b"x").unwrap();
    }
    let root = MediaRoot::open(Kind::Movies, library.path()).unwrap();
    let config = test_config(scratch.path());
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let checks = AtomicUsize::new(0);
    let is_excluded = |rel: &str, _: bool| {
        if rel.ends_with(".srt") {
            checks.fetch_add(1, Ordering::Relaxed);
            stop.request();
        }
        false
    };
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };
    let result = extract(&ctx, &root, "Film.mkv", MAX_SUB_TRACK_BYTES);
    assert!(matches!(result, Err(SubsError::Stopped)), "{result:?}");
    assert_eq!(checks.load(Ordering::Relaxed), 1);
}

#[test]
fn a_subtitle_name_with_a_backslash_is_refused_also_as_a_link() {
    keep_warnings();
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    std::fs::write(library.path().join("slash-film.mkv"), b"not media").unwrap();
    std::fs::write(library.path().join("real.srt"), b"text").unwrap();
    std::fs::write(library.path().join("slash-film.a\\b.srt"), b"text").unwrap();
    std::os::unix::fs::symlink("real.srt", library.path().join("slash-film.c\\d.srt")).unwrap();
    std::fs::write(library.path().join("other.mkv"), b"not media").unwrap();
    let root = MediaRoot::open(Kind::Movies, library.path()).unwrap();
    let config = test_config(scratch.path());
    let failures = FailureMemory::new();
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| false,
        failures: &failures,
        is_excluded: &|_, _| false,
    };
    let reply = extract(&ctx, &root, "slash-film.mkv", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(reply.tracks.is_empty(), "{reply:?}");
    assert_eq!(warnings_with("refused sidecar slash-film").len(), 2);
}

#[test]
fn the_owner_check_covers_every_name_and_every_target_of_a_link() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let link = |target: &str, name: &str| {
        std::os::unix::fs::symlink(target, library.path().join(name)).unwrap();
    };
    for path in [
        "Film/film.mkv",
        "Film/other.mkv",
        "Film/notes.txt",
        "Film/film.en.srt",
        "Film/Subs/film.fr.srt",
        "pool/linked.srt",
        "pool/a\\b.srt",
        "store/film.it.srt",
    ] {
        let path = library.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"text").unwrap();
    }
    link("../pool/linked.srt", "Film/film.ru.srt");
    link("../pool/a\\b.srt", "Film/film.sl.srt");
    link("../store", "Film/Sub");
    link("Film/film.mkv", "alias.mkv");
    link("Film/notes.txt", "text.mkv");
    let root = MediaRoot::open(Kind::Movies, library.path()).unwrap();
    let config = test_config(scratch.path());
    let request = |film: &str, hidden: &str| {
        let ctx = SubsCtx {
            config: &config,
            is_stopped: &|| false,
            failures: &FailureMemory::new(),
            is_excluded: &|rel, _| rel == hidden,
        };
        let reply = extract(&ctx, &root, film, MAX_SUB_TRACK_BYTES).unwrap();
        let mut titles: Vec<_> = reply.tracks.into_iter().map(|track| track.title).collect();
        titles.sort();
        (reply.error, titles)
    };
    for (hidden, titles) in [
        ("nothing", &["en", "fr", "it", "ru"][..]),
        ("Film/film.en.srt", &["fr", "it", "ru"]),
        ("Film/film.ru.srt", &["en", "fr", "it"]),
        ("pool/linked.srt", &["en", "fr", "it"]),
        ("Film/Subs", &["en", "it", "ru"]),
        ("Film/Subs/film.fr.srt", &["en", "it", "ru"]),
        ("Film/Sub", &["en", "fr", "ru"]),
        ("store", &["en", "fr", "ru"]),
        ("Film/Sub/film.it.srt", &["en", "fr", "ru"]),
        ("store/film.it.srt", &["en", "fr", "ru"]),
        ("Film", &[]),
    ] {
        let (error, found) = request("alias.mkv", hidden);
        assert_eq!(error, Some(SubsFailure::FfprobeFailed), "{hidden}");
        assert_eq!(found, titles, "{hidden}");
    }
    for (film, hidden) in [
        ("alias.mkv", "alias.mkv"),
        ("alias.mkv", "Film/film.mkv"),
        ("text.mkv", "nothing"),
    ] {
        let refused = (Some(SubsFailure::NotAllowed), Vec::new());
        assert_eq!(request(film, hidden), refused, "{film}, {hidden}");
    }
}

#[test]
fn a_subtitle_that_is_not_utf8_is_sent_as_it_is() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let cp1251 = b"1\n00:00:00,000 --> 00:00:01,000\n\xcf\xf0\xe8\xe2\xe5\xf2\n";
    std::fs::write(library.path().join("film.mkv"), b"not media").unwrap();
    std::fs::write(library.path().join("film.ru.srt"), cp1251).unwrap();
    let root = MediaRoot::open(Kind::Movies, library.path()).unwrap();
    let ctx = SubsCtx {
        config: &test_config(scratch.path()),
        is_stopped: &|| false,
        failures: &FailureMemory::new(),
        is_excluded: &|_, _| false,
    };
    let reply = extract(&ctx, &root, "film.mkv", MAX_SUB_TRACK_BYTES).unwrap();
    assert_eq!(reply.tracks.len(), 1);
    assert_eq!(reply.tracks[0].data, cp1251);
}

#[test]
fn a_broken_subtitle_link_is_logged_only_for_its_own_film() {
    keep_warnings();
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    for film in ["own-film", "foreign-film"] {
        std::fs::write(library.path().join(format!("{film}.mkv")), b"not media").unwrap();
        for name in [format!("{film}.srt"), format!("{film}.a\\b.srt")] {
            std::os::unix::fs::symlink("missing.srt", library.path().join(name)).unwrap();
        }
    }
    let root = MediaRoot::open(Kind::Movies, library.path()).unwrap();
    let config = test_config(scratch.path());
    let failures = FailureMemory::new();
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| false,
        failures: &failures,
        is_excluded: &|_, _| false,
    };
    let reply = extract(&ctx, &root, "own-film.mkv", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(reply.tracks.is_empty(), "{reply:?}");
    assert_eq!(warnings_with("refused sidecar own-film").len(), 2);
    assert_eq!(warnings_with("foreign-film"), Vec::<String>::new());
}

#[test]
fn a_huge_folder_is_cut_with_one_warning() {
    keep_warnings();
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root_path = library.path().join("root");
    let folder = root_path.join("huge-folder");
    std::fs::create_dir_all(&folder).unwrap();
    make_video(&folder.join("Film.mp4"));
    for index in 0..50_010 {
        std::fs::File::create(folder.join(format!("Other.{index}.srt"))).unwrap();
    }
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    let config = test_config(scratch.path());
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let subtitle_calls = AtomicUsize::new(0);
    let is_excluded = |rel: &str, _: bool| {
        if rel.ends_with(".srt") {
            subtitle_calls.fetch_add(1, Ordering::Relaxed);
        }
        false
    };
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };

    let reply = extract(&ctx, &root, "huge-folder/Film.mp4", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(reply.ok, "{reply:?}");
    let calls = subtitle_calls.load(Ordering::Relaxed);
    assert!((49_999..=50_000).contains(&calls), "{calls} entries kept");
    assert_eq!(warnings_with("huge-folder").len(), 1);

    let looks = AtomicUsize::new(0);
    let stopping = SubsCtx {
        is_stopped: &|| looks.fetch_add(1, Ordering::Relaxed) >= 5,
        ..ctx
    };
    let result = extract(
        &stopping,
        &root,
        "huge-folder/Film.mp4",
        MAX_SUB_TRACK_BYTES,
    );
    assert!(matches!(result, Err(SubsError::Stopped)), "{result:?}");
    assert_eq!(warnings_with("huge-folder").len(), 1);
}

#[test]
fn a_reply_holds_at_most_256_tracks_and_stays_a_plain_success() {
    keep_warnings();
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root_path = library.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    make_mkv(&root_path.join("many-tracks.mkv"));
    for index in 0..300 {
        std::fs::write(root_path.join(format!("sidecar{index}.srt")), b"x").unwrap();
    }
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    let config = test_config(scratch.path());
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };

    let reply = extract(&ctx, &root, "many-tracks.mkv", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(reply.ok, "{reply:?}");
    assert_eq!(reply.tracks.len(), 256);
    let mut output = Vec::new();
    reply.write_json(&mut output).unwrap();
    assert!(output.starts_with(b"{\"ok\": true, \"tracks\": [{"));
    assert_eq!(
        warnings_with("many-tracks.mkv"),
        ["46 subtitle tracks left out for many-tracks.mkv"]
    );
}

#[test]
fn a_second_extraction_waits_until_the_temp_folder_is_gone() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root_path = library.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    make_mp4(&root_path.join("movie.mp4"));
    let slow_ffmpeg = library.path().join("slow-ffmpeg");
    std::fs::write(&slow_ffmpeg, b"#!/bin/sh\nexec sleep 1\n").unwrap();
    std::fs::set_permissions(
        &slow_ffmpeg,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let mut config = test_config(scratch.path());
    config.ffmpeg_path = slow_ffmpeg;
    config.landlock = LandlockMode::Off;
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    let running = AtomicUsize::new(2);
    let most = std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                let stop = Stop::new();
                let failures = FailureMemory::new();
                let is_excluded = |_: &str, _: bool| false;
                let ctx = SubsCtx {
                    config: &config,
                    is_stopped: &|| stop.is_set(),
                    failures: &failures,
                    is_excluded: &is_excluded,
                };
                let reply = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES);
                running.fetch_sub(1, Ordering::Relaxed);
                assert!(reply.unwrap().ok);
            });
        }
        let mut most = 0;
        while running.load(Ordering::Relaxed) > 0 {
            most = most.max(temp_folders(scratch.path()).len());
            std::thread::sleep(Duration::from_millis(5));
        }
        most
    });
    assert_eq!(most, 1);
    assert_temp_empty(scratch.path());
}

#[test]
fn a_request_that_waits_too_long_for_the_slot_is_busy_and_not_cached() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    make_mp4(&library.path().join("movie.mp4"));
    write_srt(&library.path().join("movie.en.srt"));
    let root = MediaRoot::open(Kind::Movies, library.path()).unwrap();
    let mut config = test_config(scratch.path());
    config.transfer_semaphore_timeout = Duration::from_millis(300);
    let patient = test_config(scratch.path());
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let is_stopped = || stop.is_set();
    let ctx = |config| SubsCtx {
        config,
        is_stopped: &is_stopped,
        failures: &failures,
        is_excluded: &is_excluded,
    };
    let held = media_slot(&|| stop.is_set(), None).unwrap();
    let started = Instant::now();
    let reply = extract(&ctx(&config), &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(started.elapsed() >= config.transfer_semaphore_timeout);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(
        (reply.ok, reply.error.map(SubsFailure::as_str)),
        (false, Some("busy"))
    );
    assert!(reply.partial);
    assert_eq!(reply.tracks.len(), 1);
    assert_eq!(reply.tracks[0].source, "external");
    let mut json = Vec::new();
    reply.write_json(&mut json).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
    assert_eq!(json["error"], "busy");
    assert_eq!(json["partial"], true);
    assert_eq!(json["tracks"][0]["lang"], "en");
    drop(held);
    let reply = extract(&ctx(&patient), &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(reply.ok, "{:?}", reply.error);
}

#[test]
fn a_film_that_timed_out_rests_for_ten_times_its_cost_unless_it_changed() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let film = library.path().join("movie.mp4");
    make_mp4(&film);
    let slow_ffmpeg = scratch.path().join("slow-ffmpeg");
    std::fs::write(&slow_ffmpeg, b"#!/bin/sh\nexec sleep 20\n").unwrap();
    std::fs::set_permissions(
        &slow_ffmpeg,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let root = MediaRoot::open(Kind::Movies, library.path()).unwrap();
    let mut config = test_config(scratch.path());
    config.ffmpeg_path = slow_ffmpeg;
    config.landlock = LandlockMode::Off;
    config.sub_timeout_max = Duration::from_secs(1);
    config.sub_fail_retry = Duration::ZERO;
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };
    let error = || {
        extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES)
            .unwrap()
            .error
            .map(SubsFailure::as_str)
    };
    assert_eq!(error(), Some("ffmpeg_timeout"));
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(error(), Some("cached_ffmpeg_timeout"));
    let changed = std::time::SystemTime::now() + Duration::from_secs(60);
    std::fs::File::options()
        .write(true)
        .open(&film)
        .unwrap()
        .set_modified(changed)
        .unwrap();
    assert_eq!(error(), Some("ffmpeg_timeout"));
}

fn write_program(path: &Path, script: &str) {
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
}

#[test]
fn a_blocked_agent_ends_the_extraction_without_blaming_the_film() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    make_mp4(&library.path().join("movie.mp4"));
    let root = MediaRoot::open(Kind::Movies, library.path()).unwrap();
    let resumed = test_config(scratch.path());
    let mut config = test_config(scratch.path());
    config.landlock = LandlockMode::Off;
    config.ffmpeg_path = library.path().join("slow-ffmpeg");
    write_program(&config.ffmpeg_path, "#!/bin/sh\nexec sleep 20\n");
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let blocked_since = Mutex::new(None);
    let is_blocked = || {
        let mut since = blocked_since.lock().unwrap();
        if since.is_none() && !temp_folders(scratch.path()).is_empty() {
            *since = Some(Instant::now());
        }
        since.is_some_and(|since| since.elapsed() > Duration::from_millis(300))
    };
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &is_blocked,
        failures: &failures,
        is_excluded: &is_excluded,
    };
    let result = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES);
    assert!(matches!(result, Err(SubsError::Stopped)), "{result:?}");
    let since = blocked_since.lock().unwrap().unwrap();
    assert!(since.elapsed() < Duration::from_secs(5));
    assert_temp_empty(scratch.path());
    let ctx = SubsCtx {
        config: &resumed,
        is_stopped: &|| false,
        failures: &failures,
        is_excluded: &is_excluded,
    };
    let reply = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(reply.ok, "{:?}", reply.error);
}

#[test]
fn a_sandbox_that_cannot_be_set_up_is_not_the_fault_of_the_film() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    make_mp4(&library.path().join("movie.mp4"));
    let root = MediaRoot::open(Kind::Movies, library.path()).unwrap();
    let mut config = test_config(scratch.path());
    config.ffmpeg_path = PathBuf::from("/nonexistent-kd-ffmpeg");
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| false,
        failures: &failures,
        is_excluded: &is_excluded,
    };
    for _ in 0..2 {
        let reply = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap();
        assert_eq!(reply.error.map(SubsFailure::as_str), Some("ffmpeg_error"));
    }
}

#[test]
fn a_film_on_which_ffprobe_failed_rests() {
    keep_warnings();
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    std::fs::write(library.path().join("probed-film.mkv"), b"not media").unwrap();
    write_srt(&library.path().join("probed-film.en.srt"));
    let root = MediaRoot::open(Kind::Movies, library.path()).unwrap();
    let mut config = test_config(scratch.path());
    config.landlock = LandlockMode::Off;
    config.ffprobe_path = scratch.path().join("failing-ffprobe");
    let day = Duration::from_secs(86_400);
    for (runs, (ending, limit, retry, error)) in [
        ("exit 1", 10, day, "ffprobe_failed"),
        ("echo junk", 10, day, "ffprobe_failed"),
        ("exec head -c 2000000 /dev/zero", 10, day, "ffprobe_failed"),
        ("exec sleep 20", 1, Duration::ZERO, "ffprobe_timeout"),
    ]
    .into_iter()
    .enumerate()
    {
        write_program(&config.ffprobe_path, &format!("#!/bin/sh\n{ending}\n"));
        config.probe_timeout = Duration::from_secs(limit);
        config.sub_fail_retry = retry;
        let failures = FailureMemory::new();
        let ctx = SubsCtx {
            config: &config,
            is_stopped: &|| false,
            failures: &failures,
            is_excluded: &|_, _| false,
        };
        for _ in 0..2 {
            let reply = extract(&ctx, &root, "probed-film.mkv", MAX_SUB_TRACK_BYTES).unwrap();
            assert_eq!(
                reply.error.map(SubsFailure::as_str),
                Some(error),
                "{ending}"
            );
            assert_eq!(reply.tracks.len(), 1, "{ending}");
        }
        let logged = warnings_with("ffprobe subtitle extraction failed for probed-film.mkv");
        assert_eq!(logged.len(), runs + 1, "{ending}");
    }
}

#[test]
fn a_timeout_of_ffprobe_lets_a_film_rest_only_for_ten_times_its_cost() {
    keep_warnings();
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    std::fs::write(library.path().join("sleepy-film.mkv"), b"not media").unwrap();
    let root = MediaRoot::open(Kind::Movies, library.path()).unwrap();
    let mut config = test_config(scratch.path());
    config.landlock = LandlockMode::Off;
    config.ffprobe_path = scratch.path().join("sleepy-ffprobe");
    config.probe_timeout = Duration::from_millis(200);
    config.sub_fail_retry = Duration::from_secs(86_400);
    write_program(&config.ffprobe_path, "#!/bin/sh\nexec sleep 20\n");
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| false,
        failures: &FailureMemory::new(),
        is_excluded: &|_, _| false,
    };
    let runs_after_a_request = || {
        let reply = extract(&ctx, &root, "sleepy-film.mkv", MAX_SUB_TRACK_BYTES).unwrap();
        assert_eq!(reply.error, Some(SubsFailure::FfprobeTimeout));
        warnings_with("ffprobe subtitle extraction failed for sleepy-film.mkv").len()
    };
    assert_eq!(runs_after_a_request(), 1);
    let failed = Instant::now();
    while runs_after_a_request() == 1 {
        assert!(failed.elapsed() < Duration::from_secs(60), "no new try");
        std::thread::sleep(Duration::from_millis(50));
    }
    let rest = failed.elapsed();
    assert!(rest >= Duration::from_secs(2), "{rest:?}");
}

#[test]
fn an_ffprobe_that_did_not_start_or_was_stopped_is_not_the_fault_of_the_film() {
    keep_warnings();
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    std::fs::write(library.path().join("unprobed-film.mkv"), b"not media").unwrap();
    let root = MediaRoot::open(Kind::Movies, library.path()).unwrap();
    let mut config = test_config(scratch.path());
    config.landlock = LandlockMode::Off;
    let failures = FailureMemory::new();
    for (path, cause) in [
        ("/nonexistent-kd-ffprobe", "No such file"),
        ("/a\0path", "os error 5"),
    ] {
        config.ffprobe_path = PathBuf::from(path);
        let ctx = SubsCtx {
            config: &config,
            is_stopped: &|| false,
            failures: &failures,
            is_excluded: &|_, _| false,
        };
        let reply = extract(&ctx, &root, "unprobed-film.mkv", MAX_SUB_TRACK_BYTES).unwrap();
        assert_eq!(reply.error.map(SubsFailure::as_str), Some("ffprobe_failed"));
        assert!(failures.is_empty(), "{path}");
        let logged = warnings_with("ffprobe subtitle extraction failed for unprobed-film.mkv");
        assert!(logged.last().unwrap().contains(cause), "{logged:?}");
    }

    let gate = scratch.path().join("gate");
    let created = std::process::Command::new("mkfifo")
        .arg(&gate)
        .status()
        .unwrap();
    assert!(created.success());
    config.ffprobe_path = scratch.path().join("slow-ffprobe");
    write_program(
        &config.ffprobe_path,
        &format!(
            "#!/bin/sh\nread -r _ < '{}'\nexec sleep 20\n",
            gate.display()
        ),
    );
    let started = AtomicBool::new(false);
    let is_stopped = || {
        let opened = std::os::unix::fs::OpenOptionsExt::custom_flags(
            std::fs::OpenOptions::new().write(true),
            rustix::fs::OFlags::NONBLOCK.bits().cast_signed(),
        )
        .open(&gate);
        started.fetch_or(opened.is_ok(), Ordering::Relaxed) || opened.is_ok()
    };
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &is_stopped,
        failures: &failures,
        is_excluded: &|_, _| false,
    };
    let result = extract(&ctx, &root, "unprobed-film.mkv", MAX_SUB_TRACK_BYTES);
    assert!(matches!(result, Err(SubsError::Stopped)), "{result:?}");
    assert!(started.load(Ordering::Relaxed));
    assert!(failures.is_empty());
}

#[test]
fn an_ffmpeg_that_ends_like_a_failed_set_up_is_still_remembered() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    make_mp4(&library.path().join("movie.mp4"));
    let root = MediaRoot::open(Kind::Movies, library.path()).unwrap();
    let mut config = test_config(scratch.path());
    config.landlock = LandlockMode::Off;
    config.ffmpeg_path = library.path().join("lying-ffmpeg");
    write_program(
        &config.ffmpeg_path,
        "#!/bin/sh\necho 'sandbox-exec: a lie' >&2\nexit 125\n",
    );
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| false,
        failures: &failures,
        is_excluded: &is_excluded,
    };
    for error in ["ffmpeg_failed", "cached_ffmpeg_failed"] {
        let reply = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap();
        assert_eq!(reply.error.map(SubsFailure::as_str), Some(error));
    }
}

#[test]
fn a_film_that_gave_no_track_rests_for_ten_times_its_cost() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    make_mp4(&library.path().join("movie.mp4"));
    let root = MediaRoot::open(Kind::Movies, library.path()).unwrap();
    let mut config = test_config(scratch.path());
    config.landlock = LandlockMode::Off;
    config.sub_fail_retry = Duration::ZERO;
    config.ffmpeg_path = scratch.path().join("idle-ffmpeg");
    let runs = scratch.path().join("runs");
    std::fs::write(&runs, "").unwrap();
    write_program(
        &config.ffmpeg_path,
        &format!(
            "#!/bin/sh\necho run >> '{}'\nexec sleep 1\n",
            runs.display()
        ),
    );
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| false,
        failures: &FailureMemory::new(),
        is_excluded: &|_, _| false,
    };
    for _ in 0..2 {
        let reply = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap();
        assert!(reply.ok && reply.tracks.is_empty(), "{reply:?}");
    }
    assert_eq!(std::fs::read_to_string(&runs).unwrap(), "run\n");
}

#[test]
fn a_film_that_gave_no_track_rests_like_a_failed_one() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    make_mp4(&library.path().join("movie.mp4"));
    write_srt(&library.path().join("movie.en.srt"));
    let root = MediaRoot::open(Kind::Movies, library.path()).unwrap();
    let mut config = test_config(scratch.path());
    config.landlock = LandlockMode::Off;
    // Longer than the other tests can keep the second request waiting for the slot
    config.sub_fail_retry = Duration::from_secs(1800);
    config.sub_timeout_max = Duration::from_secs(5);
    config.ffmpeg_path = library.path().join("idle-ffmpeg");
    let runs = library.path().join("runs");
    let is_excluded = |_: &str, _: bool| false;
    let empty = "for last; do :; done; : > \"$last\"";
    let short = "for last; do :; done; echo short > \"$last\"";
    for output in ["", empty, short] {
        let script = format!(
            "#!/bin/sh\necho run >> '{}'\n{output}\nread -r _ < '{}' || exit 0\n",
            runs.display(),
            library.path().join("gate").display()
        );
        write_program(&config.ffmpeg_path, &script);
        std::fs::write(&runs, "").unwrap();
        let _ = std::fs::remove_file(library.path().join("gate"));
        let created = std::process::Command::new("mkfifo")
            .arg(library.path().join("gate"))
            .status()
            .unwrap();
        assert!(created.success());
        let failures = FailureMemory::new();
        let request = || {
            let ctx = SubsCtx {
                config: &config,
                is_stopped: &|| false,
                failures: &failures,
                is_excluded: &is_excluded,
            };
            extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap()
        };
        let replies = std::thread::scope(|scope| {
            let first = scope.spawn(request);
            while std::fs::read_to_string(&runs).unwrap().is_empty() {
                assert!(!first.is_finished(), "ffmpeg did not start");
                std::thread::sleep(Duration::from_millis(5));
            }
            let waiting = scope.spawn(request);
            std::thread::sleep(Duration::from_secs(1));
            drop(
                std::fs::File::options()
                    .write(true)
                    .open(library.path().join("gate")),
            );
            [first.join().unwrap(), waiting.join().unwrap(), request()]
        });
        for reply in replies {
            assert_eq!(
                (reply.ok, reply.error.map(SubsFailure::as_str)),
                (true, None),
                "{output}"
            );
            assert_eq!(reply.tracks.len(), 1, "{output}");
            assert_eq!(reply.tracks[0].source, "external", "{output}");
        }
        assert_eq!(std::fs::read_to_string(&runs).unwrap(), "run\n", "{output}");
    }
}

#[test]
fn a_track_over_the_limit_of_one_request_is_sent_to_the_next() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let srt = scratch.path().join("long.srt");
    let line = "x".repeat(70_000);
    std::fs::write(&srt, format!("1\n00:00:00,000 --> 00:00:01,000\n{line}\n")).unwrap();
    let status = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-f", "lavfi", "-i"])
        .args(["testsrc=duration=1:size=160x120:rate=10", "-i"])
        .arg(&srt)
        .args(["-map", "0:v", "-map", "1:s", "-c:v", "mpeg4", "-c:s", "srt"])
        .arg(library.path().join("movie.mkv"))
        .status()
        .unwrap();
    assert!(status.success());
    let root = MediaRoot::open(Kind::Movies, library.path()).unwrap();
    let config = test_config(scratch.path());
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| false,
        failures: &failures,
        is_excluded: &is_excluded,
    };
    let limited = extract(&ctx, &root, "movie.mkv", 65_536).unwrap();
    assert!(limited.ok && limited.tracks.is_empty(), "{limited:?}");
    let reply = extract(&ctx, &root, "movie.mkv", 0).unwrap();
    assert!(reply.ok, "{:?}", reply.error);
    assert_eq!(reply.tracks.len(), 1);
    assert!(reply.tracks[0].data.len() > 70_000);
}

#[test]
fn ffmpeg_may_open_files_for_its_outputs_only() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    make_mkv(&library.path().join("movie.mkv"));
    let root = MediaRoot::open(Kind::Movies, library.path()).unwrap();
    let mut config = test_config(scratch.path());
    config.landlock = LandlockMode::Off;
    config.ffmpeg_path = library.path().join("listing-ffmpeg");
    let list = library.path().join("args");
    let script = format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", list.display());
    write_program(&config.ffmpeg_path, &script);
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| false,
        failures: &failures,
        is_excluded: &is_excluded,
    };
    extract(&ctx, &root, "movie.mkv", MAX_SUB_TRACK_BYTES).unwrap();
    let args = std::fs::read_to_string(list).unwrap();
    let args = args.lines().collect::<Vec<_>>();
    let input = args.iter().position(|arg| *arg == "-i").unwrap();
    let allowed = |part: &[&str]| {
        part.windows(2)
            .filter(|pair| pair[0] == "-protocol_whitelist")
            .map(|pair| pair[1].to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(allowed(&args[..input]), ["fd"]);
    let outputs = args[input + 2..]
        .split_inclusive(|arg| arg.starts_with('/'))
        .collect::<Vec<_>>();
    assert_eq!(outputs.len(), 2, "{args:?}");
    for output in outputs {
        assert_eq!(allowed(output), ["file"], "{args:?}");
    }
}

fn swap_for_link(folder: &Path, name: &str, target: &str) {
    std::fs::remove_file(folder.join(name)).unwrap();
    std::os::unix::fs::symlink(target, folder.join(name)).unwrap();
}

#[test]
fn files_swapped_after_the_owner_check_are_refused() {
    for (name, hidden) in [
        ("movie.mp4", ".hidden.mp4"),
        ("movie.en.srt", ".hidden.srt"),
    ] {
        let library = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        make_video(&library.path().join("movie.mp4"));
        make_mp4(&library.path().join(".hidden.mp4"));
        write_srt(&library.path().join("movie.en.srt"));
        write_srt(&library.path().join(".hidden.srt"));
        let root = MediaRoot::open(Kind::Movies, library.path()).unwrap();
        let config = test_config(scratch.path());
        let stop = Stop::new();
        let failures = FailureMemory::new();
        let swapped = AtomicBool::new(false);
        let is_excluded = |rel: &str, _: bool| {
            if rel == name && !swapped.swap(true, Ordering::Relaxed) {
                swap_for_link(library.path(), name, hidden);
            }
            rel.starts_with('.')
        };
        let ctx = SubsCtx {
            config: &config,
            is_stopped: &|| stop.is_set(),
            failures: &failures,
            is_excluded: &is_excluded,
        };

        let reply = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap();
        assert!(swapped.load(Ordering::Relaxed));
        if name == "movie.mp4" {
            assert_eq!(reply.error.map(SubsFailure::as_str), Some("not_allowed"));
        } else {
            assert!(reply.ok, "{reply:?}");
            assert!(reply.tracks.is_empty(), "{reply:?}");
        }
    }
}

#[test]
fn a_film_swapped_between_the_two_tools_is_refused() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let films = library.path().join("root");
    std::fs::create_dir(&films).unwrap();
    make_mp4(&films.join("movie.mp4"));
    make_mp4(&films.join(".hidden.mp4"));
    let gate = library.path().join("gate");
    let created = std::process::Command::new("mkfifo")
        .arg(&gate)
        .status()
        .unwrap();
    assert!(created.success());
    let gated_ffprobe = library.path().join("gated-ffprobe");
    std::fs::write(
        &gated_ffprobe,
        format!(
            "#!/bin/sh\nread -r _ < '{}'\necho '{{\"streams\":[{{\"index\":1,\"codec_name\":\"mov_text\"}}]}}'\n",
            gate.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(
        &gated_ffprobe,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let mut config = test_config(scratch.path());
    config.ffprobe_path = gated_ffprobe;
    config.landlock = LandlockMode::Off;
    let root = MediaRoot::open(Kind::Movies, &films).unwrap();
    for (swap, error) in [(false, None), (true, Some("ffmpeg_error"))] {
        let reply = std::thread::scope(|scope| {
            let extraction = scope.spawn(|| {
                let stop = Stop::new();
                let failures = FailureMemory::new();
                let is_excluded = |_: &str, _: bool| false;
                let ctx = SubsCtx {
                    config: &config,
                    is_stopped: &|| stop.is_set(),
                    failures: &failures,
                    is_excluded: &is_excluded,
                };
                extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap()
            });
            let mut opened = loop {
                let opened = std::os::unix::fs::OpenOptionsExt::custom_flags(
                    std::fs::OpenOptions::new().write(true),
                    rustix::fs::OFlags::NONBLOCK.bits().cast_signed(),
                )
                .open(&gate);
                if let Ok(opened) = opened {
                    break opened;
                }
                assert!(!extraction.is_finished(), "ffprobe did not start");
                std::thread::sleep(Duration::from_millis(5));
            };
            if swap {
                swap_for_link(&films, "movie.mp4", ".hidden.mp4");
            }
            std::io::Write::write_all(&mut opened, b"\n").unwrap();
            drop(opened);
            extraction.join().unwrap()
        });
        assert_eq!(reply.error.map(SubsFailure::as_str), error, "{reply:?}");
        assert_eq!(reply.tracks.len(), usize::from(!swap), "{reply:?}");
    }
    assert_temp_empty(scratch.path());
}

#[test]
fn parent_folder_is_listed_once() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root_path = library.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    make_video(&root_path.join("movie.mp4"));
    write_srt(&root_path.join("movie.en.srt"));
    write_srt(&root_path.join("movie.fr.srt"));
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    let config = test_config(scratch.path());
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let excluded_calls = AtomicUsize::new(0);
    let is_excluded = |rel: &str, _: bool| {
        if rel.ends_with(".srt") {
            excluded_calls.fetch_add(1, Ordering::Relaxed);
        }
        false
    };
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };

    let reply = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(reply.ok, "{reply:?}");
    assert_eq!(excluded_calls.load(Ordering::Relaxed), 2);
}

#[test]
fn broken_video_link_is_not_a_sibling() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root_path = library.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    make_video(&root_path.join("film.mp4"));
    write_srt(&root_path.join("english.srt"));
    std::os::unix::fs::symlink("missing.mkv", root_path.join("Old.mkv")).unwrap();
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    let config = test_config(scratch.path());
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };

    let reply = extract(&ctx, &root, "film.mp4", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(reply.ok, "{reply:?}");
    assert_eq!(reply.tracks.len(), 1);
    assert_eq!(reply.tracks[0].title, "english");
    assert_eq!(reply.tracks[0].lang, "en");
    assert_temp_empty(scratch.path());
}

#[test]
fn relative_symlinks_outside_root_are_refused_and_count_as_siblings() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root_path = library.path().join("root");
    let outside_path = library.path().join("outside");
    std::fs::create_dir(&root_path).unwrap();
    std::fs::create_dir(&outside_path).unwrap();
    make_video(&root_path.join("movie.mp4"));
    std::fs::write(outside_path.join("other.mkv"), b"media").unwrap();
    write_srt(&outside_path.join("movie.fr.srt"));
    write_srt(&root_path.join("movie.en.srt"));
    write_srt(&root_path.join("notes.en.srt"));
    std::os::unix::fs::symlink("../outside/other.mkv", root_path.join("other.mkv")).unwrap();
    std::os::unix::fs::symlink("../outside/movie.fr.srt", root_path.join("movie.fr.srt")).unwrap();
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    let config = test_config(scratch.path());
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };

    let reply = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(reply.ok, "{reply:?}");
    let titles = reply
        .tracks
        .iter()
        .map(|track| track.title.as_str())
        .collect::<Vec<_>>();
    assert_eq!(titles, vec!["en"]);
}

#[test]
fn disk_names_with_backslashes_are_skipped() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root_path = library.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    std::fs::create_dir(root_path.join("movie")).unwrap();
    make_video(&root_path.join("movie.mp4"));
    write_srt(&root_path.join("movie/evil.srt"));
    write_srt(&root_path.join("movie\\evil.srt"));
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    let config = test_config(scratch.path());
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };

    let reply = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(reply.ok, "{reply:?}");
    assert!(reply.tracks.is_empty());
}

#[test]
fn leftovers_are_swept_only_at_startup() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root_path = library.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    make_video(&root_path.join("movie.mp4"));
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    let config = test_config(scratch.path());
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };
    let stale = scratch.path().join("vkd_sub_stale");
    std::fs::create_dir(&stale).unwrap();
    std::fs::write(stale.join("leftover"), b"x").unwrap();
    sweep_leftovers(scratch.path());
    assert!(!stale.exists());

    std::fs::create_dir(&stale).unwrap();
    std::fs::write(stale.join("leftover"), b"x").unwrap();
    let reply = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(reply.ok, "{reply:?}");
    assert!(stale.exists());
    std::fs::remove_dir_all(stale).unwrap();
}

#[test]
fn ffmpeg_failure_after_output_removes_temp_folder() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root_path = library.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    let film = root_path.join("movie.mkv");
    make_large_mkv(&film);
    assert_ffmpeg_writes_past_limit(&film);
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    let config = test_config(scratch.path());
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };

    let reply = extract(&ctx, &root, "movie.mkv", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(!reply.ok, "{reply:?}");
    assert_eq!(reply.error.map(SubsFailure::as_str), Some("ffmpeg_failed"));
    assert!(reply.tracks.is_empty());
    assert_temp_empty(scratch.path());
}

#[test]
fn failed_ffmpeg_removes_temp_folder_and_is_cached() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root_path = library.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    make_mp4(&root_path.join("movie.mp4"));
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    let mut config = test_config(scratch.path());
    config.ffmpeg_path = PathBuf::from("/bin/false");
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };

    let reply = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(!reply.ok);
    assert_eq!(reply.error.map(SubsFailure::as_str), Some("ffmpeg_failed"));
    assert_temp_empty(scratch.path());
    let second = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap();
    assert_eq!(
        second.error.map(SubsFailure::as_str),
        Some("cached_ffmpeg_failed")
    );
    assert_temp_empty(scratch.path());
}

#[test]
fn temp_creation_errors_are_not_cached() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root_path = library.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    make_mp4(&root_path.join("movie.mp4"));
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    let mut config = test_config(scratch.path());
    config.tmpdir = scratch.path().join("missing-tmpdir");
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };

    let first = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap();
    assert_eq!(first.error.map(SubsFailure::as_str), Some("ffmpeg_error"));
    let second = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap();
    assert_eq!(second.error.map(SubsFailure::as_str), Some("ffmpeg_error"));
    assert!(failures.is_empty());
    assert_temp_empty(scratch.path());
}

#[test]
fn stopped_is_an_error_not_a_reply() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root_path = library.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    std::fs::write(root_path.join("movie.mkv"), b"media").unwrap();
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    let config = test_config(scratch.path());
    let stop = Stop::new();
    stop.request();
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };

    assert!(matches!(
        extract(&ctx, &root, "movie.mkv", MAX_SUB_TRACK_BYTES),
        Err(SubsError::Stopped)
    ));
}

#[test]
fn extraction_leaves_foreign_tmpdir_folder_untouched() {
    let library = tempfile::tempdir().unwrap();
    let tmpdir = std::env::temp_dir();
    let foreign = tempfile::Builder::new()
        .prefix("vkd_sub_foreign_")
        .tempdir_in(&tmpdir)
        .unwrap();
    let foreign_file = foreign.path().join("keep");
    std::fs::write(&foreign_file, b"x").unwrap();
    let root_path = library.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    make_mp4(&root_path.join("movie.mp4"));
    let config = test_config(&tmpdir);
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();

    let reply = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(reply.ok, "{reply:?}");
    assert!(foreign.path().exists());
    assert_eq!(std::fs::read(foreign_file).unwrap(), b"x");
}

#[test]
fn timeout_of_200_mb_file_is_not_below_90_seconds() {
    let scratch = tempfile::tempdir().unwrap();
    let config = test_config(scratch.path());
    assert_eq!(
        subtitle_timeout(&config, 200 * 1024 * 1024),
        Duration::from_secs(90)
    );
}

#[test]
fn single_video_sidecar_and_timeout_cleanup() {
    let library = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root_path = library.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    make_mp4(&root_path.join("movie.mp4"));
    write_srt(&root_path.join("notes.en.srt"));
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    let mut config = test_config(scratch.path());
    config.sub_timeout_max = Duration::from_nanos(1);
    let stop = Stop::new();
    let failures = FailureMemory::new();
    let is_excluded = |_: &str, _: bool| false;
    let ctx = SubsCtx {
        config: &config,
        is_stopped: &|| stop.is_set(),
        failures: &failures,
        is_excluded: &is_excluded,
    };
    let reply = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES).unwrap();
    assert!(!reply.ok);
    assert_eq!(reply.error.map(SubsFailure::as_str), Some("ffmpeg_timeout"));
    assert!(reply.tracks.iter().any(|track| {
        track.source == "external" && track.title == "notes.en" && track.lang == "en"
    }));
    assert_temp_empty(scratch.path());
}
