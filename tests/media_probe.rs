#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::ffi::OsString;
use std::fs::File;

use kino_donor::config::Config;
use kino_donor::media::probe::{parse, probe};
use kino_donor::types::ProbeOutcome;

fn test_config() -> Config {
    Config::from_lookup(&|name| match name {
        "DONOR_TOKEN" => Some(OsString::from("test-token")),
        "FFPROBE_PATH" => Some(OsString::from("/usr/bin/ffprobe")),
        "PROBE_TIMEOUT_SEC" => Some(OsString::from("10")),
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
fn na_values_fail() {
    assert!(parse(br#"{"format": {"bit_rate": "N/A", "duration": "12"}}"#).is_err());
    assert!(parse(br#"{"format": {"duration": "N/A"}}"#).is_err());
    assert!(parse(b"").is_err());
    assert!(parse(b"{}").is_err());
}

#[test]
fn real_ffprobe_reports_generated_file() {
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
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("garbage.bin");
    std::fs::write(&path, b"not a media file").unwrap();
    let outcome = probe(&test_config(), File::open(&path).unwrap());
    assert!(matches!(outcome, ProbeOutcome::Failed { .. }));
}
