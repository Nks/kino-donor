#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use kino_donor::catalog::state::{
    CATALOG_FILE, CatalogWriter, JOURNAL_FILE, Journal, PUBLISH_FILE, PUBLISH_META_FILE, Record,
    StateDir,
};
use kino_donor::types::{Kind, ProbeMeta, ProbeOutcome, ProviderIds};
use serde_json::Value;

fn record(index: usize) -> Record {
    let kind = if index.is_multiple_of(2) {
        Kind::Movies
    } else {
        Kind::Tv
    };
    let probe = if index.is_multiple_of(3) {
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

fn short_record(path: &str) -> Record {
    Record {
        kind: Kind::Movies,
        path: path.to_owned(),
        size: 42,
        mtime_ns: 7,
        probe: ProbeOutcome::Failed { at_unix: 99 },
        ids: ProviderIds::default(),
    }
}

fn long_record(path: &str) -> Record {
    Record {
        kind: Kind::Movies,
        path: path.to_owned(),
        size: 42,
        mtime_ns: 7,
        probe: ProbeOutcome::Ok(ProbeMeta {
            br: 12.0,
            res: "1080p".to_owned(),
            w: 1920,
            h: 1080,
            dur: 12.0,
            tags: "x".repeat(400),
        }),
        ids: ProviderIds::default(),
    }
}

fn temp_files_present(path: &Path) -> bool {
    fs::read_dir(path)
        .unwrap()
        .filter_map(Result::ok)
        .any(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.starts_with('.') && name.ends_with(".tmp")
        })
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
    state.save_dirs(entries.clone()).unwrap();
    assert_eq!(state.load_dirs().get("one"), Some(&10));
    let map = HashMap::from([("three".to_owned(), 30_i64)]);
    state.save_dirs(&map).unwrap();
    assert_eq!(state.load_dirs(), map);
    state.save_dirs(map.clone()).unwrap();
    assert_eq!(state.load_dirs(), map);
    let borrowed = vec![("four", 40_i64)];
    state.save_dirs(&borrowed).unwrap();
    assert_eq!(state.load_dirs().get("four"), Some(&40));
    state.save_dirs(borrowed).unwrap();
    assert_eq!(state.load_dirs().get("four"), Some(&40));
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

#[test]
fn publish_without_catalog_is_none() {
    let (_temp, state) = open_state();
    assert_eq!(state.publish(), None);
    assert!(state.load_index().is_none());

    let mut writer = CatalogWriter::new(&state).unwrap();
    writer.push(&record(0)).unwrap();
    writer.finish().unwrap();
    assert!(state.publish().is_some());

    fs::remove_file(state.path.join(CATALOG_FILE)).unwrap();
    let restarted = StateDir::open(&state.path).unwrap();
    assert!(restarted.load_index().is_none());
    assert_eq!(restarted.publish(), None);
}

#[test]
fn publish_returns_held_publish_without_rereading_file() {
    let (_temp, state) = open_state();
    let mut writer = CatalogWriter::new(&state).unwrap();
    writer.push(&record(0)).unwrap();
    writer.finish().unwrap();

    let restarted = StateDir::open(&state.path).unwrap();
    assert_eq!(restarted.load_index().unwrap().len(), 1);
    let held = restarted.publish().unwrap();
    fs::remove_file(state.path.join(PUBLISH_FILE)).unwrap();
    assert_eq!(restarted.publish(), Some(held));
}

#[test]
fn failed_publish_rename_clears_shared_publish() {
    let (_temp, state) = open_state();
    let mut writer = CatalogWriter::new(&state).unwrap();
    writer.push(&record(0)).unwrap();
    writer.finish().unwrap();
    assert!(state.publish().is_some());

    fs::remove_file(state.path.join(PUBLISH_FILE)).unwrap();
    fs::create_dir(state.path.join(PUBLISH_FILE)).unwrap();
    let mut writer = CatalogWriter::new(&state).unwrap();
    writer.push(&record(1)).unwrap();
    assert!(writer.finish().is_err());
    assert_eq!(state.publish(), None);
}

#[test]
fn failed_meta_write_never_returns_old_publish() {
    let (_temp, state) = open_state();
    let mut writer = CatalogWriter::new(&state).unwrap();
    writer.push(&record(0)).unwrap();
    writer.finish().unwrap();
    assert!(state.publish().is_some());

    fs::remove_file(state.path.join(PUBLISH_META_FILE)).unwrap();
    fs::create_dir(state.path.join(PUBLISH_META_FILE)).unwrap();
    let mut writer = CatalogWriter::new(&state).unwrap();
    writer.push(&record(1)).unwrap();
    writer.push(&record(2)).unwrap();
    assert!(writer.finish().is_err());

    match state.publish() {
        None => {}
        Some(publish) => {
            let bytes = fs::read(publish.path).unwrap();
            assert_eq!(publish.len, bytes.len() as u64);
            let value: Value = serde_json::from_slice(&bytes).unwrap();
            let items = value.as_array().unwrap();
            assert_eq!(publish.items, items.len());
            assert!(
                items
                    .iter()
                    .any(|item| item["rel_path"] == "folder/file-2.mkv")
            );
        }
    }
}

#[test]
fn publish_loop_never_goes_backwards_during_finishes() {
    let (_temp, state) = open_state();
    let reader_state = state.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let violations = Arc::new(AtomicUsize::new(0));
    let observations = Arc::new(AtomicUsize::new(0));
    let reader_stop = Arc::clone(&stop);
    let reader_violations = Arc::clone(&violations);
    let reader_observations = Arc::clone(&observations);
    let handle = thread::spawn(move || {
        let mut last: Option<usize> = None;
        while !reader_stop.load(Ordering::Acquire) {
            reader_observations.fetch_add(1, Ordering::Relaxed);
            match reader_state.publish() {
                Some(publish) => {
                    if let Some(previous) = last
                        && publish.items < previous
                    {
                        reader_violations.fetch_add(1, Ordering::Relaxed);
                    }
                    last = Some(publish.items);
                }
                None => {
                    if last.is_some() {
                        reader_violations.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
    });
    for generation in 1..=200_usize {
        let mut writer = CatalogWriter::new(&state).unwrap();
        for index in 0..generation {
            writer.push(&record(index)).unwrap();
        }
        let (_, publish) = writer.finish().unwrap();
        assert_eq!(publish.items, generation);
    }
    stop.store(true, Ordering::Release);
    handle.join().unwrap();
    assert_eq!(violations.load(Ordering::Acquire), 0);
    assert!(observations.load(Ordering::Acquire) > 0);
    assert_eq!(state.publish().unwrap().items, 200);
}

#[test]
fn old_offset_after_swap_does_not_return_other_record() {
    let (_temp, state) = open_state();
    let mut writer = CatalogWriter::new(&state).unwrap();
    writer.push(&short_record("a.mkv")).unwrap();
    let second_offset = writer.push(&short_record("b.mkv")).unwrap();
    writer.finish().unwrap();

    let mut writer = CatalogWriter::new(&state).unwrap();
    writer.push(&short_record("c.mkv")).unwrap();
    writer.push(&short_record("d.mkv")).unwrap();
    let (index, _) = writer.finish().unwrap();

    assert_eq!(
        state.read_record(second_offset).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    let current_offset = index.get(Kind::Movies, "c.mkv").unwrap().offset;
    assert_eq!(
        state.read_record(current_offset).unwrap(),
        short_record("c.mkv")
    );
}

#[test]
fn unfinished_writer_offsets_are_refused() {
    let (_temp, state) = open_state();
    let first = short_record("a.mkv");
    let second = short_record("b.mkv");
    assert_eq!(
        serde_json::to_vec(&first).unwrap().len(),
        serde_json::to_vec(&second).unwrap().len()
    );
    let mut writer_a = CatalogWriter::new(&state).unwrap();
    let mut writer_b = CatalogWriter::new(&state).unwrap();
    writer_a.push(&first).unwrap();
    writer_a.finish().unwrap();
    let second_offset = writer_b.push(&second).unwrap();
    assert_eq!(
        state.read_record(second_offset).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
}

#[test]
fn failed_finish_keeps_previous_generation_readable() {
    let (_temp, state) = open_state();
    let previous = short_record("old.mkv");
    let failed = short_record("new.mkv");
    assert_eq!(
        serde_json::to_vec(&previous).unwrap().len(),
        serde_json::to_vec(&failed).unwrap().len()
    );
    let mut previous_writer = CatalogWriter::new(&state).unwrap();
    let previous_offset = previous_writer.push(&previous).unwrap();
    previous_writer.finish().unwrap();
    let mut failed_writer = CatalogWriter::new(&state).unwrap();
    let failed_offset = failed_writer.push(&failed).unwrap();
    fs::remove_file(state.path.join(CATALOG_FILE)).unwrap();
    fs::create_dir(state.path.join(CATALOG_FILE)).unwrap();
    assert!(failed_writer.finish().is_err());
    assert_eq!(
        state.read_record(failed_offset).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(state.read_record(previous_offset).unwrap(), previous);
}

#[test]
fn crash_between_publish_and_meta_rebuilds_on_load_index() {
    let (_temp, state) = open_state();
    let mut writer = CatalogWriter::new(&state).unwrap();
    writer.push(&record(0)).unwrap();
    writer.finish().unwrap();
    let old_meta = fs::read(state.path.join(PUBLISH_META_FILE)).unwrap();

    let mut writer = CatalogWriter::new(&state).unwrap();
    writer.push(&record(1)).unwrap();
    writer.finish().unwrap();
    fs::write(state.path.join(PUBLISH_META_FILE), old_meta).unwrap();

    let restarted = StateDir::open(&state.path).unwrap();
    assert_eq!(restarted.load_index().unwrap().len(), 1);
    let publish = restarted.publish().unwrap();
    assert_eq!(publish.items, 1);
    assert_eq!(
        publish.len,
        fs::metadata(state.path.join(PUBLISH_FILE)).unwrap().len()
    );
    let bytes = fs::read(state.path.join(PUBLISH_FILE)).unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        value.as_array().unwrap()[0]["rel_path"],
        "folder/file-1.mkv"
    );
}

#[test]
fn list_of_another_or_damaged_catalog_is_rebuilt_whatever_the_file_times_say() {
    let long_ago = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let write_back = |path: &Path, bytes: &[u8]| {
        fs::write(path, bytes).unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
    };
    for case in [
        "damaged line",
        "other catalog",
        "damaged list",
        "item count",
    ] {
        let (_temp, state) = open_state();
        let mut writer = CatalogWriter::new(&state).unwrap();
        writer.push(&record(0)).unwrap();
        writer.push(&record(1)).unwrap();
        writer.finish().unwrap();
        let catalog_path = state.path.join(CATALOG_FILE);
        let publish_path = state.path.join(PUBLISH_FILE);
        let meta_path = state.path.join(PUBLISH_META_FILE);
        let mut catalog = fs::read(&catalog_path).unwrap();
        let expected = match case {
            "damaged line" => {
                catalog[0] = b'x';
                write_back(&catalog_path, &catalog);
                vec!["folder/file-1.mkv"]
            }
            "other catalog" => {
                let text = String::from_utf8(catalog).unwrap();
                write_back(&catalog_path, text.replace("file-1", "file-7").as_bytes());
                vec!["folder/file-0.mkv", "folder/file-7.mkv"]
            }
            "damaged list" => {
                let text = fs::read_to_string(&publish_path).unwrap();
                fs::write(&publish_path, text.replace("file-1", "file-7")).unwrap();
                vec!["folder/file-0.mkv", "folder/file-1.mkv"]
            }
            _ => {
                let mut meta: Value =
                    serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
                meta["items"] = 3.into();
                fs::write(&meta_path, serde_json::to_vec(&meta).unwrap()).unwrap();
                vec!["folder/file-0.mkv", "folder/file-1.mkv"]
            }
        };
        let restarted = StateDir::open(&state.path).unwrap();
        assert_eq!(restarted.load_index().unwrap().len(), expected.len());
        let publish = restarted.publish().unwrap();
        assert_eq!(publish.items, expected.len(), "{case}");
        let list: Value = serde_json::from_slice(&fs::read(publish.path).unwrap()).unwrap();
        let names: Vec<&str> = list
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["rel_path"].as_str().unwrap())
            .collect();
        assert_eq!(names, expected, "{case}");
    }
}

#[test]
fn missing_meta_rebuilds_publish_on_load_index() {
    let (_temp, state) = open_state();
    let mut writer = CatalogWriter::new(&state).unwrap();
    writer.push(&record(0)).unwrap();
    writer.finish().unwrap();
    fs::remove_file(state.path.join(PUBLISH_META_FILE)).unwrap();

    let restarted = StateDir::open(&state.path).unwrap();
    assert_eq!(restarted.load_index().unwrap().len(), 1);
    assert_eq!(restarted.publish().unwrap().items, 1);
    assert!(state.path.join(PUBLISH_META_FILE).exists());
}

#[cfg(unix)]
#[test]
fn load_index_returns_index_when_rebuild_fails() {
    use std::os::unix::fs::PermissionsExt;

    let (_temp, state) = open_state();
    let mut catalog = serde_json::to_vec(&record(0)).unwrap();
    catalog.push(b'\n');
    fs::write(state.path.join(CATALOG_FILE), catalog).unwrap();
    fs::set_permissions(&state.path, fs::Permissions::from_mode(0o500)).unwrap();
    let result = state.load_index();
    fs::set_permissions(&state.path, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(result.unwrap().len(), 1);
    assert_eq!(state.publish(), None);
}

#[test]
fn missing_film_list_is_rebuilt_at_a_bounded_rate() {
    let (_temp, state) = open_state();
    let mut writer = CatalogWriter::new(&state).unwrap();
    let expected = record(0);
    writer.push(&expected).unwrap();
    writer.finish().unwrap();
    fs::remove_file(state.path.join(PUBLISH_FILE)).unwrap();
    fs::create_dir(state.path.join(PUBLISH_FILE)).unwrap();

    let restarted = StateDir::open(&state.path).unwrap();
    let index = restarted.load_index().unwrap();
    let loaded = Instant::now();
    let retry = Duration::from_secs(60);
    assert_eq!(restarted.publish(), None);
    assert_eq!(restarted.publish_at(loaded + retry), None);

    fs::remove_dir(state.path.join(PUBLISH_FILE)).unwrap();
    assert_eq!(restarted.publish_at(loaded + retry), None);
    assert!(!state.path.join(PUBLISH_FILE).exists());
    let publish = restarted.publish_at(loaded + retry * 2).unwrap();
    assert_eq!(publish.items, 1);
    let bytes = fs::read(state.path.join(PUBLISH_FILE)).unwrap();
    assert_eq!(publish.len, bytes.len() as u64);
    assert_eq!(restarted.publish(), Some(publish));
    let (_, entry) = index.iter().next().unwrap();
    assert_eq!(restarted.read_record(entry.offset).unwrap(), expected);
}

#[test]
fn failed_catalog_rename_keeps_the_current_film_list() {
    let (_temp, state) = open_state();
    let mut writer = CatalogWriter::new(&state).unwrap();
    writer.push(&record(0)).unwrap();
    let (_, held) = writer.finish().unwrap();
    let mut writer = CatalogWriter::new(&state).unwrap();
    writer.push(&record(1)).unwrap();
    fs::remove_file(state.path.join(CATALOG_FILE)).unwrap();
    fs::create_dir(state.path.join(CATALOG_FILE)).unwrap();
    assert!(writer.finish().is_err());
    assert_eq!(state.publish(), Some(held));
}

#[test]
fn ten_mb_line_without_newline_is_skipped() {
    let (_temp, state) = open_state();
    let mut bytes = Vec::new();
    bytes.extend(std::iter::repeat_n(b'x', 10 * 1024 * 1024));
    bytes.push(b'\n');
    bytes.extend_from_slice(&serde_json::to_vec(&record(0)).unwrap());
    bytes.push(b'\n');
    bytes.extend(std::iter::repeat_n(b'y', 10 * 1024 * 1024));
    fs::write(state.path.join(CATALOG_FILE), bytes).unwrap();

    let index = state.load_index().unwrap();
    assert_eq!(index.len(), 1);
    let offset = index.get(Kind::Movies, "folder/file-0.mkv").unwrap().offset;
    assert_eq!(state.read_record(offset).unwrap(), record(0));
    assert_eq!(state.publish().unwrap().items, 1);
}

#[test]
fn oversized_valid_record_is_neither_indexed_nor_published() {
    let (_temp, state) = open_state();
    let oversized = long_record(&format!("{}.mkv", "x".repeat(64 * 1024)));
    let mut bytes = serde_json::to_vec(&oversized).unwrap();
    bytes.push(b'\n');
    bytes.extend_from_slice(&serde_json::to_vec(&record(0)).unwrap());
    bytes.push(b'\n');
    fs::write(state.path.join(CATALOG_FILE), bytes).unwrap();

    let index = state.load_index().unwrap();
    assert!(index.get(Kind::Movies, oversized.path.as_str()).is_none());
    assert_eq!(index.len(), 1);
    let publish = state.publish().unwrap();
    let published = fs::read(publish.path).unwrap();
    let value: Value = serde_json::from_slice(&published).unwrap();
    let items = value.as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert!(
        items
            .iter()
            .all(|item| item["rel_path"].as_str() != Some(oversized.path.as_str()))
    );
}

#[test]
fn dropped_writer_temp_files_removed_and_open_cleans_leftovers() {
    let (_temp, state) = open_state();
    let mut writer = CatalogWriter::new(&state).unwrap();
    writer.push(&record(0)).unwrap();
    drop(writer);
    assert!(!temp_files_present(&state.path));

    fs::write(state.path.join(".catalog.v1.jsonl.999.7.tmp"), b"x").unwrap();
    fs::write(state.path.join(".publish.v1.json.999.8.tmp"), b"x").unwrap();
    let restarted = StateDir::open(&state.path).unwrap();
    assert!(!temp_files_present(&restarted.path));
}

#[test]
fn torn_journal_line_is_closed_before_next_append() {
    let (_temp, state) = open_state();
    fs::write(
        state.path.join(JOURNAL_FILE),
        serde_json::to_vec(&record(0)).unwrap(),
    )
    .unwrap();
    let journal = Journal::new(&state, 10).unwrap();
    journal.append(&record(1)).unwrap();
    assert_eq!(journal.load().len(), 2);
}

#[test]
fn load_index_does_not_rewrite_matching_publish() {
    let (_temp, state) = open_state();
    let mut writer = CatalogWriter::new(&state).unwrap();
    writer.push(&record(0)).unwrap();
    writer.finish().unwrap();
    let publish_modified = fs::metadata(state.path.join(PUBLISH_FILE))
        .unwrap()
        .modified()
        .unwrap();
    let meta_modified = fs::metadata(state.path.join(PUBLISH_META_FILE))
        .unwrap()
        .modified()
        .unwrap();

    let restarted = StateDir::open(&state.path).unwrap();
    assert_eq!(restarted.load_index().unwrap().len(), 1);
    assert_eq!(
        fs::metadata(state.path.join(PUBLISH_FILE))
            .unwrap()
            .modified()
            .unwrap(),
        publish_modified
    );
    assert_eq!(
        fs::metadata(state.path.join(PUBLISH_META_FILE))
            .unwrap()
            .modified()
            .unwrap(),
        meta_modified
    );
}
