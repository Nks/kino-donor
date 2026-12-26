#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::path::Path;
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use kino_donor::catalog::fnmatch::fnmatchcase;
use kino_donor::catalog::ignore::{
    KinoIgnore, is_excluded, parse_env, parse_exclude_patterns, parse_kinoignore,
};
use kino_donor::catalog::junk::is_junk;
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
