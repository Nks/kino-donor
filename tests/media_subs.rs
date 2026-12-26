#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use kino_donor::config::{Config, HubUrl, Secret};
use kino_donor::fsroot::MediaRoot;
use kino_donor::media::subs::{
    FailureMemory, MAX_SUB_TRACK_BYTES, SubsCtx, SubsReply, extract, guess_lang,
};
use kino_donor::shutdown::Stop;
use kino_donor::types::{Kind, SubTrack};

fn test_config(tmpdir: &Path) -> Config {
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
        tmpdir: tmpdir.to_path_buf(),
        log_format: "text".to_owned(),
        ffmpeg_path: PathBuf::from("/usr/bin/ffmpeg"),
        ffprobe_path: PathBuf::from("/usr/bin/ffprobe"),
        probe_timeout: Duration::from_secs(10),
        sub_min_read_mbytes_per_sec: 30.0,
        sub_timeout_max: Duration::from_secs(300),
        scan_yield_to_streams: false,
        root_missing_grace: Duration::from_secs(60),
        hub_ca_file: None,
        landlock: "auto".to_owned(),
        allow_root: false,
        child_memory_limit_mb: 512,
    }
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

fn assert_temp_empty(path: &Path) {
    assert_eq!(std::fs::read_dir(path).unwrap().count(), 0);
}

fn sample_track() -> SubTrack {
    SubTrack {
        ext: ".srt".to_owned(),
        lang: "en".to_owned(),
        title: "English \u{1f600}".to_owned(),
        forced: false,
        default: true,
        source: "external",
        data_b64: "SGVsbG8=".to_owned(),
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
        error: Some("ffmpeg_failed"),
        tracks: vec![sample_track()],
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
        stop: &stop,
        failures: &failures,
        is_excluded: &is_excluded,
    };

    let mkv = extract(&ctx, &root, "movie.mkv", MAX_SUB_TRACK_BYTES);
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

    let mp4 = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES);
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
fn sidecar_rules_and_cached_corrupt_failure() {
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
        stop: &stop,
        failures: &failures,
        is_excluded: &is_excluded,
    };

    let first = extract(&ctx, &root, "movie.mkv", 65_536);
    assert!(!first.ok);
    assert_eq!(first.error, Some("ffprobe_failed"));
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

    let second = extract(&ctx, &root, "movie.mkv", 65_536);
    assert_eq!(second.error, Some("cached_ffprobe_failed"));
    assert_temp_empty(scratch.path());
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
        stop: &stop,
        failures: &failures,
        is_excluded: &is_excluded,
    };
    let reply = extract(&ctx, &root, "movie.mp4", MAX_SUB_TRACK_BYTES);
    assert!(!reply.ok);
    assert_eq!(reply.error, Some("ffmpeg_timeout"));
    assert!(reply.tracks.iter().any(|track| {
        track.source == "external" && track.title == "notes.en" && track.lang == "en"
    }));
    assert_temp_empty(scratch.path());
}
