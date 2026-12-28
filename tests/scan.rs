#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kino_donor::catalog::ignore::{KinoIgnore, is_excluded, parse_env, parse_kinoignore};
use kino_donor::catalog::index::{Index, SharedIndex};
use kino_donor::catalog::scan::{
    FilmNumbers, ProviderIdsFn, RETRY_PASS, ScanCtx, ScanSummary, Scanner, TRIGGER_DISTANCE, walk,
    walk_explained,
};
use kino_donor::catalog::state::{
    CATALOG_FILE, DIRS_FILE, JOURNAL_FILE, PUBLISH_FILE, PUBLISH_META_FILE, Record, StateDir,
};
use kino_donor::config::Config;
use kino_donor::fsroot::{MediaRoot, Roots};
use kino_donor::progress::{ProgressWatch, Turn};
use kino_donor::shutdown::Stop;
use kino_donor::types::{Kind, ProbeMeta, ProbeOutcome, ProviderIds};
use proptest::prelude::*;

const BIG: u64 = 1_048_577;
const BROKEN: u64 = BIG + 1;

type LogHook = Box<dyn FnMut(&str)>;

thread_local! {
    static LOG_HOOK: RefCell<Option<LogHook>> = const { RefCell::new(None) };
}

struct HookedLog;

impl log::Log for HookedLog {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        LOG_HOOK.with_borrow_mut(|hook| {
            if let Some(hook) = hook {
                hook(&format!("{} {}", record.level(), record.args()));
            }
        });
    }

    fn flush(&self) {}
}

fn with_log<T>(hook: impl FnMut(&str) + 'static, work: impl FnOnce() -> T) -> T {
    static LOGGER: Once = Once::new();
    LOGGER.call_once(|| {
        log::set_logger(&HookedLog).unwrap();
        log::set_max_level(log::LevelFilter::Info);
    });
    LOG_HOOK.set(Some(Box::new(hook)));
    let result = work();
    LOG_HOOK.set(None);
    result
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProbeMode {
    Ok,
    FailFirst,
    FailBroken,
    StopAfterThird,
    StopAndFail,
    Slow,
    SlowFail,
}

struct Counters {
    probe_calls: Arc<AtomicUsize>,
    begin_calls: Arc<AtomicUsize>,
    provider_calls: Arc<AtomicUsize>,
    published_calls: Arc<AtomicUsize>,
    ended: Arc<Mutex<Vec<bool>>>,
    transfers: Arc<AtomicUsize>,
}

impl Counters {
    fn new() -> Self {
        Self {
            probe_calls: Arc::new(AtomicUsize::new(0)),
            begin_calls: Arc::new(AtomicUsize::new(0)),
            provider_calls: Arc::new(AtomicUsize::new(0)),
            published_calls: Arc::new(AtomicUsize::new(0)),
            ended: Arc::new(Mutex::new(Vec::new())),
            transfers: Arc::new(AtomicUsize::new(0)),
        }
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn make_config(movies: &Path, tv: &Path, state_path: &Path, exclude_dirs: &str) -> Arc<Config> {
    let entries: HashMap<&str, &str> = [
        ("DONOR_TOKEN", "test-token"),
        ("MOVIES_DIR", movies.to_str().unwrap()),
        ("TV_DIR", tv.to_str().unwrap()),
        ("STATE_DIR", state_path.to_str().unwrap()),
        ("EXCLUDE_DIRS", exclude_dirs),
    ]
    .into_iter()
    .collect();
    let (mut config, _) =
        Config::from_lookup(&|name| entries.get(name).map(|value| OsString::from(*value))).unwrap();
    config.mtime_check_interval = Duration::from_millis(50);
    config.rescan_interval = Duration::from_secs(3_600);
    config.probe_fail_retry = Duration::from_millis(50);
    config.root_missing_grace = Duration::from_secs(3_600);
    config.probe_cache_flush_every = 2;
    Arc::new(config)
}

fn build_scanner(
    movies: &Path,
    tv: &Path,
    state_path: &Path,
    mode: ProbeMode,
    exclude_dirs: &str,
) -> (Scanner, Counters, Stop) {
    build_scanner_with_grace(
        movies,
        tv,
        state_path,
        mode,
        exclude_dirs,
        Duration::from_secs(3_600),
    )
}

fn build_scanner_with_grace(
    movies: &Path,
    tv: &Path,
    state_path: &Path,
    mode: ProbeMode,
    exclude_dirs: &str,
    grace: Duration,
) -> (Scanner, Counters, Stop) {
    let mut config = make_config(movies, tv, state_path, exclude_dirs);
    Arc::get_mut(&mut config).unwrap().root_missing_grace = grace;
    build_scanner_with_config(config, mode)
}

fn build_scanner_with_mtime_interval(
    movies: &Path,
    tv: &Path,
    state_path: &Path,
    mode: ProbeMode,
    exclude_dirs: &str,
    interval: Duration,
) -> (Scanner, Counters, Stop) {
    let mut config = make_config(movies, tv, state_path, exclude_dirs);
    Arc::get_mut(&mut config).unwrap().mtime_check_interval = interval;
    build_scanner_with_config(config, mode)
}

fn build_scanner_with_retry_timing(
    movies: &Path,
    tv: &Path,
    state_path: &Path,
    mode: ProbeMode,
    exclude_dirs: &str,
    retry: Duration,
) -> (Scanner, Counters, Stop) {
    let mut config = make_config(movies, tv, state_path, exclude_dirs);
    let config_mut = Arc::get_mut(&mut config).unwrap();
    config_mut.mtime_check_interval = retry;
    config_mut.probe_fail_retry = retry;
    build_scanner_with_config(config, mode)
}

fn build_scanner_with_config(config: Arc<Config>, mode: ProbeMode) -> (Scanner, Counters, Stop) {
    let (ctx, counters, stop) = scan_ctx(config, mode);
    (Scanner::new(ctx), counters, stop)
}

fn scan_ctx(config: Arc<Config>, mode: ProbeMode) -> (ScanCtx, Counters, Stop) {
    let counters = Counters::new();
    let roots = Roots::open(&config);
    let index = SharedIndex::new();
    let state = StateDir::open(&config.state_dir).unwrap();
    let stop = Stop::new();
    let probe_stop = stop.clone();
    let first_failed = Arc::new(AtomicBool::new(false));
    let probe_count = Arc::clone(&counters.probe_calls);
    let first_done = Arc::clone(&first_failed);
    let probe: Box<dyn Fn(File) -> ProbeOutcome + Send + Sync> = Box::new(move |file| {
        let count = probe_count.fetch_add(1, Ordering::SeqCst) + 1;
        match mode {
            ProbeMode::Ok => ProbeOutcome::Ok(ProbeMeta::default()),
            ProbeMode::FailFirst => {
                if first_done.swap(true, Ordering::SeqCst) {
                    ProbeOutcome::Ok(ProbeMeta::default())
                } else {
                    ProbeOutcome::Failed {
                        at_unix: now_unix(),
                    }
                }
            }
            ProbeMode::FailBroken => {
                if file.metadata().unwrap().len() == BROKEN {
                    ProbeOutcome::Failed {
                        at_unix: now_unix(),
                    }
                } else {
                    ProbeOutcome::Ok(ProbeMeta::default())
                }
            }
            ProbeMode::StopAndFail => {
                probe_stop.request();
                ProbeOutcome::Failed { at_unix: 0 }
            }
            ProbeMode::Slow => {
                std::thread::sleep(Duration::from_millis(700));
                ProbeOutcome::Ok(ProbeMeta::default())
            }
            ProbeMode::SlowFail => {
                std::thread::sleep(Duration::from_millis(700));
                ProbeOutcome::Failed {
                    at_unix: now_unix(),
                }
            }
            ProbeMode::StopAfterThird => {
                if count == 3 {
                    probe_stop.request();
                }
                ProbeOutcome::Ok(ProbeMeta::default())
            }
        }
    });
    let begin_count = Arc::clone(&counters.begin_calls);
    let begin_pass: Box<dyn Fn() + Send + Sync> = Box::new(move || {
        begin_count.fetch_add(1, Ordering::SeqCst);
    });
    let provider_count = Arc::clone(&counters.provider_calls);
    let provider_ids: ProviderIdsFn = Box::new(move |_root, rel, _size| {
        provider_count.fetch_add(1, Ordering::SeqCst);
        let ids = ProviderIds {
            imdb: Some(format!("tt-{rel}")),
            tmdb: None,
            tvdb: None,
        };
        FilmNumbers {
            ids,
            ..FilmNumbers::default()
        }
    });
    let transfers = Arc::clone(&counters.transfers);
    let transfers_in_use: Box<dyn Fn() -> usize + Send + Sync> =
        Box::new(move || transfers.load(Ordering::SeqCst));
    let published_count = Arc::clone(&counters.published_calls);
    let ended = Arc::clone(&counters.ended);
    let end_pass: Box<dyn Fn(bool) + Send + Sync> =
        Box::new(move |completed| ended.lock().unwrap().push(completed));
    let on_published: Box<dyn Fn() + Send + Sync> = Box::new(move || {
        published_count.fetch_add(1, Ordering::SeqCst);
    });
    (
        ScanCtx {
            config,
            roots,
            index,
            state,
            stop: stop.clone(),
            probe,
            begin_pass,
            provider_ids,
            transfers_in_use,
            on_published,
            end_pass,
            trigger_distance: TRIGGER_DISTANCE,
            retry_pass: RETRY_PASS,
        },
        counters,
        stop,
    )
}

fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let movies = temp.path().join("movies");
    let tv = temp.path().join("tv");
    let state_path = temp.path().join("state");
    std::fs::create_dir(&movies).unwrap();
    std::fs::create_dir(&tv).unwrap();
    (temp, movies, tv, state_path)
}

fn write_sparse(path: &Path, size: u64) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let file = File::create(path).unwrap();
    file.set_len(size).unwrap();
}

fn write_text(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

fn published_index(state_path: &Path) -> Index {
    StateDir::open(state_path)
        .unwrap()
        .load_index()
        .expect("published index should load")
}

fn published_paths(state_path: &Path) -> Vec<String> {
    let mut paths: Vec<String> = published_index(state_path)
        .iter()
        .map(|(key, _)| key.1.to_string())
        .collect();
    paths.sort();
    paths
}

fn wait_until(mut predicate: impl FnMut() -> bool) -> bool {
    for _ in 0..200 {
        if predicate() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    predicate()
}

fn wait_long(mut predicate: impl FnMut() -> bool) -> bool {
    (0..4).any(|_| wait_until(&mut predicate))
}

fn published_calls_reach(counters: &Counters, wanted: usize) -> bool {
    counters.published_calls.load(Ordering::SeqCst) >= wanted
}

#[cfg(unix)]
fn assert_alias_excluded(setup: impl FnOnce(&Path)) {
    let (_temp, movies, _tv, _state) = fixture();
    setup(&movies);
    let root = MediaRoot::open(Kind::Movies, &movies).unwrap();
    let found = walk(&root, &[]);
    assert!(
        found.files.iter().all(|file| file.rel != "alias.mkv"),
        "published excluded symlink target: {:?}",
        found.files
    );
}

#[test]
fn walk_finds_deep_files_and_skips_small_excluded_and_junk() {
    let (_temp, movies, tv, _state) = fixture();
    write_sparse(&movies.join("Show/Season 1/Part A/Deep/ep1.mkv"), BIG);
    write_sparse(&movies.join("Show/Season 1/Part A/Deep/ep2.mkv"), 100);
    write_sparse(&movies.join("Hidden/ep.mkv"), BIG);
    write_sparse(&movies.join("Show/Season 1/secret.mkv"), BIG);
    write_text(&movies.join("Show/Season 1/.kinoignore"), "secret.mkv\n");
    write_text(&movies.join(".kinoignore"), "");
    write_sparse(&tv.join("show/ep.mp4"), BIG);

    let root = MediaRoot::open(Kind::Movies, &movies).unwrap();
    let env_rules = parse_env("Hidden");
    let found = walk(&root, &env_rules);
    assert_eq!(found.files.len(), 1);
    assert_eq!(found.files[0].rel, "Show/Season 1/Part A/Deep/ep1.mkv");
    assert_eq!(found.counts.too_small, 1);
    assert!(found.counts.excluded_dirs >= 1);
    assert!(
        found
            .dirs
            .iter()
            .any(|dir| dir.rel == "Show/Season 1/.kinoignore")
    );
    assert!(found.dirs.iter().any(|dir| dir.rel.is_empty()));
}

#[test]
fn walk_limits_nested_folder_depth() {
    let (_temp, movies, _tv, _state) = fixture();
    let mut deep = movies.clone();
    for index in 0..80 {
        deep.push(format!("level-{index}"));
    }
    write_sparse(&deep.join("ep.mkv"), BIG);
    write_sparse(&movies.join("keep.mkv"), BIG);
    let root = MediaRoot::open(Kind::Movies, &movies).unwrap();
    let found = walk(&root, &[]);
    assert_eq!(
        found
            .files
            .iter()
            .map(|file| file.rel.clone())
            .collect::<Vec<_>>(),
        vec!["keep.mkv"]
    );
    assert!(found.counts.excluded_dirs >= 1);
}

#[test]
fn walk_remembers_the_newest_thousand_recent_films() {
    let temp = tempfile::tempdir().unwrap();
    let hour = Duration::from_secs(3_600);
    for number in 0..1_010 {
        let film = File::create(temp.path().join(format!("{number}.mkv"))).unwrap();
        let age = if number % 101 == 0 {
            hour / 60
        } else {
            hour / 2
        };
        film.set_modified(SystemTime::now() - age).unwrap();
    }
    let root = MediaRoot::open(Kind::Movies, temp.path()).unwrap();
    let found = walk(&root, &[]);
    assert_eq!(found.recent.len(), 1_000);
    for number in (0..1_010).step_by(101) {
        let name = format!("{number}.mkv");
        assert!(found.recent.iter().any(|(rel, _)| *rel == name), "{name}");
    }
}

#[cfg(unix)]
#[test]
fn walk_handles_symlinks_and_non_utf8_names() {
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::symlink;

    let (temp, movies, _tv, _state) = fixture();
    write_sparse(&movies.join("real.mkv"), BIG);
    write_sparse(&movies.join("sub/inside.mkv"), BIG);
    symlink("real.mkv", movies.join("alias.mkv")).unwrap();
    symlink(movies.join("real.mkv"), movies.join("absolute.mkv")).unwrap();
    let outside = temp.path().join("outside.mkv");
    std::fs::write(&outside, vec![0_u8; BIG as usize]).unwrap();
    symlink(&outside, movies.join("escape.mkv")).unwrap();
    symlink("sub", movies.join("linked-dir")).unwrap();
    let bad_name = OsString::from_vec(b"bad\xff.mkv".to_vec());
    let mut bad_path = movies.clone().into_os_string();
    bad_path.push(std::ffi::OsString::from("/"));
    bad_path.push(bad_name);
    write_sparse(Path::new(&bad_path), BIG);
    let _ = std::fs::remove_file(&outside);

    let root = MediaRoot::open(Kind::Movies, &movies).unwrap();
    let found = walk(&root, &[]);
    let mut rels: Vec<String> = found.files.iter().map(|file| file.rel.clone()).collect();
    rels.sort();
    assert_eq!(rels, vec!["alias.mkv", "real.mkv", "sub/inside.mkv"]);
    assert_eq!(found.counts.non_utf8, 1);
    assert!(found.counts.symlink_skipped >= 3);
}

#[cfg(unix)]
#[test]
fn walk_excludes_symlink_chain_target() {
    use std::os::unix::fs::symlink;

    assert_alias_excluded(|movies| {
        write_sparse(&movies.join("hidden/x.mkv"), BIG);
        write_text(&movies.join(".kinoignore"), "hidden\n");
        symlink("hidden/x.mkv", movies.join("link2")).unwrap();
        symlink("link2", movies.join("alias.mkv")).unwrap();
    });
}

#[cfg(unix)]
#[test]
fn walk_excludes_symlinked_folder_target() {
    use std::os::unix::fs::symlink;

    assert_alias_excluded(|movies| {
        write_sparse(&movies.join("hidden/x.mkv"), BIG);
        write_text(&movies.join(".kinoignore"), "hidden\n");
        symlink("hidden", movies.join("linkdir")).unwrap();
        symlink("linkdir/x.mkv", movies.join("alias.mkv")).unwrap();
    });
}

#[cfg(unix)]
#[test]
fn walk_excludes_a_link_to_a_folder_that_the_owner_hides() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("Private/x.mkv"), BIG);
    write_sparse(&movies.join("closed/y.mkv"), BIG);
    write_sparse(&movies.join("open/z.mkv"), BIG);
    write_text(&movies.join("closed/.kinoignore"), "other\n");
    let closed = std::fs::Permissions::from_mode(0o000);
    std::fs::set_permissions(movies.join("closed/.kinoignore"), closed).unwrap();
    for (target, link) in [
        ("Private/x.mkv", "a.mkv"),
        ("closed/y.mkv", "b.mkv"),
        ("open/z.mkv", "c.mkv"),
    ] {
        symlink(target, movies.join(link)).unwrap();
    }
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "Private");
    scanner.scan_once();
    assert_eq!(published_paths(&state_path), ["c.mkv", "open/z.mkv"]);
}

#[cfg(unix)]
#[test]
fn walk_excludes_symlink_parent_target() {
    use std::os::unix::fs::symlink;

    assert_alias_excluded(|movies| {
        write_sparse(&movies.join("hidden/x.mkv"), BIG);
        write_sparse(&movies.join("x.mkv"), BIG);
        write_text(&movies.join(".kinoignore"), "hidden\n");
        std::fs::create_dir(movies.join("hidden/nested")).unwrap();
        symlink("hidden/nested", movies.join("linkdir")).unwrap();
        symlink("linkdir/../x.mkv", movies.join("alias.mkv")).unwrap();
    });
}

#[cfg(unix)]
#[test]
fn walk_unreadable_dir_and_unreadable_kinoignore_hide_folder() {
    use std::os::unix::fs::PermissionsExt;

    let (_temp, movies, _tv, _state) = fixture();
    write_sparse(&movies.join("keep.mkv"), BIG);
    write_sparse(&movies.join("Secret/ep.mkv"), BIG);
    write_text(&movies.join("Secret/.kinoignore"), "ep.mkv\n");
    write_sparse(&movies.join("Locked/ep.mkv"), BIG);
    std::fs::set_permissions(
        movies.join("Secret/.kinoignore"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    std::fs::set_permissions(
        movies.join("Locked"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    let root = MediaRoot::open(Kind::Movies, &movies).unwrap();
    let found = walk(&root, &[]);
    let _ = std::fs::set_permissions(
        movies.join("Secret/.kinoignore"),
        std::fs::Permissions::from_mode(0o600),
    );
    let _ = std::fs::set_permissions(
        movies.join("Locked"),
        std::fs::Permissions::from_mode(0o700),
    );
    assert_eq!(
        found
            .files
            .iter()
            .map(|file| file.rel.clone())
            .collect::<Vec<_>>(),
        vec!["keep.mkv"]
    );
    assert!(found.unreadable_dirs.contains("Locked"));
}

#[cfg(unix)]
#[test]
fn walk_hides_folder_with_oversized_kinoignore() {
    let (_temp, movies, _tv, _state) = fixture();
    write_sparse(&movies.join("keep.mkv"), BIG);
    write_sparse(&movies.join("Large/ep.mkv"), BIG);
    std::fs::write(movies.join("Large/.kinoignore"), vec![b'#'; 300 * 1024]).unwrap();
    let root = MediaRoot::open(Kind::Movies, &movies).unwrap();
    let found = walk(&root, &[]);
    assert_eq!(
        found
            .files
            .iter()
            .map(|file| file.rel.clone())
            .collect::<Vec<_>>(),
        vec!["keep.mkv"]
    );
    assert!(found.counts.excluded_dirs >= 1);
}

#[cfg(unix)]
#[test]
fn scan_finishes_with_fifo_kinoignore() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("keep.mkv"), BIG);
    write_sparse(&movies.join("Pipe/ep.mkv"), BIG);
    let pipe_dir = File::open(movies.join("Pipe")).unwrap();
    rustix::fs::mkfifoat(
        &pipe_dir,
        ".kinoignore",
        rustix::fs::Mode::from_bits_truncate(0o600),
    )
    .unwrap();
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    let summary = scanner.scan_once();
    assert!(summary.published());
    assert_eq!(published_paths(&state_path), vec!["keep.mkv"]);
}

#[test]
fn scan_once_publishes_and_reuses_saved_records() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a/ep1.mkv"), BIG);
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    let first = scanner.scan_once();
    assert!(first.published());
    assert_eq!(first.items, 1);
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 1);
    assert_eq!(counters.provider_calls.load(Ordering::SeqCst), 1);
    assert_eq!(counters.begin_calls.load(Ordering::SeqCst), 1);
    assert_eq!(counters.published_calls.load(Ordering::SeqCst), 1);

    let second = scanner.scan_once();
    assert!(!second.published());
    assert_eq!(second.reused, 1);
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 1);
    assert_eq!(counters.provider_calls.load(Ordering::SeqCst), 2);
    assert_eq!(counters.published_calls.load(Ordering::SeqCst), 1);
    assert_eq!(published_paths(&state_path), vec!["a/ep1.mkv"]);
}

#[cfg(unix)]
#[test]
fn scan_once_unchanged_pass_preserves_catalog_inode() {
    use std::os::unix::fs::MetadataExt;

    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a/ep1.mkv"), BIG);
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    let catalog = state_path.join(CATALOG_FILE);
    let dirs = state_path.join(DIRS_FILE);
    let catalog_inode = std::fs::metadata(&catalog).unwrap().ino();
    let dirs_inode = std::fs::metadata(&dirs).unwrap().ino();
    let published_calls = counters.published_calls.load(Ordering::SeqCst);
    let second = scanner.scan_once();
    assert!(!second.published());
    assert_eq!(second.items, 1);
    assert_eq!(second.reused, 1);
    assert_eq!(
        counters.published_calls.load(Ordering::SeqCst),
        published_calls
    );
    assert_eq!(std::fs::metadata(&catalog).unwrap().ino(), catalog_inode);
    assert_eq!(std::fs::metadata(&dirs).unwrap().ino(), dirs_inode);
}

#[test]
fn restart_serves_from_saved_state_without_one_probe() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a/ep1.mkv"), BIG);
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 1);
    drop(scanner);
    drop(counters);

    let (mut restarted, restarted_counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert_eq!(published_index(&state_path).len(), 1);
    let summary = restarted.scan_once();
    assert!(!summary.published());
    assert_eq!(summary.reused, 1);
    assert_eq!(restarted_counters.probe_calls.load(Ordering::SeqCst), 0);
    assert_eq!(restarted_counters.provider_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn interrupted_first_scan_resumes_from_journal() {
    let (_temp, movies, tv, state_path) = fixture();
    for name in ["a/ep1.mkv", "a/ep2.mkv", "a/ep3.mkv", "a/ep4.mkv"] {
        write_sparse(&movies.join(name), BIG);
    }
    let (mut scanner, counters, stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::StopAfterThird, "");
    let interrupted = scanner.scan_once();
    assert!(interrupted.aborted());
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 3);
    assert!(state_path.join(JOURNAL_FILE).exists());
    drop(scanner);
    drop(counters);
    drop(stop);

    let (mut resumed, resumed_counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    let summary = resumed.scan_once();
    assert!(summary.published());
    assert_eq!(summary.reused_from_journal, 3);
    assert_eq!(resumed_counters.probe_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        published_paths(&state_path),
        vec!["a/ep1.mkv", "a/ep2.mkv", "a/ep3.mkv", "a/ep4.mkv"]
    );
    assert!(!state_path.join(JOURNAL_FILE).exists());
}

#[test]
fn mtime_check_detects_new_deep_file_and_edited_kinoignore() {
    let (_temp, movies, tv, state_path) = fixture();
    let deep = movies.join("Show/Season 1/Part A/Deep");
    write_sparse(&deep.join("ep1.mkv"), BIG);
    write_text(&deep.join(".kinoignore"), "# none\n");
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    assert!(!scanner.mtime_changed());
    write_sparse(&deep.join("ep2.mkv"), BIG);
    assert!(scanner.mtime_changed());
    assert!(scanner.scan_once().published());
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 2);
    assert!(!scanner.mtime_changed());

    std::thread::sleep(Duration::from_millis(20));
    write_sparse(&movies.join("keep.mkv"), BIG);
    write_text(&deep.join(".kinoignore"), "ep1.mkv\nep2.mkv\n");
    assert!(scanner.mtime_changed());
    assert!(scanner.scan_once().published());
    assert_eq!(published_paths(&state_path), vec!["keep.mkv"]);
}

#[test]
fn root_emptied_then_back_keeps_records_within_grace() {
    let (_temp, movies, tv, state_path) = fixture();
    let path = movies.join("a/ep1.mkv");
    write_sparse(&path, BIG);
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    std::fs::remove_file(&path).unwrap();
    assert!(scanner.scan_once().published());
    assert_eq!(published_paths(&state_path), vec!["a/ep1.mkv"]);
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 1);
    write_sparse(&path, BIG);
    assert!(scanner.scan_once().published());
    assert_eq!(published_paths(&state_path), vec!["a/ep1.mkv"]);
}

#[test]
fn scan_once_drops_emptied_nested_folder() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("keep.mkv"), BIG);
    write_sparse(&movies.join("nested/ep.mkv"), BIG);
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    std::fs::remove_file(movies.join("nested/ep.mkv")).unwrap();
    let summary = scanner.scan_once();
    assert!(summary.published());
    assert!(!summary.roots_failed.contains(&Kind::Movies));
    assert_eq!(published_paths(&state_path), vec!["keep.mkv"]);
}

#[test]
fn scan_once_grace_drops_deleted_file_from_nonempty_folder() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a/ep1.mkv"), BIG);
    write_sparse(&movies.join("keep.mkv"), BIG);
    write_text(&movies.join("a/notes.txt"), "keep");
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    std::fs::remove_file(movies.join("a/ep1.mkv")).unwrap();
    let summary = scanner.scan_once();
    assert!(summary.published());
    assert!(!summary.roots_failed.contains(&Kind::Movies));
    assert_eq!(published_paths(&state_path), vec!["keep.mkv"]);
}

#[cfg(unix)]
#[test]
fn scan_once_new_exclusions_apply_with_readable_neighbour() {
    use std::os::unix::fs::PermissionsExt;

    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("keep.mkv"), BIG);
    write_sparse(&movies.join("keep.mp4"), BIG);
    write_sparse(&movies.join("Locked/ep.mkv"), BIG);
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    write_text(&movies.join(".kinoignore"), "*.mkv\n");
    std::fs::set_permissions(
        movies.join("Locked"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    let summary = scanner.scan_once();
    let _ = std::fs::set_permissions(
        movies.join("Locked"),
        std::fs::Permissions::from_mode(0o700),
    );
    assert!(summary.published());
    assert!(!summary.roots_failed.contains(&Kind::Movies));
    assert_eq!(published_paths(&state_path), vec!["keep.mp4"]);
}

#[test]
fn scan_once_grace_zero_drops_missing_records() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a/ep1.mkv"), BIG);
    let (mut scanner, _counters, _stop) =
        build_scanner_with_grace(&movies, &tv, &state_path, ProbeMode::Ok, "", Duration::ZERO);
    assert!(scanner.scan_once().published());
    std::fs::remove_file(movies.join("a/ep1.mkv")).unwrap();
    let summary = scanner.scan_once();
    assert!(summary.published());
    assert!(!summary.roots_failed.contains(&Kind::Movies));
    assert!(published_paths(&state_path).is_empty());
}

#[test]
fn scan_once_grace_ignores_root_without_records() {
    let (_temp, movies, tv, state_path) = fixture();
    std::fs::remove_dir(&tv).unwrap();
    write_sparse(&movies.join("keep.mkv"), BIG);
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    let summary = scanner.scan_once();
    assert!(summary.published());
    assert!(!summary.roots_failed.contains(&Kind::Tv));
}

#[cfg(unix)]
#[test]
fn scan_once_drops_unreadable_folder() {
    use std::os::unix::fs::PermissionsExt;

    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("keep.mkv"), BIG);
    write_sparse(&movies.join("Locked/ep.mkv"), BIG);
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    std::fs::set_permissions(
        movies.join("Locked"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    let summary = scanner.scan_once();
    let _ = std::fs::set_permissions(
        movies.join("Locked"),
        std::fs::Permissions::from_mode(0o700),
    );
    assert!(summary.published());
    assert!(!summary.roots_failed.contains(&Kind::Movies));
    assert_eq!(published_paths(&state_path), vec!["keep.mkv"]);
}

#[cfg(unix)]
#[test]
fn scan_once_locked_root_keeps_records_within_grace() {
    use std::os::unix::fs::PermissionsExt;

    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("keep.mkv"), BIG);
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    std::fs::set_permissions(&movies, std::fs::Permissions::from_mode(0o000)).unwrap();
    let summary = scanner.scan_once();
    let _ = std::fs::set_permissions(&movies, std::fs::Permissions::from_mode(0o700));
    assert!(summary.published());
    assert!(summary.roots_failed.contains(&Kind::Movies));
    assert_eq!(published_paths(&state_path), vec!["keep.mkv"]);
}

#[cfg(unix)]
#[test]
fn retry_drops_failed_file_in_locked_folder() {
    use std::os::unix::fs::PermissionsExt;

    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("keep.mkv"), BIG);
    write_sparse(&movies.join("Locked/ep.mkv"), BIG);
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::FailFirst, "");
    assert!(scanner.scan_once().published());
    std::fs::set_permissions(
        movies.join("Locked"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(80));
    let retry = scanner.retry_failed_probes();
    let _ = std::fs::set_permissions(
        movies.join("Locked"),
        std::fs::Permissions::from_mode(0o700),
    );
    assert!(retry.published());
    assert_eq!(published_paths(&state_path), vec!["keep.mkv"]);
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 2);
}

#[test]
fn failed_probe_retried_alone() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a/ep1.mkv"), BIG);
    write_sparse(&movies.join("a/ep2.mkv"), BIG);
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::FailFirst, "");
    let first = scanner.scan_once();
    assert!(first.published());
    assert_eq!(first.probe_failures, 1);
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 2);
    std::thread::sleep(Duration::from_millis(80));
    let retry = scanner.retry_failed_probes();
    assert!(retry.published());
    assert_eq!(retry.probed, 1);
    assert_eq!(retry.reused, 1);
    assert_eq!(retry.probe_failures, 0);
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 3);
    let state = StateDir::open(&state_path).unwrap();
    let index = state.load_index().unwrap();
    let entry = index.get(Kind::Movies, "a/ep1.mkv").unwrap();
    assert!(matches!(
        state.read_record(entry.offset).unwrap().probe,
        ProbeOutcome::Ok(_)
    ));
}

#[test]
fn deleted_failed_probe_retry_preserves_without_publishing() {
    let (_temp, movies, tv, state_path) = fixture();
    let path = movies.join("a/ep1.mkv");
    write_sparse(&path, BIG);
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::FailFirst, "");
    assert!(scanner.scan_once().published());
    std::fs::remove_file(&path).unwrap();
    std::thread::sleep(Duration::from_millis(80));
    let retry = scanner.retry_failed_probes();
    assert!(!retry.published());
    assert_eq!(retry.preserved, 1);
    assert_eq!(counters.published_calls.load(Ordering::SeqCst), 1);
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 1);
    assert!(!scanner.retry_failed_probes().published());
    assert_eq!(counters.published_calls.load(Ordering::SeqCst), 1);
}

#[cfg(unix)]
#[test]
fn unopenable_failed_probe_retry_preserves_without_publishing() {
    use std::os::unix::fs::PermissionsExt;

    let (_temp, movies, tv, state_path) = fixture();
    let path = movies.join("a/ep1.mkv");
    write_sparse(&path, BIG);
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::FailFirst, "");
    assert!(scanner.scan_once().published());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    std::thread::sleep(Duration::from_millis(80));
    let retry = scanner.retry_failed_probes();
    let immediate = scanner.retry_failed_probes();
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    assert!(!retry.published());
    assert_eq!(retry.preserved, 1);
    assert_eq!(counters.published_calls.load(Ordering::SeqCst), 1);
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 1);
    assert!(!immediate.published());
    assert_eq!(counters.published_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn run_does_not_spin_after_failed_file_is_deleted() {
    let (_temp, movies, tv, state_path) = fixture();
    let path = movies.join("a/ep1.mkv");
    write_sparse(&path, BIG);
    let (mut scanner, counters, stop) = build_scanner_with_retry_timing(
        &movies,
        &tv,
        &state_path,
        ProbeMode::FailFirst,
        "",
        Duration::from_secs(2),
    );
    let handle = std::thread::spawn(move || scanner.run());
    assert!(wait_until(|| counters
        .published_calls
        .load(Ordering::SeqCst)
        >= 1));
    std::fs::remove_file(&path).unwrap();
    std::thread::sleep(Duration::from_millis(3_500));
    let begins = counters.begin_calls.load(Ordering::SeqCst);
    let published = counters.published_calls.load(Ordering::SeqCst);
    let probes = counters.probe_calls.load(Ordering::SeqCst);
    stop.request();
    handle.join().unwrap();
    assert_eq!(begins, 2);
    assert_eq!(published, 1);
    assert_eq!(probes, 1);
}

#[cfg(unix)]
#[test]
fn run_does_not_spin_after_failed_file_becomes_unopenable() {
    use std::os::unix::fs::PermissionsExt;

    let (_temp, movies, tv, state_path) = fixture();
    let path = movies.join("a/ep1.mkv");
    write_sparse(&path, BIG);
    let (mut scanner, counters, stop) = build_scanner_with_retry_timing(
        &movies,
        &tv,
        &state_path,
        ProbeMode::FailFirst,
        "",
        Duration::from_secs(2),
    );
    let handle = std::thread::spawn(move || scanner.run());
    assert!(wait_until(|| counters
        .published_calls
        .load(Ordering::SeqCst)
        >= 1));
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    std::thread::sleep(Duration::from_millis(3_500));
    let begins = counters.begin_calls.load(Ordering::SeqCst);
    let published = counters.published_calls.load(Ordering::SeqCst);
    let probes = counters.probe_calls.load(Ordering::SeqCst);
    stop.request();
    handle.join().unwrap();
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    assert_eq!(begins, 2);
    assert_eq!(published, 1);
    assert_eq!(probes, 1);
}

#[cfg(unix)]
#[test]
fn run_unwritable_state_backs_off_write_retries() {
    use std::os::unix::fs::PermissionsExt;

    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a/ep1.mkv"), BIG);
    let (mut scanner, counters, stop) = build_scanner_with_mtime_interval(
        &movies,
        &tv,
        &state_path,
        ProbeMode::Ok,
        "",
        Duration::from_secs(1),
    );
    std::fs::set_permissions(&state_path, std::fs::Permissions::from_mode(0o000)).unwrap();
    let handle = std::thread::spawn(move || scanner.run());
    let mut attempts = Vec::new();
    let mut seen = 0;
    let deadline = std::time::Instant::now() + Duration::from_millis(3_300);
    while std::time::Instant::now() < deadline && attempts.len() < 3 {
        let count = counters.begin_calls.load(Ordering::SeqCst);
        while seen < count {
            attempts.push(std::time::Instant::now());
            seen += 1;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    stop.request();
    handle.join().unwrap();
    let _ = std::fs::set_permissions(&state_path, std::fs::Permissions::from_mode(0o700));
    assert!(attempts.len() >= 3);
    let first_wait = attempts[1].duration_since(attempts[0]);
    let second_wait = attempts[2].duration_since(attempts[1]);
    assert!(second_wait > first_wait + Duration::from_millis(250));
}

#[test]
fn missing_tv_root_does_not_start_another_pass() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("keep.mkv"), BIG);
    std::fs::remove_dir(&tv).unwrap();
    let (mut scanner, counters, stop) = build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    let handle = std::thread::spawn(move || scanner.run());
    assert!(wait_until(|| counters
        .published_calls
        .load(Ordering::SeqCst)
        >= 1));
    std::thread::sleep(Duration::from_millis(200));
    let begins = counters.begin_calls.load(Ordering::SeqCst);
    stop.request();
    handle.join().unwrap();
    assert_eq!(begins, 1);
}

#[cfg(unix)]
#[test]
fn failed_write_replays_retry_from_the_old_index_and_journal() {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::PermissionsExt;

    let (_temp, movies, tv, state_path) = fixture();
    let path = movies.join("a/ep1.mkv");
    write_sparse(&path, BIG);
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::FailFirst, "");
    assert!(scanner.scan_once().published());
    let metadata = std::fs::metadata(&path).unwrap();
    let mtime_ns = metadata
        .mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(metadata.mtime_nsec());
    let state = StateDir::open(&state_path).unwrap();
    let mut journal = state.journal(2).unwrap();
    journal
        .append(&Record {
            kind: Kind::Movies,
            path: "a/ep1.mkv".to_owned(),
            size: metadata.len(),
            mtime_ns,
            probe: ProbeOutcome::Ok(ProbeMeta::default()),
            ids: ProviderIds {
                imdb: None,
                tmdb: None,
                tvdb: None,
            },
        })
        .unwrap();
    drop(journal);
    drop(state);
    std::thread::sleep(Duration::from_millis(80));
    std::fs::set_permissions(&state_path, std::fs::Permissions::from_mode(0o500)).unwrap();
    let failed_write = scanner.retry_failed_probes();
    assert!(!failed_write.published());
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 1);
    std::fs::set_permissions(&state_path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let retry = scanner.retry_failed_probes();
    assert!(retry.published());
    assert_eq!(retry.reused_from_journal, 1);
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 1);
    assert_eq!(published_paths(&state_path), vec!["a/ep1.mkv"]);
}

#[test]
fn retry_drops_a_newly_excluded_failed_file_without_probing() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a/ep1.mkv"), BIG);
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::FailFirst, "");
    assert!(scanner.scan_once().published());
    write_text(&movies.join(".kinoignore"), "a/ep1.mkv\n");
    std::thread::sleep(Duration::from_millis(80));
    let retry = scanner.retry_failed_probes();
    assert!(retry.published());
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 1);
    assert!(published_paths(&state_path).is_empty());
}

#[test]
fn retry_drops_a_link_to_a_newly_excluded_film() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a/ep1.mkv"), BROKEN);
    std::os::unix::fs::symlink("a/ep1.mkv", movies.join("link.mkv")).unwrap();
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::FailBroken, "");
    assert_eq!(scanner.scan_once().items, 2);
    write_text(&movies.join(".kinoignore"), "a/ep1.mkv\n");
    std::thread::sleep(Duration::from_millis(80));
    assert!(scanner.retry_failed_probes().published());
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 2);
    assert!(published_paths(&state_path).is_empty());
}

#[test]
fn run_loop_detects_new_file_by_mtime_check() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("Show/Season 1/Part A/Deep/ep1.mkv"), BIG);
    let (mut scanner, counters, stop) = build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    let handle = std::thread::spawn(move || scanner.run());
    assert!(wait_until(|| counters
        .published_calls
        .load(Ordering::SeqCst)
        >= 1));
    write_sparse(&movies.join("Show/Season 1/Part A/Deep/ep2.mkv"), BIG);
    assert!(wait_until(|| counters
        .published_calls
        .load(Ordering::SeqCst)
        >= 2));
    stop.request();
    handle.join().unwrap();
}

#[test]
fn run_applies_new_kinoignore_during_failed_probe_retries() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a/ep1.mkv"), BIG);
    write_sparse(&movies.join("keep.mkv"), BIG);
    let (mut scanner, counters, stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::FailFirst, "");
    let handle = std::thread::spawn(move || scanner.run());
    assert!(wait_until(|| counters
        .published_calls
        .load(Ordering::SeqCst)
        >= 1));
    write_text(&movies.join(".kinoignore"), "a/ep1.mkv\n");
    let catalog = state_path.join(CATALOG_FILE);
    assert!(wait_until(|| {
        std::fs::read_to_string(&catalog)
            .map(|contents| !contents.contains("a/ep1.mkv"))
            .unwrap_or(false)
    }));
    stop.request();
    handle.join().unwrap();
    assert_eq!(published_paths(&state_path), vec!["keep.mkv"]);
}

#[test]
fn probe_yields_to_streams() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a/ep1.mkv"), BIG);
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    counters.transfers.store(1, Ordering::SeqCst);
    let transfers = Arc::clone(&counters.transfers);
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        transfers.store(0, Ordering::SeqCst);
    });
    let started = std::time::Instant::now();
    let summary = scanner.scan_once();
    releaser.join().unwrap();
    assert!(summary.published());
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 1);
    assert!(started.elapsed() >= Duration::from_millis(150));
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn run_publishes_nothing_until_a_late_root_is_mounted() {
    let (_temp, movies, tv, state_path) = fixture();
    std::fs::remove_dir(&movies).unwrap();
    std::fs::remove_dir(&tv).unwrap();
    let (mut scanner, counters, stop) = build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    let handle = std::thread::spawn(move || scanner.run());
    assert!(wait_until(
        || counters.begin_calls.load(Ordering::SeqCst) >= 2
    ));
    assert_eq!(counters.published_calls.load(Ordering::SeqCst), 0);
    assert!(!state_path.join(CATALOG_FILE).exists());
    assert!(!state_path.join(PUBLISH_FILE).exists());
    write_sparse(&movies.join("a/ep1.mkv"), BIG);
    write_sparse(&tv.join("show/ep1.mkv"), BIG);
    assert!(wait_until(|| published_calls_reach(&counters, 1)
        && std::fs::read_to_string(state_path.join(CATALOG_FILE))
            .is_ok_and(
                |catalog| catalog.contains("a/ep1.mkv") && catalog.contains("show/ep1.mkv")
            )));
    stop.request();
    handle.join().unwrap();
}

#[test]
fn waiting_for_the_first_mount_survives_an_empty_saved_catalog() {
    let (_temp, movies, tv, state_path) = fixture();
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    drop(scanner);
    std::fs::remove_dir(&movies).unwrap();
    std::fs::remove_dir(&tv).unwrap();
    let (mut restarted, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    let waiting = restarted.scan_once();
    assert!(!waiting.published());
    assert_eq!(waiting.roots_failed, Kind::ALL.to_vec());
}

#[test]
fn mtime_check_notices_a_root_mounted_after_the_scan() {
    let (_temp, movies, tv, state_path) = fixture();
    std::fs::remove_dir(&tv).unwrap();
    write_sparse(&movies.join("keep.mkv"), BIG);
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    assert!(!scanner.mtime_changed());
    write_sparse(&tv.join("show/ep1.mkv"), BIG);
    assert!(scanner.mtime_changed());
    assert!(scanner.scan_once().published());
    assert_eq!(
        published_paths(&state_path),
        vec!["keep.mkv", "show/ep1.mkv"]
    );
    assert!(!scanner.mtime_changed());
}

#[test]
fn mtime_check_notices_a_root_back_after_its_grace() {
    let (temp, movies, tv, state_path) = fixture();
    let away = temp.path().join("away");
    write_sparse(&movies.join("a/ep1.mkv"), BIG);
    write_sparse(&tv.join("show/ep1.mkv"), BIG);
    let (mut scanner, _counters, _stop) = build_scanner_with_grace(
        &movies,
        &tv,
        &state_path,
        ProbeMode::Ok,
        "",
        Duration::from_millis(500),
    );
    assert!(scanner.scan_once().published());
    std::fs::rename(&movies, &away).unwrap();
    assert!(scanner.mtime_changed());
    assert_eq!(scanner.scan_once().preserved, 1);
    std::thread::sleep(Duration::from_millis(600));
    assert!(scanner.scan_once().published());
    assert_eq!(published_paths(&state_path), vec!["show/ep1.mkv"]);
    assert!(!scanner.mtime_changed());
    std::fs::rename(&away, &movies).unwrap();
    assert!(scanner.mtime_changed());
    assert!(scanner.scan_once().published());
    assert_eq!(
        published_paths(&state_path),
        vec!["a/ep1.mkv", "show/ep1.mkv"]
    );
}

#[test]
fn grace_of_an_empty_mount_point_ends() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("ep1.mkv"), BIG);
    let (mut scanner, _counters, _stop) = build_scanner_with_grace(
        &movies,
        &tv,
        &state_path,
        ProbeMode::Ok,
        "",
        Duration::from_secs(2),
    );
    assert!(scanner.scan_once().published());
    std::fs::remove_file(movies.join("ep1.mkv")).unwrap();
    write_text(&movies.join(".DS_Store"), "x");
    std::fs::create_dir_all(movies.join("@eaDir/ep1.mkv")).unwrap();
    assert_eq!(scanner.scan_once().roots_failed, vec![Kind::Movies]);
    assert_eq!(published_paths(&state_path), vec!["ep1.mkv"]);
    assert!(!scanner.scan_once().published());
    std::thread::sleep(Duration::from_millis(2_100));
    let summary = scanner.scan_once();
    assert!(summary.roots_failed.is_empty());
    assert!(published_paths(&state_path).is_empty());
}

#[cfg(unix)]
#[test]
fn kept_root_leaves_the_published_bytes_alone() {
    let (_temp, movies, tv, state_path) = fixture();
    for index in 0..20 {
        write_sparse(&movies.join(format!("film-{index}.mkv")), BIG);
    }
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    let before = std::fs::read(state_path.join(PUBLISH_FILE)).unwrap();
    set_mode(&movies, 0o000);
    let summary = scanner.scan_once();
    set_mode(&movies, 0o700);
    assert_eq!(summary.preserved, 20);
    assert_eq!(
        std::fs::read(state_path.join(PUBLISH_FILE)).unwrap(),
        before
    );
    assert!(scanner.mtime_changed());
}

#[test]
fn library_hidden_by_exclude_dirs_leaves_at_once() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("Films/a/ep1.mkv"), BIG);
    write_sparse(&tv.join("show/ep1.mkv"), BIG);
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    drop(scanner);
    std::fs::rename(movies.join("Films"), movies.join("Private")).unwrap();
    let (mut restarted, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "private");
    let summary = restarted.scan_once();
    assert!(summary.published());
    assert!(summary.roots_failed.is_empty());
    assert_eq!(published_paths(&state_path), vec!["show/ep1.mkv"]);
}

#[test]
fn library_hidden_by_kinoignore_leaves_at_once() {
    for (ignore_path, contents) in [
        (".kinoignore", "*\n"),
        (".kinoignore", "films\n"),
        ("Films/.kinoignore", ""),
        ("Films/.kinoignore", "ep1.mkv\n"),
    ] {
        let (_temp, movies, tv, state_path) = fixture();
        write_sparse(&movies.join("Films/ep1.mkv"), BIG);
        let (mut scanner, _counters, _stop) =
            build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
        assert!(scanner.scan_once().published());
        write_text(&movies.join(ignore_path), contents);
        let summary = scanner.scan_once();
        assert!(summary.published());
        assert!(summary.roots_failed.is_empty());
        assert!(published_paths(&state_path).is_empty());
    }
}

#[test]
fn kinoignore_applies_to_the_kept_records_of_an_empty_root() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("Films/ep1.mkv"), BIG);
    write_sparse(&movies.join("Other/ep2.mkv"), BIG);
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    std::fs::remove_file(movies.join("Films/ep1.mkv")).unwrap();
    std::fs::remove_file(movies.join("Other/ep2.mkv")).unwrap();
    write_text(&movies.join(".kinoignore"), "films\n");
    let summary = scanner.scan_once();
    assert_eq!(summary.roots_failed, vec![Kind::Movies]);
    assert_eq!(published_paths(&state_path), vec!["Other/ep2.mkv"]);
}

#[test]
fn hidden_folder_triggers_no_scan_until_its_kinoignore_changes() {
    let (_temp, movies, tv, state_path) = fixture();
    let busy = movies.join("Busy");
    write_sparse(&movies.join("keep.mkv"), BIG);
    write_sparse(&busy.join("ep1.mkv"), BIG);
    write_text(&busy.join(".kinoignore"), "");
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    std::thread::sleep(Duration::from_millis(20));
    write_sparse(&busy.join("ep2.mkv"), BIG);
    assert!(!scanner.mtime_changed());
    write_text(&busy.join(".kinoignore"), "ep1.mkv\n");
    assert!(scanner.mtime_changed());
    assert!(scanner.scan_once().published());
    assert_eq!(
        published_paths(&state_path),
        vec!["Busy/ep2.mkv", "keep.mkv"]
    );
    write_text(&busy.join(".kinoignore"), "");
    assert!(scanner.scan_once().published());
    assert!(!scanner.mtime_changed());
    std::fs::remove_file(busy.join(".kinoignore")).unwrap();
    assert!(scanner.mtime_changed());
}

#[cfg(unix)]
#[test]
fn mtime_check_notices_a_folder_that_can_be_read_again() {
    let (_temp, movies, tv, state_path) = fixture();
    let locked = movies.join("Locked");
    let hidden = movies.join("Hidden");
    write_sparse(&movies.join("keep.mkv"), BIG);
    write_sparse(&locked.join("ep.mkv"), BIG);
    write_sparse(&hidden.join("ep.mkv"), BIG);
    write_text(&hidden.join(".kinoignore"), "# nothing\n");
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    for path in [&locked, &hidden.join(".kinoignore")] {
        set_mode(path, 0o000);
        assert!(scanner.scan_once().published());
        let still_locked = scanner.mtime_changed();
        set_mode(path, 0o700);
        assert!(!still_locked);
        assert!(scanner.mtime_changed());
        assert!(scanner.scan_once().published());
        assert_eq!(
            published_paths(&state_path),
            vec!["Hidden/ep.mkv", "Locked/ep.mkv", "keep.mkv"]
        );
        assert!(!scanner.mtime_changed());
    }
}

#[cfg(unix)]
#[test]
fn file_that_cannot_be_opened_leaves_and_comes_back() {
    let (_temp, movies, tv, state_path) = fixture();
    let locked = movies.join("locked.mkv");
    write_sparse(&movies.join("keep.mkv"), BIG);
    write_sparse(&locked, BIG);
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    set_mode(&locked, 0o000);
    let summary = scanner.scan_once();
    let still_locked = scanner.mtime_changed();
    set_mode(&locked, 0o600);
    assert!(summary.published());
    assert_eq!((summary.items, summary.scan_errors), (1, 1));
    assert_eq!(published_paths(&state_path), vec!["keep.mkv"]);
    assert!(!still_locked);
    assert!(scanner.mtime_changed());
    assert!(scanner.scan_once().published());
    assert_eq!(published_paths(&state_path), vec!["keep.mkv", "locked.mkv"]);
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 3);
}

#[cfg(unix)]
#[test]
fn journaled_file_that_cannot_be_opened_is_left_out() {
    let (_temp, movies, tv, state_path) = fixture();
    for name in ["a.mkv", "b.mkv", "c.mkv", "d.mkv"] {
        write_sparse(&movies.join(name), BIG);
    }
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::StopAfterThird, "");
    assert!(scanner.scan_once().aborted());
    drop(scanner);
    set_mode(&movies.join("a.mkv"), 0o000);
    let (mut resumed, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    let summary = resumed.scan_once();
    assert_eq!((summary.reused_from_journal, summary.scan_errors), (2, 1));
    assert_eq!(
        published_paths(&state_path),
        vec!["b.mkv", "c.mkv", "d.mkv"]
    );
}

#[cfg(unix)]
#[test]
fn walk_counts_what_it_could_not_examine() {
    use std::os::unix::fs::symlink;

    let (temp, movies, _tv, _state) = fixture();
    let errors = || {
        let root = MediaRoot::open(Kind::Movies, &movies).unwrap();
        walk(&root, &[]).counts.scan_errors
    };
    write_sparse(&movies.join("Store/deep/film.mkv"), BIG);
    write_sparse(&temp.path().join("outside.mkv"), BIG);
    symlink("gone.mkv", movies.join("broken.mkv")).unwrap();
    symlink("loop.mkv", movies.join("loop.mkv")).unwrap();
    symlink("../outside.mkv", movies.join("escape.mkv")).unwrap();
    symlink(movies.join("Store"), movies.join("absolute.mkv")).unwrap();
    symlink("Store/deep/film.mkv", movies.join("link.mkv")).unwrap();
    assert_eq!(errors(), 0);
    write_text(&movies.join("Store/.kinoignore"), "nothing\n");
    assert_eq!(errors(), 0);
    set_mode(&movies.join("Store/.kinoignore"), 0o000);
    assert_eq!(errors(), 1);
    std::fs::remove_file(movies.join("Store/.kinoignore")).unwrap();
    std::fs::create_dir(movies.join("Store/.kinoignore")).unwrap();
    assert_eq!(errors(), 1);
    std::fs::remove_dir(movies.join("Store/.kinoignore")).unwrap();
    set_mode(&movies.join("Store/deep"), 0o000);
    let locked = errors();
    set_mode(&movies.join("Store/deep"), 0o700);
    assert_eq!(locked, 2);
}

#[cfg(unix)]
#[test]
fn file_dropped_by_a_retry_comes_back_with_its_folder() {
    let (_temp, movies, tv, state_path) = fixture();
    let locked = movies.join("Locked");
    write_sparse(&movies.join("keep.mkv"), BIG);
    write_sparse(&locked.join("ep.mkv"), BROKEN);
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::FailBroken, "");
    assert!(scanner.scan_once().published());
    std::thread::sleep(Duration::from_millis(80));
    set_mode(&locked, 0o000);
    let retry = scanner.retry_failed_probes();
    let still_locked = scanner.mtime_changed();
    set_mode(&locked, 0o700);
    assert!(retry.published());
    assert!(!still_locked);
    assert_eq!(published_paths(&state_path), vec!["keep.mkv"]);
    assert!(scanner.mtime_changed());
    assert!(scanner.scan_once().published());
    assert_eq!(
        published_paths(&state_path),
        vec!["Locked/ep.mkv", "keep.mkv"]
    );
}

#[cfg(unix)]
#[test]
fn every_pass_tells_whether_it_completed() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a.mkv"), BROKEN);
    let (mut scanner, counters, stop) = build_scanner_with_retry_timing(
        &movies,
        &tv,
        &state_path,
        ProbeMode::FailBroken,
        "",
        Duration::from_secs(2),
    );
    let ended = || std::mem::take(&mut *counters.ended.lock().unwrap());
    set_mode(&state_path, 0o500);
    scanner.scan_once();
    set_mode(&state_path, 0o700);
    assert_eq!(ended(), vec![false]);
    assert!(scanner.scan_once().published());
    assert_eq!(ended(), vec![true]);
    assert!(!scanner.scan_once().published());
    assert_eq!(ended(), vec![true]);
    assert_eq!(scanner.retry_failed_probes().found, 0);
    assert!(ended().is_empty());
    std::thread::sleep(Duration::from_millis(2_100));
    assert_eq!(scanner.retry_failed_probes().found, 1);
    assert_eq!(ended(), vec![true]);
    stop.request();
    assert!(scanner.scan_once().aborted());
    assert!(ended().is_empty());
}

#[cfg(unix)]
#[test]
fn unopenable_videos_do_not_keep_a_saved_empty_catalog_unconfirmed() {
    let (_temp, movies, tv, state_path) = fixture();
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    drop(scanner);
    let locked = movies.join("locked.mkv");
    write_sparse(&locked, BIG);
    set_mode(&locked, 0o000);
    let (mut restarted, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    let summary = restarted.scan_once();
    set_mode(&locked, 0o600);
    assert_eq!((summary.found, summary.items), (1, 0));
    assert_eq!(*counters.ended.lock().unwrap(), vec![true]);
}

#[test]
fn aborted_pass_is_not_a_completed_one() {
    let (_temp, movies, tv, state_path) = fixture();
    for name in ["a.mkv", "b.mkv", "c.mkv", "d.mkv"] {
        write_sparse(&movies.join(name), BIG);
    }
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::StopAfterThird, "");
    assert!(scanner.scan_once().aborted());
    assert_eq!(*counters.ended.lock().unwrap(), vec![false]);
}

#[test]
fn restart_without_any_mount_keeps_the_saved_catalog_unconfirmed() {
    let (temp, movies, tv, state_path) = fixture();
    let away = temp.path().join("away");
    write_sparse(&movies.join("a.mkv"), BIG);
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    drop(scanner);
    std::fs::rename(&movies, &away).unwrap();
    std::fs::remove_dir(&tv).unwrap();
    let (mut restarted, counters, _stop) = build_scanner_with_grace(
        &movies,
        &tv,
        &state_path,
        ProbeMode::Ok,
        "",
        Duration::from_millis(500),
    );
    let waiting = restarted.scan_once();
    assert!(!waiting.published());
    assert_eq!(waiting.roots_failed, Kind::ALL.to_vec());
    assert_eq!(published_paths(&state_path), vec!["a.mkv"]);
    std::thread::sleep(Duration::from_millis(600));
    assert!(!restarted.scan_once().published());
    assert_eq!(*counters.ended.lock().unwrap(), vec![false, false]);
}

#[cfg(target_os = "linux")]
fn refuse_system_call(number: i64, error: i32) {
    use seccompiler::{SeccompAction, SeccompFilter};

    let filter: seccompiler::BpfProgram = SeccompFilter::new(
        [(number, Vec::new())].into_iter().collect(),
        SeccompAction::Allow,
        SeccompAction::Errno(error as u32),
        std::env::consts::ARCH.try_into().unwrap(),
    )
    .unwrap()
    .try_into()
    .unwrap();
    seccompiler::apply_filter(&filter).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn system_call_filter_of_an_old_docker_does_not_empty_the_list() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a.mkv"), BIG);
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    let summary = std::thread::spawn(move || {
        refuse_system_call(libc::SYS_faccessat2, libc::EPERM);
        let refused = rustix::fs::accessat(
            rustix::fs::CWD,
            "/",
            rustix::fs::Access::READ_OK,
            rustix::fs::AtFlags::EACCESS,
        );
        assert_eq!(refused, Err(rustix::io::Errno::PERM));
        scanner.scan_once()
    })
    .join()
    .unwrap();
    assert_eq!((summary.items, summary.scan_errors), (1, 0));
    assert_eq!(published_paths(&state_path), vec!["a.mkv"]);
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn failed_films_are_retried_together() {
    let retry_time = Duration::from_secs(2);
    let first_retry = |scanner: &mut Scanner| {
        let mut found = 0;
        assert!(wait_until(|| {
            let summary = scanner.retry_failed_probes();
            found = summary.found;
            found > 0
        }));
        found
    };
    let (_temp, movies, tv, state_path) = fixture();
    for name in ["a.mkv", "b.mkv", "c.mkv"] {
        write_sparse(&movies.join(name), BIG);
    }
    let build =
        |mode| build_scanner_with_retry_timing(&movies, &tv, &state_path, mode, "", retry_time);
    let (mut scanner, _counters, _stop) = build(ProbeMode::SlowFail);
    assert_eq!(scanner.scan_once().probe_failures, 3);
    let (mut restarted, _counters, _stop) = build(ProbeMode::SlowFail);
    assert_eq!(restarted.scan_once().reused, 3);
    assert_eq!(first_retry(&mut scanner), 3);
    drop(scanner);
    assert_eq!(first_retry(&mut restarted), 3);
    drop(restarted);

    std::thread::sleep(retry_time + Duration::from_secs(1));
    let (mut updated, counters, _stop) = build(ProbeMode::Slow);
    assert_eq!(updated.scan_once().reused, 3);
    let retry = updated.retry_failed_probes();
    assert_eq!((retry.probed, retry.published()), (3, true));
    assert_eq!(updated.retry_failed_probes().found, 0);
    assert_eq!(counters.published_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn rule_added_while_probing_hides_its_films_before_the_list_is_written() {
    for retrying in [false, true] {
        let (_temp, movies, tv, state_path) = fixture();
        write_sparse(&movies.join("Films/secret.mkv"), BIG);
        write_sparse(&movies.join("open.mkv"), BIG);
        let mode = if retrying {
            ProbeMode::SlowFail
        } else {
            ProbeMode::Slow
        };
        let (mut scanner, counters, _stop) = build_scanner(&movies, &tv, &state_path, mode, "");
        if retrying {
            assert!(scanner.scan_once().published());
            std::thread::sleep(Duration::from_millis(80));
        }
        let probes = counters.probe_calls.load(Ordering::SeqCst);
        let passes = counters.begin_calls.load(Ordering::SeqCst);
        let handle = std::thread::spawn(move || {
            if retrying {
                scanner.retry_failed_probes()
            } else {
                scanner.scan_once()
            }
        });
        assert!(wait_until(
            || counters.probe_calls.load(Ordering::SeqCst) > probes
        ));
        write_text(&movies.join(".kinoignore"), "films\n");
        let summary = handle.join().unwrap();
        assert!(summary.published() && summary.completed());
        assert_eq!(published_paths(&state_path), vec!["open.mkv"]);
        assert_eq!(
            counters.published_calls.load(Ordering::SeqCst),
            1 + usize::from(retrying)
        );
        assert_eq!(counters.probe_calls.load(Ordering::SeqCst), probes + 2);
        assert_eq!(counters.begin_calls.load(Ordering::SeqCst), passes + 1);
    }
}

#[test]
fn rules_of_a_library_folder_replaced_during_the_scan_count() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a.mkv"), BIG);
    write_sparse(&movies.join("b.mkv"), BIG);
    write_sparse(&tv.join("old.mkv"), BIG);
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Slow, "");
    assert!(scanner.scan_once().published());
    write_sparse(&tv.join("new.mkv"), BIG);
    let probes = counters.probe_calls.load(Ordering::SeqCst);
    let handle = std::thread::spawn(move || scanner.scan_once());
    assert!(wait_until(
        || counters.probe_calls.load(Ordering::SeqCst) > probes
    ));
    std::fs::rename(&movies, movies.with_extension("old")).unwrap();
    std::fs::create_dir(&movies).unwrap();
    write_text(&movies.join(".kinoignore"), "a.mkv\n");
    assert!(handle.join().unwrap().published());
    assert_eq!(
        published_paths(&state_path),
        vec!["b.mkv", "new.mkv", "old.mkv"]
    );
}

#[test]
fn library_that_vanishes_before_its_files_are_opened_keeps_its_films() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("disk/a.mkv"), BIG);
    write_sparse(&movies.join("disk/z.mkv"), BIG);
    write_sparse(&tv.join("old.mkv"), BIG);
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Slow, "");
    assert!(scanner.scan_once().published());
    write_sparse(&movies.join("disk/m.mkv"), BIG);
    let probes = counters.probe_calls.load(Ordering::SeqCst);
    let films = vec!["disk/a.mkv", "disk/m.mkv", "disk/z.mkv", "old.mkv"];
    std::thread::scope(|scope| {
        let pass = scope.spawn(|| scanner.scan_once());
        assert!(wait_until(
            || counters.probe_calls.load(Ordering::SeqCst) > probes
        ));
        std::fs::remove_dir_all(movies.join("disk")).unwrap();
        let summary = pass.join().unwrap();
        assert!(summary.completed() && summary.published());
    });
    assert_eq!(published_paths(&state_path), films);
    assert!(scanner.scan_once().completed());
    assert_eq!(published_paths(&state_path), films);
}

#[test]
fn rule_added_while_the_disk_vanishes_hides_only_its_own_films() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("disk/Old/x.mkv"), BIG);
    write_sparse(&movies.join("disk/a.mkv"), BIG);
    write_sparse(&tv.join("old.mkv"), BIG);
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Slow, "");
    assert!(scanner.scan_once().published());
    write_sparse(&tv.join("new.mkv"), BIG);
    let probes = counters.probe_calls.load(Ordering::SeqCst);
    let handle = std::thread::spawn(move || scanner.scan_once());
    assert!(wait_until(
        || counters.probe_calls.load(Ordering::SeqCst) > probes
    ));
    write_text(&movies.join(".kinoignore"), "Old\n");
    std::fs::remove_dir_all(movies.join("disk")).unwrap();
    assert!(handle.join().unwrap().published());
    assert_eq!(
        published_paths(&state_path),
        vec!["disk/a.mkv", "new.mkv", "old.mkv"]
    );
}

#[cfg(unix)]
#[test]
fn unreadable_library_and_a_changing_one_take_a_single_pass() {
    for (locked, before_the_pass) in [("", true), ("Films", true), ("", false), ("Films", false)] {
        let (_temp, movies, tv, state_path) = fixture();
        write_sparse(&movies.join("Films/2020/a.mkv"), BIG);
        write_sparse(&movies.join("Films/b.mkv"), BIG);
        write_sparse(&tv.join("old.mkv"), BIG);
        let (mut scanner, counters, _stop) =
            build_scanner(&movies, &tv, &state_path, ProbeMode::Slow, "");
        assert!(scanner.scan_once().published());
        write_sparse(&tv.join("new.mkv"), BIG);
        let locked = movies.join(locked);
        if before_the_pass {
            set_mode(&locked, 0o000);
        }
        let probes = counters.probe_calls.load(Ordering::SeqCst);
        let handle = std::thread::spawn(move || scanner.scan_once());
        assert!(wait_until(
            || counters.probe_calls.load(Ordering::SeqCst) > probes
        ));
        set_mode(&locked, 0o000);
        std::fs::create_dir(tv.join("downloading")).unwrap();
        let summary = handle.join().unwrap();
        set_mode(&locked, 0o700);
        assert!(summary.completed() && summary.published());
        assert_eq!(summary.preserved, 2 * usize::from(before_the_pass));
        assert_eq!(counters.begin_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            published_paths(&state_path),
            vec!["Films/2020/a.mkv", "Films/b.mkv", "new.mkv", "old.mkv"]
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn folder_that_opens_but_cannot_be_listed_takes_a_single_pass() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a.mkv"), BIG);
    write_sparse(&tv.join("b.mkv"), BIG);
    let (mut scanner, counters, stop) = build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    std::os::unix::fs::symlink(".kinoignore", movies.join(".kinoignore")).unwrap();
    let handle = std::thread::spawn(move || {
        refuse_system_call(libc::SYS_getdents64, libc::EIO);
        assert!(std::fs::read_dir("/").unwrap().next().unwrap().is_err());
        scanner.scan_once()
    });
    wait_until(|| handle.is_finished() || counters.begin_calls.load(Ordering::SeqCst) > 5);
    stop.request();
    let summary = handle.join().unwrap();
    assert_eq!(counters.begin_calls.load(Ordering::SeqCst), 2);
    assert!(summary.completed());
    assert_eq!(summary.preserved, 2);
    assert_eq!(published_paths(&state_path), vec!["a.mkv", "b.mkv"]);
}

#[cfg(unix)]
#[test]
fn failed_write_does_not_restart_the_grace_time() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a.mkv"), BIG);
    write_sparse(&tv.join("b.mkv"), BIG);
    let (mut scanner, _counters, _stop) = build_scanner_with_grace(
        &movies,
        &tv,
        &state_path,
        ProbeMode::Ok,
        "",
        Duration::from_secs(1),
    );
    assert!(scanner.scan_once().published());
    std::fs::remove_file(movies.join("a.mkv")).unwrap();
    for _at_its_start_and_at_its_end in 0..2 {
        set_mode(&state_path, 0o500);
        let failed = scanner.scan_once();
        set_mode(&state_path, 0o700);
        assert!(!failed.completed());
        std::thread::sleep(Duration::from_millis(1_100));
    }
    assert!(scanner.scan_once().published());
    assert_eq!(published_paths(&state_path), vec!["b.mkv"]);
}

#[test]
fn film_removed_while_probing_is_left_out_but_a_vanished_library_is_not() {
    for whole_library in [false, true] {
        let (_temp, movies, tv, state_path) = fixture();
        write_sparse(&movies.join("a.mkv"), BIG);
        write_sparse(&movies.join("b.mkv"), BIG);
        write_sparse(&tv.join("c.mkv"), BIG);
        let (mut scanner, counters, _stop) =
            build_scanner(&movies, &tv, &state_path, ProbeMode::Slow, "");
        let handle = std::thread::spawn(move || scanner.scan_once());
        assert!(wait_until(
            || counters.probe_calls.load(Ordering::SeqCst) == 3
        ));
        std::fs::create_dir(movies.join(".private")).unwrap();
        std::fs::rename(movies.join("a.mkv"), movies.join(".private/a.mkv")).unwrap();
        if whole_library {
            std::fs::remove_file(movies.join("b.mkv")).unwrap();
        }
        let summary = handle.join().unwrap();
        assert!(summary.published() && summary.changed_meanwhile());
        assert_eq!(counters.begin_calls.load(Ordering::SeqCst), 1);
        let expected = if whole_library {
            vec!["a.mkv", "b.mkv", "c.mkv"]
        } else {
            vec!["b.mkv", "c.mkv"]
        };
        assert_eq!(published_paths(&state_path), expected);
    }
}

#[cfg(unix)]
#[test]
fn films_come_back_when_a_kinoignore_that_failed_late_can_be_read_again() {
    let (_temp, movies, tv, state_path) = fixture();
    for film in ["Films/a.mkv", "Films/b.mkv", "locked.mkv", "z.mkv"] {
        write_sparse(&movies.join(film), BIG);
    }
    let rules = movies.join("Films/.kinoignore");
    write_text(&rules, "other\n");
    let config = make_config(&movies, &tv, &state_path, "");
    let (mut ctx, _counters, _stop) = scan_ctx(config, ProbeMode::Ok);
    let fails = Arc::new(AtomicBool::new(false));
    let (failing, wanted) = (rules.clone(), Arc::clone(&fails));
    ctx.provider_ids = Box::new(move |_, _, _| {
        if wanted.load(Ordering::SeqCst) {
            set_mode(&failing, 0o000);
        }
        FilmNumbers::default()
    });
    let mut scanner = Scanner::new(ctx);
    assert!(scanner.scan_once().published());
    set_mode(&movies.join("locked.mkv"), 0o000);
    fails.store(true, Ordering::SeqCst);
    assert!(scanner.scan_once().published());
    fails.store(false, Ordering::SeqCst);
    assert_eq!(published_paths(&state_path), vec!["z.mkv"]);
    assert!(!scanner.mtime_changed());
    set_mode(&rules, 0o600);
    assert!(scanner.mtime_changed());
    assert!(scanner.scan_once().published());
    assert_eq!(
        published_paths(&state_path),
        vec!["Films/a.mkv", "Films/b.mkv", "z.mkv"]
    );
    assert!(!scanner.mtime_changed());
}

#[cfg(unix)]
#[test]
fn films_come_back_when_a_kinoignore_that_failed_in_a_retry_can_be_read_again() {
    for (broken, left) in [("Films/b.mkv", None), ("Locked/b.mkv", Some("Locked"))] {
        let (_temp, movies, tv, state_path) = fixture();
        write_sparse(&movies.join("Films/a.mkv"), BIG);
        write_sparse(&movies.join(broken), BROKEN);
        let rules = movies.join("Films/.kinoignore");
        write_text(&rules, "other\n");
        let (mut scanner, _counters, _stop) =
            build_scanner(&movies, &tv, &state_path, ProbeMode::FailBroken, "");
        assert!(scanner.scan_once().published());
        set_mode(&rules, 0o000);
        if let Some(folder) = left {
            set_mode(&movies.join(folder), 0o000);
        }
        std::thread::sleep(Duration::from_millis(80));
        assert!(scanner.retry_failed_probes().published());
        let hidden = left.map_or(broken, |_| "Films/a.mkv");
        assert!(!published_paths(&state_path).contains(&hidden.to_owned()));
        assert!(!scanner.mtime_changed());
        set_mode(&rules, 0o600);
        assert!(scanner.mtime_changed(), "{broken}");
        if let Some(folder) = left {
            set_mode(&movies.join(folder), 0o700);
        }
        scanner.scan_once();
        assert_eq!(published_paths(&state_path), vec!["Films/a.mkv", broken]);
    }
}

#[test]
fn other_change_while_probing_does_not_hold_the_list_back() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a.mkv"), BIG);
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Slow, "");
    let handle = std::thread::spawn(move || scanner.scan_once());
    assert!(wait_until(
        || counters.probe_calls.load(Ordering::SeqCst) > 0
    ));
    write_sparse(&movies.join("b.mkv"), BIG);
    let summary = handle.join().unwrap();
    assert!(summary.published() && summary.changed_meanwhile());
    assert_eq!(published_paths(&state_path), vec!["a.mkv"]);
}

#[test]
fn list_lost_by_a_failed_write_is_written_again_without_a_change() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a.mkv"), BIG);
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    write_sparse(&movies.join("b.mkv"), BIG);
    std::fs::remove_file(state_path.join(PUBLISH_META_FILE)).unwrap();
    std::fs::create_dir(state_path.join(PUBLISH_META_FILE)).unwrap();
    assert!(!scanner.scan_once().completed());
    std::fs::remove_dir(state_path.join(PUBLISH_META_FILE)).unwrap();
    std::fs::remove_file(movies.join("b.mkv")).unwrap();
    assert!(scanner.scan_once().published());
    assert_eq!(published_paths(&state_path), vec!["a.mkv"]);
    assert!(!scanner.scan_once().published());
}

#[test]
fn pass_is_not_complete_while_no_list_can_be_sent() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a.mkv"), BIG);
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    drop(scanner);
    std::fs::remove_file(state_path.join(PUBLISH_META_FILE)).unwrap();
    std::fs::create_dir(state_path.join(PUBLISH_META_FILE)).unwrap();
    let (mut restarted, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(!restarted.scan_once().completed());
    std::fs::remove_dir(state_path.join(PUBLISH_META_FILE)).unwrap();
    assert!(restarted.scan_once().published());
}

#[test]
fn stop_during_a_probe_is_no_failure_of_the_film() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a.mkv"), BIG);
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::StopAndFail, "");
    let stopped = scanner.scan_once();
    assert!(stopped.aborted());
    assert_eq!(stopped.probe_failures, 0);
    drop(scanner);
    let (mut restarted, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    let summary = restarted.scan_once();
    assert_eq!((summary.probed, summary.probe_failures), (1, 0));
}

#[test]
fn restart_retries_a_failed_probe_of_the_last_run() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a.mkv"), BIG);
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::FailFirst, "");
    assert_eq!(scanner.scan_once().probe_failures, 1);
    drop(scanner);
    std::thread::sleep(Duration::from_millis(1_100));
    let (mut restarted, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert_eq!(restarted.scan_once().reused, 1);
    assert!(restarted.retry_failed_probes().published());
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 1);
}

#[cfg(unix)]
#[test]
fn restart_leaves_out_a_root_it_has_never_read_and_keeps_its_probes() {
    for case in ["missing", "empty", "unreadable"] {
        let (temp, movies, tv, state_path) = fixture();
        let away = temp.path().join("away");
        write_sparse(&movies.join("a.mkv"), BIG);
        write_sparse(&movies.join("broken.mkv"), BROKEN);
        write_sparse(&tv.join("show/ep1.mkv"), BIG);
        let (mut scanner, _counters, _stop) =
            build_scanner(&movies, &tv, &state_path, ProbeMode::FailBroken, "");
        assert!(scanner.scan_once().published());
        drop(scanner);
        match case {
            "unreadable" => set_mode(&tv, 0o000),
            _ => std::fs::rename(&tv, &away).unwrap(),
        }
        if case == "empty" {
            std::fs::create_dir(&tv).unwrap();
        }
        let (mut restarted, counters, _stop) =
            build_scanner(&movies, &tv, &state_path, ProbeMode::FailBroken, "");
        let first = restarted.scan_once();
        std::thread::sleep(Duration::from_millis(1_100));
        let retry = restarted.retry_failed_probes();
        let second = restarted.scan_once();
        match case {
            "unreadable" => set_mode(&tv, 0o700),
            "empty" => std::fs::remove_dir(&tv).unwrap(),
            _ => {}
        }
        assert!(first.published(), "{case}");
        assert!(retry.completed() && second.completed(), "{case}");
        assert_eq!((first.preserved, second.preserved), (0, 0), "{case}");
        let list = std::fs::read_to_string(state_path.join(PUBLISH_FILE)).unwrap();
        assert!(
            list.contains("a.mkv") && !list.contains("ep1.mkv"),
            "{case}"
        );

        if case != "unreadable" {
            std::fs::rename(&away, &tv).unwrap();
        }
        let probes = counters.probe_calls.load(Ordering::SeqCst);
        assert!(restarted.mtime_changed(), "{case}");
        let back = restarted.scan_once();
        assert_eq!((back.items, back.reused_from_journal), (3, 1), "{case}");
        assert_eq!(counters.probe_calls.load(Ordering::SeqCst), probes);
        assert!(!state_path.join(JOURNAL_FILE).exists(), "{case}");
    }
}

#[test]
fn name_with_a_backslash_is_never_opened_under_another_path() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("keep.mkv"), BIG);
    write_sparse(&movies.join("Private/film.mkv"), BIG);
    write_sparse(&movies.join("Private\\film.mkv"), BIG);
    write_sparse(&movies.join("Other\\Folder/film.mkv"), BIG);
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "/private");
    let summary = scanner.scan_once();
    assert_eq!((summary.found, summary.scan_errors), (1, 0));
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 1);
    assert_eq!(published_paths(&state_path), vec!["keep.mkv"]);
    assert!(!scanner.mtime_changed());

    let root = MediaRoot::open(Kind::Movies, &movies).unwrap();
    let mut reasons = Vec::new();
    let mut note = |path: &Path, reason: &'static str| {
        reasons.push((path.to_str().unwrap().to_owned(), reason));
    };
    walk_explained(&root, &[], &mut note);
    for name in ["Other\\Folder", "Private\\film.mkv"] {
        assert!(reasons.contains(&(name.to_owned(), "name contains a backslash")));
    }
}

#[cfg(unix)]
#[test]
fn kinoignore_link_to_nothing_hides_its_folder() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("keep.mkv"), BIG);
    write_sparse(&movies.join("Films/a.mkv"), BIG);
    std::os::unix::fs::symlink("../shared.rules", movies.join("Films/.kinoignore")).unwrap();
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    let summary = scanner.scan_once();
    assert_eq!(summary.scan_errors, 1);
    assert_eq!(published_paths(&state_path), vec!["keep.mkv"]);
    assert!(!scanner.mtime_changed());
    std::fs::remove_file(movies.join("Films/.kinoignore")).unwrap();
    assert!(scanner.mtime_changed());
    assert!(scanner.scan_once().published());
    assert_eq!(
        published_paths(&state_path),
        vec!["Films/a.mkv", "keep.mkv"]
    );
}

#[cfg(unix)]
#[test]
fn pass_without_a_change_writes_nothing() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a.mkv"), BIG);
    write_sparse(&movies.join("b.mkv"), BROKEN);
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::FailBroken, "");
    assert!(scanner.scan_once().published());
    std::thread::sleep(Duration::from_millis(80));
    set_mode(&state_path, 0o500);
    let retry = scanner.retry_failed_probes();
    let scan = scanner.scan_once();
    set_mode(&state_path, 0o700);
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 3);
    for summary in [retry, scan] {
        assert_eq!(summary.scan_errors, 0);
        assert_eq!(summary.items, 2);
        assert!(!summary.published());
    }
}

#[test]
fn changed_library_publishes_the_same_bytes_as_a_first_scan() {
    let (temp, movies, tv, state_path) = fixture();
    for name in ["a.mkv", "b/ep1.mkv", "c.mkv", "d.mkv"] {
        write_sparse(&movies.join(name), BIG);
    }
    write_sparse(&tv.join("show/ep1.mkv"), BIG);
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    let fresh_bytes = |name: &str| {
        let fresh_state = temp.path().join(name);
        let (mut fresh, _counters, _stop) =
            build_scanner(&movies, &tv, &fresh_state, ProbeMode::Ok, "");
        assert!(fresh.scan_once().published());
        std::fs::read(fresh_state.join(PUBLISH_FILE)).unwrap()
    };
    write_sparse(&movies.join("b/ep2.mkv"), BIG);
    assert!(scanner.scan_once().published());
    assert_eq!(
        std::fs::read(state_path.join(PUBLISH_FILE)).unwrap(),
        fresh_bytes("added")
    );
    std::fs::remove_file(movies.join("d.mkv")).unwrap();
    assert!(scanner.scan_once().published());
    assert_eq!(
        std::fs::read(state_path.join(PUBLISH_FILE)).unwrap(),
        fresh_bytes("deleted")
    );
}

#[test]
fn run_hides_another_film_while_probe_retries_go_on() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a.mkv"), BIG);
    write_sparse(&movies.join("b.mkv"), BROKEN);
    let (mut scanner, counters, stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::FailBroken, "");
    let handle = std::thread::spawn(move || scanner.run());
    assert!(wait_until(
        || counters.probe_calls.load(Ordering::SeqCst) >= 3
    ));
    write_text(&movies.join(".kinoignore"), "a.mkv\n");
    let hidden = wait_until(|| published_calls_reach(&counters, 2));
    let probes = counters.probe_calls.load(Ordering::SeqCst);
    let retried = wait_until(|| counters.probe_calls.load(Ordering::SeqCst) > probes);
    stop.request();
    handle.join().unwrap();
    assert!(hidden);
    assert!(retried);
    assert_eq!(published_paths(&state_path), vec!["b.mkv"]);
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
    match std::fs::read(&path) {
        Ok(bytes) => parse_kinoignore(&bytes, scope),
        Err(_) => KinoIgnore::unreadable(),
    }
}

fn target_excluded(root: &Path, target: &Path, env_raw: &str, is_dir: bool) -> bool {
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
    let mut rules = parse_env(env_raw);
    rules.extend(read_kinoignore(root, &[]).rules);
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

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut value = self.0;
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        self.0 = value;
        value
    }

    fn pick_str<'a>(&mut self, values: &'a [&str]) -> &'a str {
        let index = (self.next() % values.len() as u64) as usize;
        values.get(index).expect("pool should not be empty")
    }

    fn pick_path(&mut self, values: &[PathBuf]) -> PathBuf {
        let index = (self.next() % values.len() as u64) as usize;
        values.get(index).expect("pool should not be empty").clone()
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn published_set_never_holds_excluded_file(seed in any::<u64>()) {
        let (_temp, movies, tv, state_path) = fixture();
        let mut rng = Rng(seed ^ 0x9e37_79b9_7f4a_7c15);
        let dir_names = ["Keep", "hidden", "Season", "Extras", ".hidden", "Sample", "Show"];
        let file_names = ["ep1.mkv", "ep2.mp4", "movie.mkv", "sample.mkv", ".hidden.mkv", "ep3.ts"];
        let ignore_contents = [
            "",
            "# comment\n",
            "*\n",
            "hidden\n",
            "ep1.mkv\n",
            "keep\n",
            "*.mkv\n",
            "Season\n",
        ];
        let env_choices = ["", "hidden", "keep", "season", "*.mkv", "ep*"];
        let env_raw = rng.pick_str(&env_choices).to_owned();
        let mut dirs: Vec<PathBuf> = vec![movies.clone()];
        let mut files: Vec<PathBuf> = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();
        seen.insert(movies.clone());
        for _ in 0..24 {
            let parent = rng.pick_path(&dirs);
            match rng.next() % 3 {
                0 => {
                    let dir = parent.join(rng.pick_str(&dir_names));
                    if seen.insert(dir.clone()) {
                        std::fs::create_dir(&dir).unwrap();
                        dirs.push(dir);
                    }
                }
                1 => {
                    let file = parent.join(rng.pick_str(&file_names));
                    if seen.insert(file.clone()) {
                        let size = match rng.next() % 3 {
                            0 => 100,
                            _ => BIG,
                        };
                        write_sparse(&file, size);
                        files.push(file);
                    }
                }
                _ => {
                    write_text(&parent.join(".kinoignore"), rng.pick_str(&ignore_contents));
                }
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let mut link_id = 0;
            for target in dirs.iter().skip(1).chain(files.iter()) {
                let Some(parent) = target.parent() else {
                    continue;
                };
                let Some(name) = target.file_name() else {
                    continue;
                };
                let link_name = if target.is_dir() {
                    format!("folder-link-{link_id}")
                } else {
                    format!("file-link-{link_id}.mkv")
                };
                let link = parent.join(link_name);
                if seen.insert(link.clone()) {
                    symlink(name, link).unwrap();
                }
                link_id += 1;
            }
        }
        let _ = std::fs::create_dir_all(&tv);
        let (mut scanner, _counters, _stop) =
            build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, &env_raw);
        let summary = scanner.scan_once();
        prop_assert!(summary.published());
        for rel in published_paths(&state_path) {
            let alias = movies.join(rel.as_str());
            prop_assert!(
                !target_excluded(&movies, &alias, &env_raw, false),
                "published excluded alias {rel} env={env_raw:?}"
            );
            let resolved = std::fs::canonicalize(&alias).unwrap();
            prop_assert!(
                resolved.starts_with(&movies),
                "published escaping symlink {rel} env={env_raw:?}"
            );
            prop_assert!(
                !target_excluded(&movies, &resolved, &env_raw, false),
                "published excluded symlink target {rel} env={env_raw:?}"
            );
        }
        prop_assert!(std::fs::read(state_path.join(PUBLISH_FILE)).is_ok());
    }
}

// The walk logs a folder with an unusable .kinoignore, so the test can act in the middle of it.
fn walk_marker(folder: &Path) {
    std::fs::create_dir_all(folder.join(".kinoignore")).unwrap();
}

fn at_marker(marker: &'static str, act: impl FnOnce() + 'static) -> impl FnMut(&str) + 'static {
    let mut act = Some(act);
    move |line| {
        if line.contains(&format!(" {marker}/.kinoignore"))
            && let Some(act) = act.take()
        {
            act();
        }
    }
}

fn move_all(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        std::fs::rename(entry.path(), to.join(entry.file_name())).unwrap();
    }
}

fn four_films(movies: &Path) -> Vec<&'static str> {
    let films = vec!["a/a.mkv", "b/b.mkv", "y/y.mkv", "z/z.mkv"];
    for film in &films {
        write_sparse(&movies.join(film), BIG);
    }
    films
}

// The filter of system calls stays on its thread, so the disk works again for the next scan.
#[cfg(target_os = "linux")]
fn scan_that_fails_from(marker: &'static str, mut scanner: Scanner) -> (Scanner, ScanSummary) {
    std::thread::spawn(move || {
        let hook = at_marker(marker, || {
            refuse_system_call(libc::SYS_getdents64, libc::EIO);
        });
        let summary = with_log(hook, || scanner.scan_once());
        (scanner, summary)
    })
    .join()
    .unwrap()
}

/// Counts how often the folders and what lies in them are opened during the work.
#[cfg(target_os = "linux")]
fn opens_in(folders: &HashSet<PathBuf>, work: impl FnOnce()) -> usize {
    use rustix::fs::inotify::{CreateFlags, ReadFlags, Reader, WatchFlags, add_watch, init};

    let watch = init(CreateFlags::NONBLOCK).unwrap();
    for folder in folders {
        // Two equal events in a row count as one, so the end of each access is noted too.
        add_watch(&watch, folder, WatchFlags::OPEN | WatchFlags::CLOSE_NOWRITE).unwrap();
    }
    work();
    let mut buffer = [std::mem::MaybeUninit::uninit(); 4_096];
    let mut events = Reader::new(&watch, &mut buffer);
    let mut opens = 0;
    while let Ok(event) = events.next() {
        opens += usize::from(event.events().contains(ReadFlags::OPEN));
    }
    opens
}

#[cfg(target_os = "linux")]
#[test]
fn failing_folder_is_asked_as_often_for_many_films_as_for_one() {
    for film_folder in ["", "own"] {
        let opens = [1, 40].map(|films| {
            let (_temp, movies, tv, state_path) = fixture();
            write_sparse(&movies.join("a.mkv"), BIG);
            let failing = movies.join("z");
            let mut folders = HashSet::from([failing.clone()]);
            for film in 0..films {
                let path = match film_folder {
                    "" => failing.join(format!("{film}.mkv")),
                    own => failing.join(format!("{own}{film}/a.mkv")),
                };
                write_sparse(&path, BIG);
                folders.insert(path.parent().unwrap().to_owned());
            }
            let (mut scanner, _counters, _stop) =
                build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
            assert!(scanner.scan_once().published());
            walk_marker(&movies.join("m"));
            let opens = opens_in(&folders, || {
                let (_, summary) = scan_that_fails_from("m", scanner);
                assert_eq!((summary.found, summary.preserved), (1, films));
            });
            assert_eq!(published_paths(&state_path).len(), films + 1);
            opens
        });
        assert!(opens[0] > 0);
        assert_eq!(opens[0], opens[1], "folder of a film: {film_folder:?}");
    }
}

#[test]
fn library_that_dies_during_the_walk_keeps_its_films() {
    for folder_stays in [false, true] {
        let (temp, movies, tv, state_path) = fixture();
        let films = four_films(&movies);
        let (mut scanner, counters, _stop) =
            build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
        assert!(scanner.scan_once().published());
        walk_marker(&movies.join("m"));
        let away = temp.path().join("away");
        let (from, to) = (movies.clone(), away.clone());
        let hook = at_marker("m", move || {
            move_all(&from, &to);
            if !folder_stays {
                std::fs::remove_dir(&from).unwrap();
            }
        });
        let summary = with_log(hook, || scanner.scan_once());
        assert!(away.join("y").exists());
        assert!(summary.completed());
        assert_eq!(summary.roots_failed, vec![Kind::Movies]);
        assert_eq!(published_paths(&state_path), films);
        assert_eq!(scanner.scan_once().roots_failed, vec![Kind::Movies]);
        assert_eq!(published_paths(&state_path), films);
        move_all(&away, &movies);
        assert!(scanner.mtime_changed());
        assert!(scanner.scan_once().roots_failed.is_empty());
        assert_eq!(published_paths(&state_path), films);
        assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 4);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn folders_that_fail_during_the_walk_keep_their_films_for_the_grace_time() {
    for grace in [Duration::from_secs(3_600), Duration::ZERO] {
        let (_temp, movies, tv, state_path) = fixture();
        let films = four_films(&movies);
        let (mut scanner, _counters, _stop) =
            build_scanner_with_grace(&movies, &tv, &state_path, ProbeMode::Ok, "", grace);
        assert!(scanner.scan_once().published());
        walk_marker(&movies.join("m"));
        let (mut scanner, summary) = scan_that_fails_from("m", scanner);
        assert!(summary.completed());
        if grace.is_zero() {
            assert_eq!(published_paths(&state_path), films[..2]);
            assert!(summary.roots_failed.is_empty());
        } else {
            assert_eq!(published_paths(&state_path), films);
            assert_eq!((summary.found, summary.preserved), (2, 2));
            assert_eq!(summary.roots_failed, vec![Kind::Movies]);
        }
        assert!(scanner.mtime_changed());
        assert!(scanner.scan_once().roots_failed.is_empty());
        assert_eq!(published_paths(&state_path), films);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn films_of_a_failing_folder_leave_when_the_grace_time_ends() {
    let (_temp, movies, tv, state_path) = fixture();
    let films = four_films(&movies);
    let grace = Duration::from_secs(3);
    let (mut scanner, _counters, _stop) =
        build_scanner_with_grace(&movies, &tv, &state_path, ProbeMode::Ok, "", grace);
    assert!(scanner.scan_once().published());
    walk_marker(&movies.join("m"));
    let (scanner, _) = scan_that_fails_from("m", scanner);
    std::thread::sleep(Duration::from_millis(1_600));
    let (scanner, _) = scan_that_fails_from("m", scanner);
    assert_eq!(published_paths(&state_path), films);
    std::thread::sleep(Duration::from_millis(1_600));
    let (_scanner, summary) = scan_that_fails_from("m", scanner);
    assert!(summary.completed() && summary.roots_failed.is_empty());
    assert_eq!(published_paths(&state_path), films[..2]);
}

#[cfg(target_os = "linux")]
#[test]
fn every_loss_has_its_own_grace_time() {
    let (temp, movies, tv, state_path) = fixture();
    let films = four_films(&movies);
    let grace = Duration::from_secs(4);
    let (mut scanner, _counters, _stop) =
        build_scanner_with_grace(&movies, &tv, &state_path, ProbeMode::Ok, "", grace);
    assert!(scanner.scan_once().published());
    walk_marker(&movies.join("m"));
    let (mut scanner, _) = scan_that_fails_from("m", scanner);
    std::thread::sleep(Duration::from_secs(2));
    std::fs::rename(&movies, temp.path().join("away")).unwrap();
    scanner.scan_once();
    assert_eq!(published_paths(&state_path), films);
    std::thread::sleep(Duration::from_millis(2_100));
    scanner.scan_once();
    assert_eq!(published_paths(&state_path), films[..2]);
    std::thread::sleep(Duration::from_secs(2));
    scanner.scan_once();
    assert!(published_paths(&state_path).is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn folder_that_still_fails_when_its_library_returns_gets_no_second_grace_time() {
    let (temp, movies, tv, state_path) = fixture();
    let films = four_films(&movies);
    let grace = Duration::from_secs(4);
    let (mut scanner, _counters, _stop) =
        build_scanner_with_grace(&movies, &tv, &state_path, ProbeMode::Ok, "", grace);
    assert!(scanner.scan_once().published());
    walk_marker(&movies.join("m"));
    let away = temp.path().join("away");
    std::fs::rename(&movies, &away).unwrap();
    scanner.scan_once();
    std::thread::sleep(Duration::from_secs(2));
    std::fs::rename(&away, &movies).unwrap();
    let (scanner, _) = scan_that_fails_from("m", scanner);
    assert_eq!(published_paths(&state_path), films);
    std::thread::sleep(Duration::from_millis(2_100));
    let (_scanner, _) = scan_that_fails_from("m", scanner);
    assert_eq!(published_paths(&state_path), films[..2]);
}

#[cfg(unix)]
#[test]
fn grace_time_that_begins_in_a_retry_pass_ends() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("Locked/a.mkv"), BROKEN);
    let mut config = make_config(&movies, &tv, &state_path, "");
    Arc::get_mut(&mut config).unwrap().root_missing_grace = Duration::from_secs(2);
    let (mut scanner, _counters, _stop) = build_scanner_with_config(config, ProbeMode::FailBroken);
    assert!(scanner.scan_once().published());
    let warnings = Arc::new(AtomicUsize::new(0));
    let noted = Arc::clone(&warnings);
    let hook = move |line: &str| {
        noted.fetch_add(
            usize::from(line.contains("failed during the scan")),
            Ordering::SeqCst,
        );
    };
    set_mode(&movies.join("Locked"), 0o000);
    with_log(hook, || {
        for _ in 0..2 {
            std::thread::sleep(Duration::from_millis(80));
            assert!(scanner.retry_failed_probes().completed());
            assert_eq!(published_paths(&state_path), vec!["Locked/a.mkv"]);
        }
        std::thread::sleep(Duration::from_secs(2));
        assert!(scanner.retry_failed_probes().completed());
    });
    set_mode(&movies.join("Locked"), 0o700);
    assert!(published_paths(&state_path).is_empty());
    assert_eq!(warnings.load(Ordering::SeqCst), 1);
}

#[cfg(unix)]
#[test]
fn film_hidden_in_the_scan_in_which_its_library_dies_leaves_the_list() {
    for (rule, text) in [(".kinoignore", "secret\n"), ("secret/.kinoignore", "")] {
        for folder_stays in [false, true] {
            let (temp, movies, tv, state_path) = fixture();
            for film in ["a/a.mkv", "secret/s.mkv", "z/z.mkv"] {
                write_sparse(&movies.join(film), BIG);
            }
            std::os::unix::fs::symlink("../secret/s.mkv", movies.join("a/link.mkv")).unwrap();
            let (mut scanner, _counters, _stop) =
                build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
            assert_eq!(scanner.scan_once().items, 4);
            write_text(&movies.join(rule), text);
            walk_marker(&movies.join("t"));
            let (from, to) = (movies.clone(), temp.path().join("away"));
            let hook = at_marker("t", move || {
                move_all(&from, &to);
                if !folder_stays {
                    std::fs::remove_dir(&from).unwrap();
                }
            });
            let summary = with_log(hook, || scanner.scan_once());
            assert_eq!(summary.roots_failed, vec![Kind::Movies]);
            assert_eq!(published_paths(&state_path), vec!["a/a.mkv", "z/z.mkv"]);
            scanner.scan_once();
            assert_eq!(published_paths(&state_path), vec!["a/a.mkv", "z/z.mkv"]);
        }
    }
}

#[cfg(unix)]
#[test]
fn link_turned_to_a_hidden_film_leaves_the_list_also_when_the_library_dies() {
    let (temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a.mkv"), BIG);
    write_sparse(&movies.join("secret/s.mkv"), BIG);
    let link = movies.join("link.mkv");
    std::os::unix::fs::symlink("a.mkv", &link).unwrap();
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "secret");
    assert_eq!(scanner.scan_once().items, 2);
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("secret/s.mkv", &link).unwrap();
    walk_marker(&movies.join("t"));
    let away = temp.path().join("away");
    let hook = at_marker("t", move || move_all(&movies, &away));
    let summary = with_log(hook, || scanner.scan_once());
    assert_eq!(summary.roots_failed, vec![Kind::Movies]);
    assert_eq!(published_paths(&state_path), vec!["a.mkv"]);
}

#[cfg(target_os = "linux")]
#[test]
fn rule_that_the_dying_disk_does_not_return_hides_no_film() {
    let (temp, movies, tv, state_path) = fixture();
    let films = four_films(&movies);
    write_text(&movies.join("y/.kinoignore"), "other\n");
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    walk_marker(&movies.join("m"));
    let (from, to) = (movies.clone(), temp.path().join("away"));
    let summary = std::thread::spawn(move || {
        let mut fails = at_marker("m", || {
            refuse_system_call(libc::SYS_read, libc::EIO);
        });
        let mut dies = at_marker("y", move || {
            move_all(&from, &to);
            std::fs::remove_dir(&from).unwrap();
        });
        let hook = move |line: &str| {
            fails(line);
            dies(line);
        };
        with_log(hook, || scanner.scan_once())
    })
    .join()
    .unwrap();
    assert!(temp.path().join("away").exists());
    assert_eq!(summary.roots_failed, vec![Kind::Movies]);
    assert_eq!(published_paths(&state_path), films);
}

#[test]
fn folder_that_was_away_only_for_the_walk_is_looked_at_again() {
    let (temp, movies, tv, state_path) = fixture();
    let films = four_films(&movies);
    for marker in ["m", "yy"] {
        walk_marker(&movies.join(marker));
    }
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    let modified = std::fs::metadata(&movies).unwrap().modified().unwrap();
    let (folder, away) = (movies.join("y"), temp.path().join("away"));
    let mut leaves = at_marker("m", {
        let (folder, away) = (folder.clone(), away.clone());
        move || std::fs::rename(folder, away).unwrap()
    });
    let mut returns = at_marker("yy", move || {
        std::fs::rename(away, folder).unwrap();
        File::open(movies).unwrap().set_modified(modified).unwrap();
    });
    let hook = move |line: &str| {
        leaves(line);
        returns(line);
    };
    with_log(hook, || scanner.scan_once());
    assert_eq!(published_paths(&state_path), films);
    assert!(scanner.mtime_changed());
    assert!(scanner.scan_once().completed());
    assert!(!scanner.mtime_changed());
}

#[test]
fn library_that_comes_back_during_the_walk_keeps_its_films_but_no_hidden_one() {
    let (temp, movies, tv, state_path) = fixture();
    four_films(&movies);
    write_sparse(&movies.join("secret/s.mkv"), BIG);
    write_sparse(&movies.join("p/p.mkv"), BIG);
    std::os::unix::fs::symlink("../secret/s.mkv", movies.join("p/link.mkv")).unwrap();
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert_eq!(scanner.scan_once().items, 7);
    walk_marker(&movies.join("m"));
    walk_marker(&movies.join("t"));
    write_sparse(&movies.join("p/new.mkv"), BIG);
    let away = temp.path().join("away");
    std::fs::create_dir(&away).unwrap();
    let paths = |name: &str| (movies.join(name), away.join(name));
    let ((p, p_away), (secret, secret_away)) = (paths("p"), paths("secret"));
    let mut dies = at_marker("m", {
        let paths = [
            (p.clone(), p_away.clone()),
            (secret.clone(), secret_away.clone()),
        ];
        move || {
            for (from, to) in paths {
                std::fs::rename(from, to).unwrap();
            }
        }
    });
    let rules = movies.join(".kinoignore");
    let mut returns = at_marker("t", move || {
        std::fs::rename(p_away, p).unwrap();
        std::fs::rename(secret_away, secret).unwrap();
        std::fs::write(rules, "secret\n").unwrap();
    });
    let hook = move |line: &str| {
        dies(line);
        returns(line);
    };
    let summary = with_log(hook, || scanner.scan_once());
    assert!(movies.join("secret").exists());
    assert!(summary.completed());
    let films = vec!["a/a.mkv", "b/b.mkv", "p/p.mkv", "y/y.mkv", "z/z.mkv"];
    assert_eq!(published_paths(&state_path), films);
    assert!(scanner.mtime_changed());
    assert!(scanner.scan_once().roots_failed.is_empty());
    assert_eq!(published_paths(&state_path).len(), 6);
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 8);
}

#[cfg(unix)]
#[test]
fn library_whose_only_folder_is_locked_during_the_scan_keeps_its_films() {
    let (_temp, movies, tv, state_path) = fixture();
    let films = ["Films/a.mkv", "Films/b.mkv"];
    for film in films {
        write_sparse(&movies.join(film), BIG);
    }
    let config = make_config(&movies, &tv, &state_path, "");
    let (mut ctx, _counters, _stop) = scan_ctx(config, ProbeMode::Ok);
    let folder = movies.join("Films");
    let locks = Arc::new(AtomicBool::new(false));
    let (locked, wanted) = (folder.clone(), Arc::clone(&locks));
    ctx.provider_ids = Box::new(move |_, _, _| {
        if wanted.load(Ordering::SeqCst) {
            set_mode(&locked, 0o000);
        }
        FilmNumbers::default()
    });
    let mut scanner = Scanner::new(ctx);
    assert!(scanner.scan_once().published());
    locks.store(true, Ordering::SeqCst);
    let summary = scanner.scan_once();
    set_mode(&folder, 0o700);
    assert_eq!(summary.roots_failed, vec![Kind::Movies]);
    assert_eq!(published_paths(&state_path), films);
}

#[test]
fn folder_deleted_during_the_walk_leaves_the_list() {
    let (_temp, movies, tv, state_path) = fixture();
    four_films(&movies);
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    walk_marker(&movies.join("m"));
    let deleted = movies.join("y");
    let hook = at_marker("m", move || std::fs::remove_dir_all(deleted).unwrap());
    let summary = with_log(hook, || scanner.scan_once());
    assert!(!movies.join("y").exists());
    assert!(summary.completed() && summary.roots_failed.is_empty());
    assert_eq!(
        published_paths(&state_path),
        vec!["a/a.mkv", "b/b.mkv", "z/z.mkv"]
    );
}

#[test]
fn library_that_comes_back_after_the_walk_keeps_its_films() {
    let (temp, movies, tv, state_path) = fixture();
    let films = four_films(&movies);
    let (mut scanner, counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    let away = temp.path().join("away");
    move_all(&movies, &away);
    std::fs::create_dir_all(movies.join("zz").join(["d"; 70].join("/"))).unwrap();
    let back = movies.clone();
    let hook = move |line: &str| {
        if line.contains("maximum depth") {
            move_all(&away, &back);
        }
    };
    let summary = with_log(hook, || scanner.scan_once());
    assert_eq!((summary.found, summary.preserved), (0, 4));
    assert_eq!(published_paths(&state_path), films);
    assert!(scanner.mtime_changed());
    assert_eq!(scanner.scan_once().reused, 4);
    assert_eq!(counters.probe_calls.load(Ordering::SeqCst), 4);
}

#[cfg(unix)]
#[test]
fn folder_replaced_by_a_link_leaves_the_list() {
    let (_temp, movies, tv, state_path) = fixture();
    four_films(&movies);
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    std::fs::rename(movies.join("y"), movies.join("moved")).unwrap();
    std::os::unix::fs::symlink("moved", movies.join("y")).unwrap();
    assert!(scanner.scan_once().published());
    assert_eq!(
        published_paths(&state_path),
        vec!["a/a.mkv", "b/b.mkv", "moved/y.mkv", "z/z.mkv"]
    );
}

struct Running {
    counters: Counters,
    stop: Stop,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Running {
    fn start(ctx: (ScanCtx, Counters, Stop)) -> Self {
        let (ctx, counters, stop) = ctx;
        let mut scanner = Scanner::new(ctx);
        let running = Self {
            counters,
            stop,
            thread: Some(std::thread::spawn(move || scanner.run())),
        };
        assert!(running.reaches(1));
        running
    }

    fn passes(&self) -> usize {
        self.counters.ended.lock().unwrap().len()
    }

    fn reaches(&self, passes: usize) -> bool {
        wait_long(|| self.passes() >= passes)
    }

    fn stays_at(&self, passes: usize) -> bool {
        self.stays_for(Duration::from_millis(3_300), passes)
    }

    // An extra scan needs up to 9 s: the agent waits at least a second before each step to it.
    fn stays_long_at(&self, passes: usize) -> bool {
        self.stays_for(Duration::from_secs(9), passes)
    }

    fn stays_for(&self, time: Duration, passes: usize) -> bool {
        std::thread::sleep(time);
        self.passes() == passes
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop.request();
        let ended = self.thread.take().unwrap().join();
        if !std::thread::panicking() {
            ended.unwrap();
        }
    }
}

fn checking_every_second(
    dirs: (&Path, &Path, &Path),
    change: impl FnOnce(&mut Config),
) -> (ScanCtx, Counters, Stop) {
    let (movies, tv, state_path) = dirs;
    let mut config = make_config(movies, tv, state_path, "");
    let config_mut = Arc::get_mut(&mut config).unwrap();
    config_mut.mtime_check_interval = Duration::from_secs(1);
    change(config_mut);
    let (mut ctx, counters, stop) = scan_ctx(config, ProbeMode::Ok);
    ctx.trigger_distance = Duration::from_millis(100);
    (ctx, counters, stop)
}

#[test]
fn a_scan_that_stands_still_is_reported_once_and_so_is_its_end() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a.mkv"), BIG);
    write_sparse(&movies.join("b.mkv"), BIG);
    let (mut ctx, counters, stop) = checking_every_second((&movies, &tv, &state_path), |config| {
        config.mtime_check_interval = Duration::from_secs(3_600);
    });
    ctx.trigger_distance = Duration::from_secs(3_600);
    let answers = Arc::new(AtomicBool::new(false));
    let disk = Arc::clone(&answers);
    ctx.provider_ids = Box::new(move |_, _, _| {
        while !disk.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        FilmNumbers::default()
    });
    let mut scanner = Scanner::new(ctx);
    let limit = Duration::from_secs(1);
    let mut watch = ProgressWatch::new(scanner.progress(), limit);
    let running = Running {
        counters,
        stop,
        thread: Some(std::thread::spawn(move || scanner.run())),
    };
    let mut turns_of = |time: Duration| {
        let started = Instant::now();
        let mut turns = Vec::new();
        while started.elapsed() < time {
            turns.extend(watch.look());
            std::thread::sleep(Duration::from_millis(20));
        }
        turns
    };
    let turns = turns_of(limit * 3);
    answers.store(true, Ordering::SeqCst);
    assert_eq!(turns, [Turn::StandsStill]);
    assert_eq!(turns_of(limit * 3), [Turn::GoesOn]);
    assert_eq!(running.passes(), 1);
}

#[test]
fn missing_library_starts_no_full_scan_until_something_changes() {
    let (temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a/a.mkv"), BIG);
    write_sparse(&tv.join("b.mkv"), BIG);
    let agent = Running::start(checking_every_second((&movies, &tv, &state_path), |_| {}));
    let away = temp.path().join("away");
    std::fs::rename(&tv, &away).unwrap();
    assert!(agent.reaches(2));
    assert!(agent.stays_long_at(2), "{} passes", agent.passes());
    write_sparse(&movies.join("a/new.mkv"), BIG);
    assert!(agent.reaches(3));
    assert_eq!(
        published_paths(&state_path),
        vec!["a/a.mkv", "a/new.mkv", "b.mkv"]
    );
    std::fs::rename(&away, &tv).unwrap();
    write_sparse(&tv.join("c.mkv"), BIG);
    assert!(agent.reaches(4));
    assert_eq!(published_paths(&state_path).len(), 4);
    assert!(agent.stays_at(4), "{} passes", agent.passes());
}

#[test]
fn films_of_a_missing_library_leave_when_the_grace_time_ends() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a.mkv"), BIG);
    write_sparse(&tv.join("b.mkv"), BIG);
    let agent = Running::start(checking_every_second(
        (&movies, &tv, &state_path),
        |config| config.root_missing_grace = Duration::from_secs(3),
    ));
    std::fs::remove_dir_all(&tv).unwrap();
    assert!(agent.reaches(2));
    assert_eq!(published_paths(&state_path), vec!["a.mkv", "b.mkv"]);
    assert!(agent.reaches(3));
    assert_eq!(published_paths(&state_path), vec!["a.mkv"]);
    assert!(agent.stays_at(3), "{} passes", agent.passes());
}

#[test]
fn end_of_one_grace_time_starts_one_scan_while_another_goes_on() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a.mkv"), BIG);
    write_sparse(&tv.join("b.mkv"), BIG);
    let agent = Running::start(checking_every_second(
        (&movies, &tv, &state_path),
        |config| config.root_missing_grace = Duration::from_secs(8),
    ));
    std::fs::remove_dir_all(&movies).unwrap();
    assert!(agent.reaches(2));
    std::thread::sleep(Duration::from_secs(3));
    std::fs::remove_dir_all(&tv).unwrap();
    assert!(agent.reaches(3));
    assert_eq!(published_paths(&state_path), vec!["a.mkv", "b.mkv"]);
    assert!(agent.reaches(4));
    assert_eq!(published_paths(&state_path), vec!["b.mkv"]);
    assert!(agent.reaches(5));
    assert!(published_paths(&state_path).is_empty());
    assert!(agent.stays_at(5), "{} passes", agent.passes());
}

#[test]
fn library_that_was_never_there_does_not_hurry_the_next_scan() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a.mkv"), BIG);
    let agent = Running::start(checking_every_second(
        (&movies, &tv, &state_path),
        |config| config.root_missing_grace = Duration::from_secs(5),
    ));
    std::thread::sleep(Duration::from_millis(5_200));
    std::fs::remove_dir_all(&movies).unwrap();
    assert!(agent.reaches(2));
    assert_eq!(published_paths(&state_path), vec!["a.mkv"]);
    assert!(agent.reaches(3));
    assert!(published_paths(&state_path).is_empty());
    assert!(agent.stays_at(3), "{} passes", agent.passes());
}

#[cfg(target_os = "linux")]
#[test]
fn folders_that_go_on_failing_start_no_full_scan() {
    let (_temp, movies, tv, state_path) = fixture();
    let films = four_films(&movies);
    walk_marker(&movies.join("m"));
    let (ctx, counters, stop) = checking_every_second((&movies, &tv, &state_path), |_| {});
    let mut scanner = Scanner::new(ctx);
    assert!(scanner.scan_once().published());
    let thread = std::thread::spawn(move || {
        let hook = at_marker("m", || refuse_system_call(libc::SYS_getdents64, libc::EIO));
        with_log(hook, || scanner.run());
    });
    let agent = Running {
        counters,
        stop,
        thread: Some(thread),
    };
    assert!(agent.reaches(2));
    assert!(agent.stays_long_at(2), "{} passes", agent.passes());
    assert_eq!(published_paths(&state_path), films);
}

#[cfg(target_os = "linux")]
fn film_name(film: &File) -> String {
    use std::os::fd::AsRawFd;

    let link = format!("/proc/self/fd/{}", film.as_raw_fd());
    let path = std::fs::read_link(link).unwrap();
    path.file_name().unwrap().to_str().unwrap().to_owned()
}

#[cfg(target_os = "linux")]
#[test]
fn film_that_has_waited_longest_is_tried_first() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("z.mkv"), BROKEN);
    let config = make_config(&movies, &tv, &state_path, "");
    let (mut ctx, _counters, _stop) = scan_ctx(config, ProbeMode::Ok);
    ctx.retry_pass = Duration::ZERO;
    let tried = Arc::new(Mutex::new(Vec::new()));
    let noted = Arc::clone(&tried);
    ctx.probe = Box::new(move |film| {
        noted.lock().unwrap().push(film_name(&film));
        ProbeOutcome::Failed {
            at_unix: now_unix(),
        }
    });
    let mut scanner = Scanner::new(ctx);
    assert_eq!(scanner.scan_once().probe_failures, 1);
    write_sparse(&movies.join("a.mkv"), BROKEN);
    assert_eq!(scanner.scan_once().probe_failures, 1);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(scanner.retry_failed_probes().found, 1);
    assert_eq!(scanner.retry_failed_probes().found, 1);
    assert_eq!(*tried.lock().unwrap(), ["z.mkv", "a.mkv", "z.mkv", "a.mkv"]);
}

#[test]
fn failed_film_that_has_changed_is_tried_at_the_next_folder_check() {
    let (_temp, movies, tv, state_path) = fixture();
    let long_ago = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let copy = |name: &str, size| {
        write_sparse(&movies.join(name), size);
        let film = File::open(movies.join(name)).unwrap();
        film.set_modified(long_ago).unwrap();
    };
    copy("a.mkv", BROKEN);
    copy("b.mkv", BROKEN);
    let (mut ctx, counters, stop) = checking_every_second((&movies, &tv, &state_path), |config| {
        config.probe_fail_retry = Duration::from_secs(3_600);
    });
    let probes = Arc::clone(&counters.probe_calls);
    ctx.probe = Box::new(move |film| {
        probes.fetch_add(1, Ordering::SeqCst);
        if film.metadata().unwrap().len() == BROKEN {
            ProbeOutcome::Failed {
                at_unix: now_unix(),
            }
        } else {
            ProbeOutcome::Ok(ProbeMeta::default())
        }
    });
    let agent = Running::start((ctx, counters, stop));
    copy("a.mkv", BIG);
    assert!(agent.reaches(2));
    assert_eq!(agent.counters.probe_calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        published_index(&state_path)
            .get(Kind::Movies, "a.mkv")
            .unwrap()
            .size,
        BIG
    );
    assert!(agent.stays_at(2), "{} passes", agent.passes());
}

#[cfg(target_os = "linux")]
#[test]
fn failed_film_that_has_changed_is_tried_before_all_others() {
    let (_temp, movies, tv, state_path) = fixture();
    let set_date = |name: &str, seconds| {
        let film = File::open(movies.join(name)).unwrap();
        let date = UNIX_EPOCH + Duration::from_secs(seconds);
        film.set_modified(date).unwrap();
    };
    let films = ["a.mkv", "b.mkv", "c.mkv", "d.mkv"];
    for film in films {
        write_sparse(&movies.join(film), BROKEN);
        set_date(film, 1_000_000_000);
    }
    let (mut ctx, counters, stop) = checking_every_second((&movies, &tv, &state_path), |_| {});
    ctx.retry_pass = Duration::ZERO;
    let tried = Arc::new(Mutex::new(Vec::new()));
    let noted = Arc::clone(&tried);
    let changing = movies.join("a.mkv");
    ctx.probe = Box::new(move |film| {
        let mut tried = noted.lock().unwrap();
        tried.push(film_name(&film));
        if tried.len() == films.len() + 1 {
            let date = UNIX_EPOCH + Duration::from_secs(1_100_000_000);
            File::open(&changing).unwrap().set_modified(date).unwrap();
        }
        ProbeOutcome::Failed {
            at_unix: now_unix(),
        }
    });
    let agent = Running::start((ctx, counters, stop));
    let retried = || {
        tried
            .lock()
            .unwrap()
            .iter()
            .skip(films.len())
            .cloned()
            .collect()
    };
    assert!(wait_long(|| {
        let retried: Vec<String> = retried();
        retried.len() >= films.len()
    }));
    drop(agent);
    let retried: Vec<String> = retried();
    let first = &retried[..films.len()];
    assert_eq!(first[0], "a.mkv");
    assert!(first[1..].contains(&"a.mkv".to_owned()), "{retried:?}");
}

#[test]
fn failed_film_that_has_changed_waits_as_after_its_first_failure() {
    let (_temp, movies, tv, state_path) = fixture();
    let film = movies.join("a.mkv");
    write_sparse(&film, BROKEN);
    let mut config = make_config(&movies, &tv, &state_path, "");
    Arc::get_mut(&mut config).unwrap().probe_fail_retry = Duration::from_secs(1);
    let (mut scanner, _counters, _stop) = build_scanner_with_config(config, ProbeMode::FailBroken);
    assert_eq!(scanner.scan_once().probe_failures, 1);
    std::thread::sleep(Duration::from_millis(1_100));
    assert_eq!(scanner.retry_failed_probes().probe_failures, 1);
    let changed = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    File::open(&film).unwrap().set_modified(changed).unwrap();
    assert_eq!(scanner.scan_once().probe_failures, 1);
    std::thread::sleep(Duration::from_millis(1_100));
    assert_eq!(scanner.retry_failed_probes().probe_failures, 1);
}

#[cfg(target_os = "linux")]
#[test]
fn retry_pass_ends_after_a_while_and_the_next_one_goes_on() {
    let (_temp, movies, tv, state_path) = fixture();
    let films = ["a.mkv", "b.mkv", "c.mkv", "d.mkv"];
    for film in films {
        write_sparse(&movies.join(film), BIG);
    }
    let config = make_config(&movies, &tv, &state_path, "");
    let (mut ctx, counters, _stop) = scan_ctx(config, ProbeMode::Ok);
    ctx.retry_pass = Duration::from_millis(500);
    let tried = Arc::new(Mutex::new(Vec::new()));
    let noted = Arc::clone(&tried);
    ctx.probe = Box::new(move |file| {
        noted.lock().unwrap().push(film_name(&file));
        std::thread::sleep(Duration::from_millis(400));
        ProbeOutcome::Failed {
            at_unix: now_unix(),
        }
    });
    let mut scanner = Scanner::new(ctx);
    assert_eq!(scanner.scan_once().probe_failures, 4);
    std::thread::sleep(Duration::from_millis(80));
    tried.lock().unwrap().clear();
    let first = scanner.retry_failed_probes();
    assert!(first.completed() && !first.published());
    assert_eq!((first.found, first.items), (2, 4));
    assert_eq!(scanner.retry_failed_probes().found, 2);
    assert_eq!(*tried.lock().unwrap(), films);
    assert_eq!(counters.published_calls.load(Ordering::SeqCst), 1);
    assert_eq!(published_paths(&state_path), films);
}

#[test]
fn films_that_fail_slowly_do_not_hold_back_a_new_film() {
    let (_temp, movies, tv, state_path) = fixture();
    for number in 0..60 {
        write_sparse(&movies.join(format!("bad{number:02}.mkv")), BROKEN);
    }
    let (mut ctx, counters, stop) = checking_every_second((&movies, &tv, &state_path), |config| {
        config.probe_fail_retry = Duration::from_millis(100);
    });
    ctx.retry_pass = Duration::from_secs(2);
    let first_scan = Arc::new(AtomicBool::new(true));
    let scanning = Arc::clone(&first_scan);
    ctx.probe = Box::new(move |file| {
        if file.metadata().unwrap().len() != BROKEN {
            return ProbeOutcome::Ok(ProbeMeta::default());
        }
        if !scanning.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(500));
        }
        ProbeOutcome::Failed {
            at_unix: now_unix(),
        }
    });
    let agent = Running::start((ctx, counters, stop));
    first_scan.store(false, Ordering::SeqCst);
    assert!(wait_until(|| {
        agent.counters.begin_calls.load(Ordering::SeqCst) >= 2
    }));
    write_sparse(&movies.join("new.mkv"), BIG);
    assert!(wait_long(|| published_calls_reach(&agent.counters, 2)));
    assert!(published_paths(&state_path).contains(&"new.mkv".to_owned()));
}

#[test]
fn film_that_fails_again_waits_twice_as_long() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a.mkv"), BROKEN);
    let mut config = make_config(&movies, &tv, &state_path, "");
    Arc::get_mut(&mut config).unwrap().probe_fail_retry = Duration::from_secs(1);
    let (mut scanner, _counters, _stop) =
        build_scanner_with_config(Arc::clone(&config), ProbeMode::FailBroken);
    assert_eq!(scanner.scan_once().probe_failures, 1);
    std::thread::sleep(Duration::from_millis(1_100));
    assert_eq!(scanner.retry_failed_probes().probe_failures, 1);
    std::thread::sleep(Duration::from_millis(1_100));
    assert_eq!(scanner.retry_failed_probes().found, 0);
    assert!(scanner.scan_once().completed());
    assert_eq!(scanner.retry_failed_probes().found, 0);
    std::thread::sleep(Duration::from_millis(1_000));
    assert_eq!(scanner.retry_failed_probes().probe_failures, 1);
    drop(scanner);
    std::thread::sleep(Duration::from_millis(1_100));
    let (mut restarted, _counters, _stop) =
        build_scanner_with_config(config, ProbeMode::FailBroken);
    assert_eq!(restarted.scan_once().reused, 1);
    assert_eq!(restarted.retry_failed_probes().probe_failures, 1);
}

#[test]
fn first_scan_names_the_excluded_folders_that_it_did_not_find() {
    let (_temp, movies, tv, state_path) = fixture();
    let films = [
        "E\u{301}te\u{301}/a.mkv",
        "[Private]/b.mkv",
        "#family/c.mkv",
        "Found/d.mkv",
        "Both/e.mkv",
        ".hidden/f.mkv",
    ];
    for film in films {
        write_sparse(&movies.join(film), BIG);
    }
    write_text(&movies.join("Notes/list.txt"), "x");
    let rules =
        "\u{c9}t\u{e9},[Private],#family,/media/movies/Found,found,Both/,/both,.hidden,*.txt";
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, rules);
    let warnings = Arc::new(Mutex::new(Vec::new()));
    let noted = Arc::clone(&warnings);
    let hook = move |line: &str| {
        if line.contains("EXCLUDE_DIRS") {
            noted.lock().unwrap().push(line.to_owned());
        }
    };
    with_log(hook, || {
        assert!(scanner.scan_once().completed());
        assert!(scanner.scan_once().completed());
    });
    assert_eq!(published_paths(&state_path).len(), 3);
    let warnings = warnings.lock().unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let named = "\"\u{c9}t\u{e9}\", \"[Private]\", \"#family\", \"/media/movies/Found\"";
    assert!(warnings[0].contains(named), "{warnings:?}");
    assert!(!warnings[0].contains("published"), "{warnings:?}");
}

#[cfg(unix)]
#[test]
fn rules_are_not_called_wrong_while_a_library_cannot_be_read() {
    for damage in ["missing", "empty", "locked"] {
        let (temp, movies, tv, state_path) = fixture();
        write_sparse(&movies.join("a.mkv"), BIG);
        write_sparse(&tv.join("Private/b.mkv"), BIG);
        let (mut before, _counters, _stop) =
            build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
        assert_eq!(before.scan_once().items, 2);
        drop(before);
        let away = temp.path().join("away");
        if damage == "locked" {
            set_mode(&tv, 0o000);
        } else {
            std::fs::rename(&tv, &away).unwrap();
        }
        if damage == "empty" {
            std::fs::create_dir(&tv).unwrap();
        }
        let lines = Arc::new(Mutex::new(Vec::new()));
        let noted = Arc::clone(&lines);
        let hook = move |line: &str| {
            if line.contains("EXCLUDE_DIRS") {
                noted.lock().unwrap().push(line.to_owned());
            }
        };
        let (mut scanner, _counters, _stop) =
            build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "Private,wrong");
        with_log(hook, || {
            assert!(scanner.scan_once().completed());
            assert!(lines.lock().unwrap().is_empty(), "{damage}: {lines:?}");
            if damage == "locked" {
                set_mode(&tv, 0o700);
            } else {
                std::fs::rename(&away, &tv).unwrap();
            }
            assert!(scanner.scan_once().completed());
            assert!(scanner.scan_once().completed());
        });
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 1, "{damage}: {lines:?}");
        assert!(lines[0].contains("\"wrong\"") && !lines[0].contains("Private"));
        assert!(
            lines[0].contains("docs/settings.md") && lines[0].len() < 200,
            "{lines:?}"
        );
    }
}

#[test]
fn rule_with_escaped_brackets_hides_the_folder() {
    let rules = parse_env("[[]Private]");
    assert!(is_excluded(
        &["[Private]", "a.mkv"],
        &rules,
        false,
        Some(BIG)
    ));
}

#[test]
fn last_line_of_a_scan_counts_the_films_that_could_not_be_read() {
    use std::os::unix::fs::PermissionsExt;

    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a.mkv"), BIG);
    let lines = Arc::new(Mutex::new(Vec::new()));
    let noted = Arc::clone(&lines);
    let hook = move |line: &str| {
        if line.contains("Catalog scan finished") {
            noted.lock().unwrap().push(line.to_owned());
        }
    };
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::FailBroken, "");
    with_log(hook, || {
        assert!(scanner.scan_once().completed());
        write_sparse(&movies.join("b.mkv"), BROKEN);
        write_sparse(&movies.join("closed.mkv"), BIG);
        let closed = std::fs::Permissions::from_mode(0o000);
        std::fs::set_permissions(movies.join("closed.mkv"), closed).unwrap();
        assert!(scanner.scan_once().completed());
        assert!(scanner.scan_once().completed());
    });
    let lines = lines.lock().unwrap();
    assert_eq!(lines.len(), 3);
    assert!(lines[0].starts_with("INFO Catalog scan finished: 1 media files in "));
    assert!(lines[0].ends_with('s'));
    for line in &lines[1..] {
        assert!(line.starts_with("WARN Catalog scan finished: 2 media files in "));
        assert!(
            line.contains("; files and folders that could not be opened: 1 "),
            "{line}"
        );
        assert!(
            line.contains("; films that ffprobe could not read: 1 "),
            "{line}"
        );
        assert!(line.ends_with("; the log names them, at most 20 an hour)"));
        assert!(!line.contains(".mkv"), "{line}");
    }
}

#[test]
fn saved_files_that_cannot_be_used_are_named_with_the_reason() {
    let (_temp, movies, tv, state_path) = fixture();
    for name in ["a.mkv", "b.mkv", "c.mkv"] {
        write_sparse(&movies.join(name), BIG);
    }
    let lines = Arc::new(Mutex::new(Vec::new()));
    let noted = Arc::clone(&lines);
    let hook = move |line: &str| {
        if line.starts_with("WARN") {
            noted.lock().unwrap().push(line.to_owned());
        }
    };
    let files = ["catalog.v1.jsonl", "dirs.v1.jsonl", "journal.v1.jsonl"];
    drop(build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, ""));
    for file in files {
        std::fs::create_dir(state_path.join(file)).unwrap();
    }
    with_log(hook, || {
        let (mut scanner, _counters, _stop) =
            build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
        scanner.scan_once();
    });
    let lines = lines.lock().unwrap();
    let count = |text: &str| lines.iter().filter(|line| line.contains(text)).count();
    for text in [
        "cannot read the saved film list: ",
        "cannot read the saved folders: ",
        "cannot read the saved probe results: ",
        "cannot save probe results: ",
    ] {
        assert_eq!(count(text), 1, "{text}: {lines:?}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn saved_probe_results_that_cannot_be_removed_are_named() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a.mkv"), BIG);
    write_sparse(&movies.join("b.mkv"), BIG);
    let config = make_config(&movies, &tv, &state_path, "");
    let (mut ctx, _counters, _stop) = scan_ctx(config, ProbeMode::Ok);
    let journal = state_path.join("journal.v1.jsonl");
    ctx.probe = Box::new(move |film| {
        if film_name(&film) == "b.mkv" {
            std::fs::remove_file(&journal).unwrap();
            std::fs::create_dir(&journal).unwrap();
        }
        ProbeOutcome::Ok(ProbeMeta::default())
    });
    let warnings = Arc::new(AtomicUsize::new(0));
    let noted = Arc::clone(&warnings);
    let hook = move |line: &str| {
        let named = line.contains("cannot remove the saved probe results: ");
        noted.fetch_add(usize::from(named), Ordering::SeqCst);
    };
    let mut scanner = Scanner::new(ctx);
    assert!(with_log(hook, || scanner.scan_once()).published());
    assert_eq!(warnings.load(Ordering::SeqCst), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn link_to_a_name_that_no_request_can_ask_for_is_not_listed() {
    let (_temp, movies, tv, state_path) = fixture();
    write_sparse(&movies.join("a\\b.mkv"), BIG);
    write_sparse(&movies.join("c.mkv"), BIG);
    for (target, link) in [("a\\b.mkv", "bad.mkv"), ("c.mkv", "good.mkv")] {
        std::os::unix::fs::symlink(target, movies.join(link)).unwrap();
    }
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    assert_eq!(published_paths(&state_path), vec!["c.mkv", "good.mkv"]);
}

#[test]
fn link_to_a_file_without_a_film_name_is_not_listed() {
    let (_temp, movies, tv, state_path) = fixture();
    let link = movies.join("film.mkv");
    write_sparse(&movies.join("real.mkv"), BIG);
    std::os::unix::fs::symlink("real.mkv", &link).unwrap();
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    assert!(scanner.scan_once().published());
    assert_eq!(published_paths(&state_path), vec!["film.mkv", "real.mkv"]);
    std::fs::rename(movies.join("real.mkv"), movies.join("data.bin")).unwrap();
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("data.bin", &link).unwrap();
    write_sparse(&movies.join("other.mkv"), BIG);
    let summary = scanner.scan_once();
    assert!(summary.published() && summary.roots_failed.is_empty());
    assert_eq!(published_paths(&state_path), vec!["other.mkv"]);
}

#[cfg(target_os = "linux")]
#[test]
fn folder_with_a_very_old_date_does_not_look_unreadable() {
    let temp = tempfile::tempdir_in("/dev/shm").unwrap();
    let [movies, tv, state_path] = ["movies", "tv", "state"].map(|name| temp.path().join(name));
    let film = movies.join("Old/a.mkv");
    write_sparse(&film, BIG);
    std::fs::create_dir(&tv).unwrap();
    write_text(&movies.join("Old/.kinoignore"), "b.mkv");
    let date = std::time::UNIX_EPOCH - Duration::from_secs(9_300_000_000);
    for path in [&film, &movies.join("Old/.kinoignore"), &movies.join("Old")] {
        let times = std::fs::FileTimes::new().set_modified(date);
        File::open(path).unwrap().set_times(times).unwrap();
    }
    let (mut scanner, _counters, _stop) =
        build_scanner(&movies, &tv, &state_path, ProbeMode::Ok, "");
    let summary = scanner.scan_once();
    assert_eq!((summary.items, summary.scan_errors), (1, 0));
    assert!(!scanner.mtime_changed());
    assert_eq!(scanner.scan_once().reused, 1);
    write_text(&movies.join("Old/.kinoignore"), "a.mkv");
    assert!(scanner.mtime_changed());
}
