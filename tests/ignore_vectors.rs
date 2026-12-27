#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::path::Path;
use std::process::Command;
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use kino_donor::catalog::fnmatch::fnmatchcase;
use kino_donor::catalog::ignore::{
    KinoIgnore, Rule, is_excluded, parse_env, parse_exclude_patterns, parse_kinoignore,
};
use kino_donor::catalog::junk::is_junk;
use kino_donor::catalog::scan::walk;
use kino_donor::fsroot::MediaRoot;
use kino_donor::types::Kind;
use proptest::prelude::*;
use serde::Deserialize;
use serde::de::DeserializeOwned;

#[derive(Deserialize)]
struct FnmatchCase {
    #[serde(rename = "in")]
    input: FnmatchInput,
    #[serde(rename = "out")]
    out: bool,
}

#[derive(Deserialize)]
struct FnmatchInput {
    name: String,
    pattern: String,
}

#[derive(Deserialize)]
struct ExcludeCase {
    #[serde(rename = "in")]
    input: ExcludeInput,
    #[serde(rename = "out")]
    out: ExcludeOutput,
}

#[derive(Deserialize)]
struct ExcludeInput {
    is_dir: bool,
    parts: Vec<String>,
    raw: String,
}

#[derive(Deserialize)]
struct ExcludeOutput {
    excluded: bool,
    patterns: Vec<String>,
}

#[derive(Deserialize)]
struct JunkCase {
    #[serde(rename = "in")]
    input: JunkInput,
    #[serde(rename = "out")]
    out: bool,
}

#[derive(Deserialize)]
struct JunkInput {
    file_size: Option<u64>,
    is_dir: bool,
    parts: Vec<String>,
}

#[derive(Deserialize)]
struct KinoCase {
    #[serde(rename = "in")]
    input: KinoInput,
    #[serde(rename = "out")]
    out: bool,
}

#[derive(Deserialize)]
struct KinoInput {
    env_patterns: Vec<String>,
    is_dir: bool,
    path: String,
    setup: KinoSetup,
}

#[derive(Deserialize)]
struct KinoSetup {
    files: Vec<KinoFile>,
}

#[derive(Deserialize)]
struct KinoFile {
    data_b64: String,
    path: String,
}

fn load<T: DeserializeOwned>(name: &str) -> Vec<T> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/vectors")
        .join(name);
    let bytes = std::fs::read(&path).expect("vector file should be readable");
    serde_json::from_slice(&bytes).expect("vector file should be valid JSON")
}

#[test]
fn fnmatch_vectors() {
    for case in load::<FnmatchCase>("fnmatch.json") {
        assert_eq!(
            fnmatchcase(&case.input.name, &case.input.pattern),
            case.out,
            "name={:?}, pattern={:?}",
            case.input.name,
            case.input.pattern
        );
    }
}

#[test]
fn exclude_vectors() {
    for case in load::<ExcludeCase>("exclude.json") {
        let parts: Vec<&str> = case.input.parts.iter().map(String::as_str).collect();
        let rules = parse_env(&case.input.raw);
        assert_eq!(
            parse_exclude_patterns(&case.input.raw),
            case.out.patterns,
            "raw={:?}",
            case.input.raw
        );
        assert_eq!(
            is_excluded(&parts, &rules, case.input.is_dir, None),
            case.out.excluded,
            "raw={:?}, parts={:?}",
            case.input.raw,
            case.input.parts
        );
    }
}

#[test]
fn junk_vectors() {
    for case in load::<JunkCase>("junk.json") {
        let parts: Vec<&str> = case.input.parts.iter().map(String::as_str).collect();
        assert_eq!(
            is_junk(&parts, case.input.is_dir, case.input.file_size),
            case.out,
            "parts={:?}, is_dir={}, size={:?}",
            case.input.parts,
            case.input.is_dir,
            case.input.file_size
        );
    }
}

fn read_kinoignore(directory: &Path, scope: &[String]) -> KinoIgnore {
    let path = directory.join(".kinoignore");
    let metadata = match std::fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(_) => return KinoIgnore::default(),
    };
    if !metadata.is_file() {
        return KinoIgnore::default();
    }
    if metadata.len() == 0 {
        return parse_kinoignore(&[], scope);
    }
    match std::fs::read(path) {
        Ok(bytes) => parse_kinoignore(&bytes, scope),
        Err(_) => KinoIgnore::unreadable(),
    }
}

fn target_excluded(root: &Path, target: &Path, env_patterns: &[String], is_dir: bool) -> bool {
    let relative = match target.strip_prefix(root) {
        Ok(relative) => relative,
        Err(_) => return true,
    };
    let parts: Vec<String> = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    if parts.is_empty() {
        return false;
    }
    let part_refs: Vec<&str> = parts.iter().map(String::as_str).collect();
    let size = if is_dir {
        None
    } else {
        std::fs::metadata(target)
            .ok()
            .map(|metadata| metadata.len())
    };
    if is_excluded(&part_refs, &[], is_dir, size) {
        return true;
    }
    let mut rules = Vec::new();
    for pattern in env_patterns {
        rules.extend(parse_env(pattern));
    }
    let root_ignore = read_kinoignore(root, &[]);
    rules.extend(root_ignore.rules);
    if is_excluded(&part_refs, &rules, is_dir, size) {
        return true;
    }
    let directory_count = if is_dir {
        parts.len()
    } else {
        parts.len().saturating_sub(1)
    };
    let mut current = root.to_path_buf();
    let mut scope = Vec::new();
    for part in parts.iter().take(directory_count) {
        current.push(part);
        scope.push(part.to_lowercase());
        let ignore = read_kinoignore(&current, &scope);
        if ignore.skip_all {
            return true;
        }
        rules.extend(ignore.rules);
        if is_excluded(&part_refs, &rules, is_dir, size) {
            return true;
        }
    }
    false
}

fn run_kino_case(case: &KinoCase) -> bool {
    let temporary = tempfile::tempdir().expect("temporary directory should be created");
    let root = temporary.path().join("root");
    std::fs::create_dir(&root).expect("root should be created");
    for file in &case.input.setup.files {
        let path = root.join(file.path.as_str());
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("fixture parent should be created");
        }
        let bytes = STANDARD
            .decode(file.data_b64.as_bytes())
            .expect("fixture should be valid base64");
        std::fs::write(path, bytes).expect("fixture should be written");
    }
    let target = root.join(case.input.path.as_str());
    if case.input.is_dir {
        std::fs::create_dir_all(&target).expect("target directory should be created");
    } else {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).expect("target parent should be created");
        }
        if !target.exists() {
            std::fs::write(&target, b"x").expect("target should be created");
        }
    }
    target_excluded(&root, &target, &case.input.env_patterns, case.input.is_dir)
}

#[test]
fn kinoignore_vectors() {
    for case in load::<KinoCase>("kinoignore.json") {
        assert_eq!(
            run_kino_case(&case),
            case.out,
            "path={}, is_dir={}",
            case.input.path,
            case.input.is_dir
        );
    }
}

fn random_text() -> impl Strategy<Value = String> {
    prop::collection::vec(any::<char>(), 0..24).prop_map(|chars| chars.into_iter().collect())
}

proptest! {
    #[test]
    fn random_fnmatch_inputs_never_panic(name in random_text(), pattern in random_text()) {
        let _ = fnmatchcase(&name, &pattern);
    }
}

#[test]
fn separated_stars_finish_in_linear_time() {
    let name = "a".repeat(8192);
    let pattern = "*a".repeat(30) + "*b";
    let started = Instant::now();
    assert!(!fnmatchcase(&name, &pattern));
    assert!(started.elapsed() < Duration::from_secs(5));
}

const IGNORE_FILE_BYTES: usize = 256 * 1024;
const FILM_BYTES: u64 = 2 * 1024 * 1024;
const MEMORY_CASE: &str = "KINO_TEST_IGNORE_MEMORY";

struct CaptureLogger {
    records: Mutex<Vec<String>>,
}

static CAPTURE_LOGGER: CaptureLogger = CaptureLogger {
    records: Mutex::new(Vec::new()),
};
static LOGGER_ONCE: Once = Once::new();

impl log::Log for CaptureLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Warn
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            self.records.lock().unwrap().push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

fn warnings_about(marker: &str) -> Vec<String> {
    CAPTURE_LOGGER
        .records
        .lock()
        .unwrap()
        .iter()
        .filter(|record| record.contains(marker))
        .cloned()
        .collect()
}

fn capture_warnings() {
    LOGGER_ONCE.call_once(|| {
        log::set_logger(&CAPTURE_LOGGER).unwrap();
        log::set_max_level(log::LevelFilter::Warn);
    });
}

fn one_letter_lines() -> Vec<u8> {
    b"a\n".repeat(IGNORE_FILE_BYTES / 2)
}

fn largest_allowed_file(depth: usize) -> Vec<u8> {
    let mut text = String::new();
    for index in 0..1_000 {
        text.push_str(&format!("{:x<260}\n", format!("{depth}-{index}-")));
    }
    assert!(text.len() > 250 * 1024 && text.len() <= IGNORE_FILE_BYTES);
    text.into_bytes()
}

fn add_film(folder: &Path) {
    let film = std::fs::File::create(folder.join("film.mkv")).unwrap();
    film.set_len(FILM_BYTES).unwrap();
}

fn walked(root: &Path) -> Vec<String> {
    let root = MediaRoot::open(Kind::Movies, root).unwrap();
    let mut films: Vec<String> = walk(&root, &[])
        .files
        .into_iter()
        .map(|file| file.rel)
        .collect();
    films.sort();
    films
}

fn peak_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|value| value.split_whitespace().next())
        .and_then(|value| value.parse().ok())
        .unwrap()
}

fn memory_in_child(case: &str, limit_kib: u64) {
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "memory_child",
            "--nocapture",
            "--test-threads=1",
            "--ignored",
        ])
        .env(MEMORY_CASE, case)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{case}: {stdout}");
    let used: u64 = stdout
        .lines()
        .find_map(|line| line.split_once("used_kib="))
        .and_then(|(_, value)| value.trim().parse().ok())
        .unwrap();
    println!("{case}: {used} KiB");
    assert!(used <= limit_kib, "{case}: {used} KiB");
}

#[test]
#[ignore = "started by the memory tests"]
fn memory_child() {
    let Ok(case) = std::env::var(MEMORY_CASE) else {
        return;
    };
    let temporary = tempfile::tempdir().unwrap();
    let mut films = Some(1);
    match case.as_str() {
        "one_letter" => {
            for depth in [1, 8, 40] {
                let mut folder = temporary.path().join(format!("depth-{depth}"));
                for _ in 1..depth {
                    folder.push("d");
                }
                std::fs::create_dir_all(&folder).unwrap();
                std::fs::write(folder.join(".kinoignore"), one_letter_lines()).unwrap();
                add_film(&folder);
            }
            add_film(temporary.path());
        }
        "nested" => {
            let mut folder = temporary.path().to_path_buf();
            for depth in 0..60 {
                std::fs::write(folder.join(".kinoignore"), largest_allowed_file(depth)).unwrap();
                folder.push("d");
                std::fs::create_dir(&folder).unwrap();
            }
            add_film(&folder);
        }
        "side_by_side" => {
            films = None;
            for index in 0..400 {
                let folder = temporary.path().join(format!("folder-{index}"));
                std::fs::create_dir(&folder).unwrap();
                std::fs::write(folder.join(".kinoignore"), largest_allowed_file(index)).unwrap();
                add_film(&folder);
            }
        }
        _ => panic!("unknown case"),
    }
    let before = peak_kib();
    let found = walked(temporary.path()).len();
    println!("\nused_kib={}", peak_kib() - before);
    if let Some(films) = films {
        assert_eq!(found, films);
    }
}

#[test]
fn one_letter_lines_stay_small_at_every_depth() {
    memory_in_child("one_letter", 4 * 1024);
}

#[test]
fn nested_files_stay_inside_the_memory_limit() {
    memory_in_child("nested", 40 * 1024);
}

#[test]
fn many_files_stay_inside_the_memory_limit() {
    memory_in_child("side_by_side", 48 * 1024);
}

#[test]
fn a_file_over_a_limit_hides_its_folder_and_names_the_limit() {
    capture_warnings();
    let within = "a\n".repeat(1_000) + "# note\n\n";
    let longest = "x".repeat(1_024);
    for (name, text, limit) in [
        ("rules-ok", within.clone(), None),
        ("rules-over", within + "b\n", Some("1000 rules")),
        ("length-ok", longest.clone(), None),
        ("length-over", longest + "x", Some("1024 characters")),
    ] {
        for depth in [1, 6] {
            let marker = format!("{name}-{depth}");
            let temporary = tempfile::tempdir().unwrap();
            let mut folder = temporary.path().join(&marker);
            for _ in 1..depth {
                folder.push("d");
            }
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join(".kinoignore"), &text).unwrap();
            add_film(&folder);
            add_film(temporary.path());
            let films = walked(temporary.path());
            let warnings = warnings_about(&marker);
            match limit {
                None => {
                    assert_eq!(films.len(), 2, "{marker}");
                    assert!(warnings.is_empty(), "{warnings:?}");
                }
                Some(limit) => {
                    assert_eq!(films, vec!["film.mkv".to_owned()], "{marker}");
                    assert_eq!(warnings.len(), 1, "{warnings:?}");
                    assert!(warnings[0].contains(limit), "{warnings:?}");
                }
            }
        }
    }
}

#[test]
fn a_mark_is_stripped_and_utf_16_hides_the_folder() {
    fn utf_16(text: &str, encode: fn(u16) -> [u8; 2]) -> Vec<u8> {
        text.encode_utf16().flat_map(encode).collect()
    }
    capture_warnings();
    for (name, rule, films_left) in [("anchored", "/Private", 2), ("all", "*", 1)] {
        for (encoding, bytes) in [
            ("plain", rule.as_bytes().to_vec()),
            ("mark", format!("\u{feff}{rule}").into_bytes()),
            (
                "little",
                utf_16(&format!("\u{feff}{rule}"), u16::to_le_bytes),
            ),
            ("big", utf_16(&format!("\u{feff}{rule}"), u16::to_be_bytes)),
            ("no-mark", utf_16(rule, u16::to_le_bytes)),
            (
                "letters",
                utf_16("\u{feff}\u{444}\u{438}", u16::to_le_bytes),
            ),
        ] {
            let marker = format!("{name}-{encoding}");
            let temporary = tempfile::tempdir().unwrap();
            let folder = temporary.path().join(&marker);
            std::fs::create_dir_all(folder.join("private")).unwrap();
            add_film(&folder.join("private"));
            add_film(&folder);
            add_film(temporary.path());
            assert_eq!(walked(temporary.path()).len(), 3, "{marker}");
            std::fs::write(folder.join(".kinoignore"), bytes).unwrap();
            let films = walked(temporary.path());
            let warnings = warnings_about(&marker);
            if matches!(encoding, "plain" | "mark") {
                assert_eq!(films.len(), films_left, "{marker}: {films:?}");
                assert!(warnings.is_empty(), "{warnings:?}");
            } else {
                assert_eq!(films, vec!["film.mkv".to_owned()], "{marker}");
                assert_eq!(warnings.len(), 1, "{warnings:?}");
                assert!(warnings[0].contains("not UTF-8"), "{warnings:?}");
            }
        }
    }
    assert!(parse_kinoignore(b"\xEF\xBB\xBF", &[]).skip_all);
}

#[test]
fn a_root_file_over_a_limit_hides_the_root() {
    let temporary = tempfile::tempdir().unwrap();
    std::fs::create_dir(temporary.path().join("films")).unwrap();
    add_film(&temporary.path().join("films"));
    add_film(temporary.path());
    assert_eq!(walked(temporary.path()).len(), 2);
    std::fs::write(temporary.path().join(".kinoignore"), one_letter_lines()).unwrap();
    assert!(walked(temporary.path()).is_empty());
}

#[test]
fn slow_patterns_are_matched_quickly() {
    let pattern = "*a".repeat(511) + "*b\n";
    let text = pattern.repeat(IGNORE_FILE_BYTES / pattern.len());
    let ignore = parse_kinoignore(text.as_bytes(), &[]);
    let name = "a".repeat(255);
    let started = Instant::now();
    assert!(!is_excluded(&[&name, &name], &ignore.rules, false, None));
    println!("matching took {:?}", started.elapsed());
    assert!(started.elapsed() < Duration::from_secs(1));
}

fn long_path(first: &str) -> Vec<String> {
    let mut parts = vec!["a".repeat(61); 64];
    parts[0] = first.to_owned();
    parts
}

fn repeated_rules(pattern: &str, scope: &str) -> Vec<Rule> {
    let line = format!("{pattern}\n");
    let text = line.repeat((IGNORE_FILE_BYTES / line.len()).min(1_000));
    let ignore = parse_kinoignore(text.as_bytes(), &[scope.to_owned()]);
    assert!(!ignore.skip_all);
    ignore.rules
}

#[test]
fn costly_rules_hide_the_path_with_one_warning() {
    capture_warnings();
    let set: String = ('\u{4e00}'..).take(330).collect();
    for (name, pattern) in [
        ("any-character", format!("/*{}\u{2603}", "?".repeat(1_000))),
        ("character-set", format!("/*[{set}]")),
        ("many-stars", format!("/{}b", "*a".repeat(500))),
        ("reversed-ranges", format!("/*[{}]", "b-a".repeat(330))),
        ("short-stars", "/*a*a*a*b".to_owned()),
    ] {
        let rules = repeated_rules(&pattern, name);
        let path = long_path(name);
        let parts: Vec<&str> = path.iter().map(String::as_str).collect();
        let started = Instant::now();
        let excluded = is_excluded(&parts, &rules, false, None);
        println!(
            "{name}: {} rules, {excluded}, {:?}",
            rules.len(),
            started.elapsed()
        );
        assert!(started.elapsed() < Duration::from_secs(5), "{name}");
        let started = Instant::now();
        assert!(!is_excluded(&[name, "film.mkv"], &rules, false, None));
        println!("{name}: short path, {:?}", started.elapsed());
        assert!(is_excluded(&parts, &rules, false, None));
        let warnings = warnings_about(name);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(&format!(".kinoignore in /{name} ")));
        assert!(warnings[0].contains("10000000 matching steps"));
    }
}
