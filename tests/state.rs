#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::collections::HashMap;
use std::fs;

use kino_donor::catalog::state::{
    CATALOG_FILE, CatalogWriter, JOURNAL_FILE, Journal, PUBLISH_FILE, Record, StateDir,
};
use kino_donor::types::{Kind, ProbeMeta, ProbeOutcome, ProviderIds};
use serde_json::Value;

fn record(index: usize) -> Record {
    let kind = if index % 2 == 0 {
        Kind::Movies
    } else {
        Kind::Tv
    };
    let probe = if index % 3 == 0 {
        ProbeOutcome::Ok(ProbeMeta {
            br: 12.0,
            res: "1080p".to_owned(),
            w: 1920,
            h: 1080,
            dur: 12.0,
            tags: "title=Example".to_owned(),
        })
    } else {
        ProbeOutcome::Failed {
            at_unix: 1_700_000_000,
        }
    };
    Record {
        kind,
        path: format!("folder/file-{index}.mkv"),
        size: 1_000 + index as u64,
        mtime_ns: 2_000 + index as i64,
        probe,
        ids: ProviderIds {
            imdb: Some(format!("tt{index:07}")),
            tmdb: None,
            tvdb: None,
        },
    }
}

fn open_state() -> (tempfile::TempDir, StateDir) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let state = StateDir::open(&path).unwrap();
    (temp, state)
}

#[test]
fn round_trip_one_thousand_records() {
    let (_temp, state) = open_state();
    let mut writer = CatalogWriter::new(&state).unwrap();
    let mut offsets = Vec::new();
    for index in 0..1_000 {
        offsets.push(writer.push(&record(index)).unwrap());
    }
    let (index, publish) = writer.finish().unwrap();
    assert_eq!(index.len(), 1_000);
    assert_eq!(publish.items, 1_000);
    assert_eq!(
        publish.len,
        fs::metadata(state.path.join(PUBLISH_FILE)).unwrap().len()
    );
    for position in [0, 1, 499, 999] {
        assert_eq!(
            state.read_record(offsets[position]).unwrap(),
            record(position)
        );
    }

    let restarted = StateDir::open(&state.path).unwrap();
    assert_eq!(restarted.load_index().unwrap().len(), 1_000);
    assert_eq!(restarted.publish().unwrap().items, 1_000);
    assert_eq!(restarted.read_record(offsets[999]).unwrap(), record(999));
}

#[test]
fn damaged_lines_are_skipped() {
    let (_temp, state) = open_state();
    let first = serde_json::to_vec(&record(0)).unwrap();
    let second = serde_json::to_vec(&record(1)).unwrap();
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&first);
    bytes.push(b'\n');
    bytes.extend_from_slice(b"garbage in the middle\n");
    bytes.extend_from_slice(&second);
    bytes.push(b'\n');
    bytes.extend_from_slice(b"{\"kind\":\"movies\",\"path\":\"truncated");
    fs::write(state.path.join(CATALOG_FILE), bytes).unwrap();

    let index = state.load_index().unwrap();
    assert_eq!(index.len(), 2);
    assert!(index.get(Kind::Movies, "folder/file-0.mkv").is_some());
    assert!(index.get(Kind::Tv, "folder/file-1.mkv").is_some());
}

#[test]
fn restart_rebuilds_publish_after_catalog_rename() {
    let (_temp, state) = open_state();
    let mut writer = CatalogWriter::new(&state).unwrap();
    writer.push(&record(0)).unwrap();
    writer.finish().unwrap();
    let old_publish = fs::read(state.path.join(PUBLISH_FILE)).unwrap();

    let mut writer = CatalogWriter::new(&state).unwrap();
    writer.push(&record(1)).unwrap();
    let mut catalog = serde_json::to_vec(&record(1)).unwrap();
    catalog.push(b'\n');
    fs::write(state.path.join(CATALOG_FILE), catalog).unwrap();
    drop(writer);

    let restarted = StateDir::open(&state.path).unwrap();
    assert_eq!(restarted.load_index().unwrap().len(), 1);
    let publish = restarted.publish().unwrap();
    let bytes = fs::read(publish.path).unwrap();
    assert_ne!(bytes, old_publish);
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value.as_array().unwrap().len(), 1);
    assert_eq!(
        value.as_array().unwrap()[0]["rel_path"],
        "folder/file-1.mkv"
    );
}

#[test]
fn publish_has_python_shaped_values_and_order() {
    let (_temp, state) = open_state();
    let mut writer = CatalogWriter::new(&state).unwrap();
    let value = Record {
        kind: Kind::Tv,
        path: "show/episode.mkv".to_owned(),
        size: 42,
        mtime_ns: 7,
        probe: ProbeOutcome::Ok(ProbeMeta {
            br: 12.0,
            res: "1080p".to_owned(),
            w: 1920,
            h: 1080,
            dur: 12.0,
            tags: "title=Example".to_owned(),
        }),
        ids: ProviderIds {
            imdb: Some("tt1234567".to_owned()),
            tmdb: None,
            tvdb: None,
        },
    };
    writer.push(&value).unwrap();
    let (_, publish) = writer.finish().unwrap();
    let bytes = fs::read(publish.path).unwrap();
    let expected = "[{\"kind\":\"tv\",\"rel_path\":\"show/episode.mkv\",\"size\":42,\"resolution\":\"1080p\",\"width\":1920,\"height\":1080,\"duration\":12.0,\"tags_blob\":\"title=Example\",\"bitrate_mbps\":12.0,\"provider_ids\":{\"imdb\":\"tt1234567\"}}]";
    assert_eq!(String::from_utf8(bytes).unwrap(), expected);

    let mut writer = CatalogWriter::new(&state).unwrap();
    writer
        .push(&Record {
            probe: ProbeOutcome::Failed { at_unix: 99 },
            ..value
        })
        .unwrap();
    let (_, publish) = writer.finish().unwrap();
    let bytes = fs::read(publish.path).unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    let item = &value.as_array().unwrap()[0];
    assert_eq!(item["probe_failed"], true);
    assert!(item.get("bitrate_mbps").is_none());
    assert_eq!(item["duration"].as_f64(), Some(0.0));
}

#[test]
fn journal_and_dirs_survive_restart_and_clear() {
    let (_temp, state) = open_state();
    let journal = Journal::new(&state, 2).unwrap();
    for index in 0..3 {
        journal.append(&record(index)).unwrap();
    }
    let loaded = journal.load();
    assert_eq!(loaded.len(), 3);
    let value = record(1);
    let key = (value.kind, value.path.clone(), value.size, value.mtime_ns);
    assert_eq!(loaded.get(&key), Some(&value.probe));
    journal.clear().unwrap();
    assert!(journal.load().is_empty());
    assert!(!state.path.join(JOURNAL_FILE).exists());

    let entries = vec![("one".to_owned(), 10_i64), ("two".to_owned(), 20_i64)];
    state.save_dirs(&entries).unwrap();
    assert_eq!(state.load_dirs().get("one"), Some(&10));
    let map = HashMap::from([("three".to_owned(), 30_i64)]);
    state.save_dirs(&map).unwrap();
    assert_eq!(state.load_dirs(), map);
}

#[test]
fn streaming_writer_handles_one_hundred_thousand_records() {
    let (_temp, state) = open_state();
    let mut writer = CatalogWriter::new(&state).unwrap();
    for index in 0..100_000 {
        writer.push(&record(index)).unwrap();
    }
    let (index, publish) = writer.finish().unwrap();
    assert_eq!(index.len(), 100_000);
    assert_eq!(publish.items, 100_000);
}

#[cfg(unix)]
#[test]
fn unwritable_directory_is_an_error() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("locked");
    fs::create_dir(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o500)).unwrap();
    let result = StateDir::open(&path);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(result.is_err());
}

#[cfg(unix)]
#[test]
fn rename_replaces_symlinks_and_files_are_private() {
    use std::os::unix::fs::PermissionsExt;

    let (_temp, state) = open_state();
    let outside = state.path.parent().unwrap().join("outside");
    fs::write(&outside, b"keep").unwrap();
    std::os::unix::fs::symlink(&outside, state.path.join(CATALOG_FILE)).unwrap();
    let mut writer = CatalogWriter::new(&state).unwrap();
    writer.push(&record(0)).unwrap();
    writer.finish().unwrap();
    assert_eq!(fs::read(outside).unwrap(), b"keep");
    let metadata = fs::symlink_metadata(state.path.join(CATALOG_FILE)).unwrap();
    assert!(metadata.file_type().is_file());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
}
