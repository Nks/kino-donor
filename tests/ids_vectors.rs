#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::fs::{self, OpenOptions};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use kino_donor::catalog::ids::merge::{ProviderIndex, merge, path_suffix_keys};
use kino_donor::catalog::ids::nfo::{
    clear_cache, for_video, parse, parse_guid_ids, parse_provider_urls_only,
};
use kino_donor::fsroot::MediaRoot;
use kino_donor::types::{Kind, ProviderIds};
use proptest::prelude::*;
use regex_lite::Regex;
use serde_json::Value;

fn string_field(value: &Value, name: &str) -> Option<String> {
    value
        .as_object()
        .and_then(|object| object.get(name))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn provider_from_value(value: &Value) -> ProviderIds {
    ProviderIds {
        imdb: string_field(value, "imdb"),
        tmdb: string_field(value, "tmdb"),
        tvdb: string_field(value, "tvdb"),
    }
}

fn assert_provider(actual: &ProviderIds, expected: &Value) {
    let actual = serde_json::to_value(actual).unwrap();
    let expected = expected.as_object().unwrap();
    for name in ["imdb", "tmdb", "tvdb"] {
        let actual_value = actual.get(name).cloned().unwrap_or(Value::Null);
        let expected_value = expected.get(name).cloned().unwrap_or(Value::Null);
        assert_eq!(actual_value, expected_value, "provider field {name}");
    }
}

/// Asks for every key that a case puts into the index, and for the size that belongs to it.
fn assert_entries(
    case: &Value,
    operations: &str,
    store: &str,
    lookup: impl Fn(&str, u64) -> Value,
) {
    let expected = case.pointer(&format!("/out/{store}")).unwrap();
    let operations = case.pointer(&format!("/in/{operations}"));
    for operation in operations.and_then(Value::as_array).into_iter().flatten() {
        let key = operation_key(operation);
        let mut entry = expected.get(&key).cloned().unwrap_or(Value::Null);
        let size = entry
            .as_object_mut()
            .and_then(|entry| entry.remove("_size"));
        let size = size.as_ref().and_then(Value::as_u64);
        assert_eq!(lookup(&key, size.unwrap_or(1)), entry, "{store} {key}");
        if store == "by_base" {
            assert_eq!(lookup(&key, size.unwrap_or(1) + 1), Value::Null, "{key}");
        }
    }
}

fn operation_size(operation: &Value) -> Option<u64> {
    operation
        .get("file_size")
        .and_then(Value::as_i64)
        .and_then(|value| u64::try_from(value).ok())
        .filter(|value| *value > 0)
}

fn query_size(value: Option<&Value>) -> u64 {
    value
        .and_then(Value::as_i64)
        .and_then(|value| u64::try_from(value).ok())
        .filter(|value| *value > 0)
        .unwrap_or(0)
}

fn pair_sizes(case: &Value) -> Vec<Option<i64>> {
    case.pointer("/in/path_ops")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|operation| operation.get("level").and_then(Value::as_str) == Some("pair"))
        .map(|operation| operation.get("file_size").and_then(Value::as_i64))
        .collect()
}

fn size_rule_case_name(case: &Value) -> Option<&'static str> {
    let pair_sizes = pair_sizes(case);
    let lookup_size = case.pointer("/in/lookup/file_size").and_then(Value::as_i64);
    if pair_sizes.iter().any(|size| size.is_none()) && lookup_size.is_none() {
        return Some("unknown_pair_sizes");
    }
    None
}

fn operation_key(operation: &Value) -> String {
    let path = operation.get("path").and_then(Value::as_str).unwrap_or("");
    let keys = path_suffix_keys(path);
    let level = operation.get("level").and_then(Value::as_str).unwrap_or("");
    match operation.get("key").and_then(Value::as_str) {
        Some(key) => key.to_owned(),
        None => match level {
            "triple" => keys.0,
            "pair" => keys.1,
            "base" => keys.2,
            _ => String::new(),
        },
    }
}

fn apply_lookup_operation(index: &mut ProviderIndex, operation: &Value, base_store: bool) {
    let key = operation_key(operation);
    let empty = Value::Null;
    let ids = provider_from_value(operation.get("pids").unwrap_or(&empty));
    let size = operation_size(operation).unwrap_or(0);
    let strict = operation
        .get("strict_single")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if base_store {
        index.add_base(&key, (&ids).into(), size, strict);
    } else {
        index.add_path(&key, (&ids).into(), size, strict);
    }
}

#[test]
fn guid_vectors() {
    let cases: Value = serde_json::from_str(include_str!("vectors/guid.json")).unwrap();
    for case in cases.as_array().unwrap() {
        let text = case
            .pointer("/in/text")
            .and_then(Value::as_str)
            .unwrap_or("");
        let all = parse_guid_ids(text);
        let urls_only = parse_provider_urls_only(text);
        assert_provider(&all, case.pointer("/out/all").unwrap());
        assert_provider(&urls_only, case.pointer("/out/urls_only").unwrap());
    }
}

#[test]
fn nfo_vectors() {
    let cases: Value = serde_json::from_str(include_str!("vectors/nfo.json")).unwrap();
    for case in cases.as_array().unwrap() {
        let temp = tempfile::tempdir().unwrap();
        let root_path = temp.path().join("root");
        fs::create_dir(&root_path).unwrap();
        fs::write(root_path.join("movie.mkv"), b"video").unwrap();
        let mut bytes = if let Some(encoded) = case.pointer("/in/bytes_b64").and_then(Value::as_str)
        {
            STANDARD.decode(encoded).unwrap()
        } else {
            case.pointer("/in/text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .as_bytes()
                .to_vec()
        };
        if let Some(size) = case.pointer("/in/size").and_then(Value::as_u64) {
            bytes.resize(usize::try_from(size).unwrap(), b' ');
        }
        fs::write(root_path.join("movie.nfo"), bytes).unwrap();
        let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
        let actual = for_video(&root, "movie.mkv");
        assert_provider(&actual, case.get("out").unwrap());
    }
}

#[test]
fn merge_vectors() {
    let cases: Value = serde_json::from_str(include_str!("vectors/merge.json")).unwrap();
    for case in cases.as_array().unwrap() {
        let sources: Vec<ProviderIds> = case
            .pointer("/in/sources")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter(|source| !source.is_null())
            .map(provider_from_value)
            .collect();
        let actual = merge(&sources);
        assert_provider(&actual, case.get("out").unwrap());
    }
}

#[test]
fn lookup_vectors() {
    let cases: Value = serde_json::from_str(include_str!("vectors/lookup.json")).unwrap();
    for case in cases.as_array().unwrap() {
        let mut provider_index = ProviderIndex::default();
        if let Some(operations) = case.pointer("/in/path_ops").and_then(Value::as_array) {
            for operation in operations {
                apply_lookup_operation(&mut provider_index, operation, false);
            }
        }
        if let Some(operations) = case.pointer("/in/base_ops").and_then(Value::as_array) {
            for operation in operations {
                apply_lookup_operation(&mut provider_index, operation, true);
            }
        }
        let path = case
            .pointer("/in/lookup/path")
            .and_then(Value::as_str)
            .unwrap_or("");
        let size = query_size(case.pointer("/in/lookup/file_size"));
        let actual_lookup = provider_index.lookup(path, size);
        let mut expected = case.get("out").cloned().unwrap();
        let case_name = size_rule_case_name(case).unwrap_or("lookup_vector");
        if matches!(case_name, "unknown_pair_sizes") && !expected.get("lookup").unwrap().is_null() {
            expected
                .as_object_mut()
                .unwrap()
                .insert("lookup".to_owned(), Value::Null);
        }
        let find =
            |path: &str, size| serde_json::to_value(provider_index.lookup(path, size)).unwrap();
        assert_entries(case, "path_ops", "by_path", find);
        assert_entries(case, "base_ops", "by_base", |key, size| {
            find(&format!("no/folder/{key}"), size)
        });
        assert_eq!(
            serde_json::to_value(actual_lookup).unwrap(),
            expected.get("lookup").cloned().unwrap(),
            "{case_name} lookup"
        );
    }
}

#[test]
fn nfo_symlink_outside_root_is_not_read() {
    let temp = tempfile::tempdir().unwrap();
    let root_path = temp.path().join("root");
    let outside_path = temp.path().join("outside");
    fs::create_dir(&root_path).unwrap();
    fs::create_dir(&outside_path).unwrap();
    fs::write(root_path.join("movie.mkv"), b"video").unwrap();
    let outside_nfo = outside_path.join("movie.nfo");
    fs::write(&outside_nfo, b"<imdbid>tt1234567</imdbid>").unwrap();
    std::os::unix::fs::symlink(&outside_nfo, root_path.join("movie.nfo")).unwrap();
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    assert!(for_video(&root, "movie.mkv").is_empty());
}

#[test]
fn nfo_ignores_257_kib() {
    let temp = tempfile::tempdir().unwrap();
    let root_path = temp.path().join("root");
    fs::create_dir(&root_path).unwrap();
    fs::write(root_path.join("movie.mkv"), b"video").unwrap();
    let mut bytes = b"<imdbid>tt1234567</imdbid>".to_vec();
    bytes.resize(257 * 1024, b' ');
    fs::write(root_path.join("movie.nfo"), bytes).unwrap();
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    assert!(for_video(&root, "movie.mkv").is_empty());
}

#[test]
fn tv_nfo_candidates_are_merged() {
    let temp = tempfile::tempdir().unwrap();
    let root_path = temp.path().join("root");
    let season_path = root_path.join("show/season");
    fs::create_dir_all(&season_path).unwrap();
    fs::write(season_path.join("episode.mkv"), b"video").unwrap();
    fs::write(
        root_path.join("show/tvshow.nfo"),
        b"<imdbid>tt1234567</imdbid>",
    )
    .unwrap();
    fs::write(season_path.join("tvshow.nfo"), b"<tmdbid>123</tmdbid>").unwrap();
    let root = MediaRoot::open(Kind::Tv, &root_path).unwrap();
    let actual = for_video(&root, "show/season/episode.mkv");
    assert_eq!(actual.imdb.as_deref(), Some("tt1234567"));
    assert_eq!(actual.tmdb.as_deref(), Some("123"));
}

#[test]
fn narrative_tags_are_stripped_left_to_right() {
    let nested = "<outline> http://imdb.com/title/tt1234567 <plot> </outline> </plot>";
    assert!(parse(nested).imdb.is_none());
    let outside = "<plot>ignored</plot> http://imdb.com/title/tt1234567";
    assert_eq!(parse(outside).imdb.as_deref(), Some("tt1234567"));
}

const NARRATIVE_TAGS: [&str; 11] = [
    "plot",
    "outline",
    "tagline",
    "review",
    "biography",
    "credits",
    "title",
    "originaltitle",
    "sorttitle",
    "studio",
    "tag",
];

fn stripped_by_expression(text: &str) -> String {
    let pairs = NARRATIVE_TAGS.map(|tag| format!(r"<{tag}\b[^>]*>.*?</{tag}>"));
    Regex::new(&format!("(?is)(?:{})", pairs.join("|")))
        .unwrap()
        .replace_all(text, " ")
        .into_owned()
}

fn nfo_piece() -> impl Strategy<Value = String> {
    let tag = prop::sample::select(NARRATIVE_TAGS.to_vec());
    let link = "(imdb://tt|tmdb://|tvdb://)[0-9]{7}";
    prop_oneof![
        3 => tag.clone().prop_map(|tag| format!("<{tag}>")),
        3 => tag.clone().prop_map(|tag| format!("</{tag}>")),
        1 => tag.clone().prop_map(|tag| format!("<{} lang='en'>", tag.to_uppercase())),
        1 => tag.clone().prop_map(|tag| format!("</{}>", tag.to_uppercase())),
        1 => tag.prop_map(|tag| format!("<{tag}")),
        1 => prop::sample::select(vec!["<", ">", "x", "_", "/", " é", "\n", "imdb:", "//tt"])
            .prop_map(str::to_owned),
        4 => link.prop_map(|link| format!(" {link} ")),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2_000))]

    #[test]
    fn narrative_tags_are_stripped_like_the_expression(
        pieces in prop::collection::vec(nfo_piece(), 0..16),
    ) {
        let text = pieces.concat();
        prop_assert_eq!(
            parse(&text),
            parse_provider_urls_only(&stripped_by_expression(&text))
        );
    }
}

#[test]
fn a_word_character_after_a_tag_name_starts_another_tag() {
    for (text, visible) in [
        ("<plot-a>imdb://tt1234567</plot>", false),
        ("<plot_a>imdb://tt1234567</plot>", true),
        ("<plot\u{e9}>imdb://tt1234567</plot>", true),
    ] {
        assert_eq!(parse(text).imdb.is_some(), visible, "{text}");
    }
}

#[test]
fn hostile_nfo_text_is_parsed_quickly() {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for piece in [
            "<plot><tag></tag>",
            "<plot><outline><tag></tag>",
            "<plot ",
            "<plot><",
            "<uniqueid type=\"imdb\" ",
            "<uniqueid type=\"imdb\">x</uniqueid>",
            "<id>x</id>",
            "<id>x</",
            "<imdbid>x ",
            "https://thetvdb.com/?id=",
            "thetvdb.com/x",
        ] {
            let text = piece.repeat(256 * 1024 / piece.len());
            sender.send((piece, parse(&text).is_empty())).unwrap();
        }
    });
    while let Ok((piece, empty)) = match receiver.recv_timeout(Duration::from_secs(10)) {
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("parsing took more than 10 seconds"),
        received => received,
    } {
        assert!(empty, "{piece}");
    }
}

#[test]
fn nfo_text_without_numbers_costs_next_to_nothing() {
    let actor = "<actor><name>Somebody</name><thumb>https://image.example/1.jpg</thumb></actor>\n";
    let text = actor.repeat(256 * 1024 / actor.len());
    let started = Instant::now();
    for _ in 0..100 {
        assert!(parse(&text).is_empty());
    }
    assert!(started.elapsed() < Duration::from_secs(30));
}

#[test]
fn nfo_cache_uses_file_state_and_can_be_cleared() {
    clear_cache();
    let temp = tempfile::tempdir().unwrap();
    let root_path = temp.path().join("root");
    let show_path = root_path.join("show");
    fs::create_dir_all(&show_path).unwrap();
    fs::write(show_path.join("episode.mkv"), b"video").unwrap();
    let nfo_path = show_path.join("tvshow.nfo");
    fs::write(&nfo_path, b"<imdbid>tt1234567</imdbid>").unwrap();
    let root = MediaRoot::open(Kind::Tv, &root_path).unwrap();
    let first = for_video(&root, "show/episode.mkv");
    assert_eq!(first.imdb.as_deref(), Some("tt1234567"));
    let modified = fs::metadata(&nfo_path).unwrap().modified().unwrap();
    fs::write(&nfo_path, b"<imdbid>tt7654321</imdbid>").unwrap();
    let file = OpenOptions::new().write(true).open(&nfo_path).unwrap();
    file.set_modified(modified).unwrap();
    drop(file);
    let cached = for_video(&root, "show/episode.mkv");
    assert_eq!(cached.imdb.as_deref(), Some("tt1234567"));
    clear_cache();
    let refreshed = for_video(&root, "show/episode.mkv");
    assert_eq!(refreshed.imdb.as_deref(), Some("tt7654321"));
    clear_cache();
}

#[test]
fn nfo_limit_applies_to_metadata_and_read() {
    let temp = tempfile::tempdir().unwrap();
    let root_path = temp.path().join("root");
    fs::create_dir(&root_path).unwrap();
    fs::write(root_path.join("movie.mkv"), b"video").unwrap();
    let nfo_path = root_path.join("movie.nfo");
    let mut bytes = b"<imdbid>tt1234567</imdbid>".to_vec();
    bytes.resize(256 * 1024, b' ');
    fs::write(&nfo_path, bytes).unwrap();
    let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();
    assert_eq!(
        for_video(&root, "movie.mkv").imdb.as_deref(),
        Some("tt1234567")
    );
    let mut bytes = b"<imdbid>tt1234567</imdbid>".to_vec();
    bytes.resize(256 * 1024 + 1, b' ');
    fs::write(&nfo_path, bytes).unwrap();
    assert!(for_video(&root, "movie.mkv").is_empty());
}
