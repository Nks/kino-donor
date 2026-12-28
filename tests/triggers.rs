#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::ffi::OsString;
use std::fs::{self, File, Permissions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use kino_donor::catalog::ids::database::Unread;
use kino_donor::catalog::ids::merge::ProviderIndex;
use kino_donor::catalog::index::SharedIndex;
use kino_donor::catalog::scan::{FilmNumbers, RETRY_PASS, ScanCtx, ScanTrigger, Scanner};
use kino_donor::catalog::state::{PUBLISH_FILE, StateDir};
use kino_donor::config::Config;
use kino_donor::fsroot::Roots;
use kino_donor::shutdown::Stop;
use kino_donor::types::{Kind, ProbeMeta, ProbeOutcome};
use rusqlite::Connection;
use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, UTIME_NOW, utimensat};

use media_database::{jellyfin, plex, use_the_real_agent};

#[path = "common/media_database.rs"]
mod media_database;

const MOVIE: &str = "MediaBrowser.Controller.Entities.Movies.Movie";
/// Only a lost scan takes so long: without a trigger the next one comes after an hour.
const LOST: Duration = Duration::from_secs(60);
const SEVERAL_CHECKS: Duration = Duration::from_millis(3_500);

static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Lines;

impl log::Log for Lines {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        LINES.lock().unwrap().push(record.args().to_string());
    }

    fn flush(&self) {}
}

fn lines_with(path: &Path, text: &str) -> usize {
    let path = path.display().to_string();
    let lines = LINES.lock().unwrap();
    lines
        .iter()
        .filter(|line| line.contains(&path) && line.contains(text))
        .count()
}

#[derive(Default)]
struct LoadFaults {
    next_load_locked: AtomicBool,
    every_load: AtomicBool,
    too_many_films: AtomicBool,
}

struct Library {
    temp: tempfile::TempDir,
    database: PathBuf,
    faults: Arc<LoadFaults>,
}

impl Library {
    fn new() -> Self {
        static LOGGER: Once = Once::new();
        LOGGER.call_once(|| {
            log::set_logger(&Lines).unwrap();
            log::set_max_level(log::LevelFilter::Info);
        });
        use_the_real_agent();
        let temp = tempfile::tempdir().unwrap();
        for folder in ["movies", "tv", "state", "server"] {
            fs::create_dir(temp.path().join(folder)).unwrap();
        }
        let library = Self {
            database: temp.path().join("server/jellyfin.db"),
            faults: Arc::default(),
            temp,
        };
        library.write_film("one", 1_048_577);
        library
    }

    fn film(&self, name: &str) -> PathBuf {
        self.temp.path().join(format!("movies/{name}.mkv"))
    }

    fn write_film(&self, name: &str, size: u64) {
        let film = File::create(self.film(name)).unwrap();
        film.set_len(size).unwrap();
        film.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000))
            .unwrap();
    }

    fn server(&self) -> Server {
        let connection = Connection::open(&self.database).unwrap();
        connection
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE IF NOT EXISTS BaseItemProviders (ItemId TEXT, ProviderId TEXT, ProviderValue TEXT);
                 CREATE TABLE IF NOT EXISTS BaseItems (Id TEXT PRIMARY KEY, Type TEXT, Path TEXT, SeriesId TEXT, Size INTEGER, IsVirtualItem INTEGER, DateLastSaved TEXT);
                 CREATE TABLE IF NOT EXISTS UserData (ItemId TEXT, PlaybackPositionTicks INTEGER);",
            )
            .unwrap();
        Server { connection }
    }

    fn set_server_folder(&self, mode: u32) {
        fs::set_permissions(
            self.database.parent().unwrap(),
            Permissions::from_mode(mode),
        )
        .unwrap();
    }

    fn start(&self, set: impl FnOnce(&mut Config)) -> Agent {
        self.start_with(Duration::from_millis(200), set)
    }

    fn start_with(&self, trigger_distance: Duration, set: impl FnOnce(&mut Config)) -> Agent {
        let path = |name: &str| Some(OsString::from(self.temp.path().join(name)));
        let (mut config, _) = Config::from_lookup(&|name| match name {
            "DONOR_TOKEN" => Some("test-token".into()),
            "MOVIES_DIR" => path("movies"),
            "TV_DIR" => path("tv"),
            "STATE_DIR" => path("state"),
            "JELLYFIN_DB" => path("server/jellyfin.db"),
            _ => None,
        })
        .unwrap();
        config.media_db_check_interval = Duration::from_millis(50);
        set(&mut config);
        Agent::start(Arc::new(config), trigger_distance, self)
    }

    fn published(&self) -> String {
        fs::read_to_string(self.temp.path().join("state").join(PUBLISH_FILE)).unwrap_or_default()
    }
}

struct Server {
    connection: Connection,
}

impl Server {
    fn run(&self, sql: &str) {
        self.connection.execute_batch(sql).unwrap();
    }

    fn add_film(&self, name: &str) {
        self.run(&format!(
            "BEGIN; INSERT INTO BaseItems VALUES ('{name}', '{MOVIE}', '/media/movies/{name}.mkv', NULL, 1048577, 0, '');
             INSERT INTO BaseItemProviders VALUES ('{name}', 'Imdb', 'tt1000001'); COMMIT;"
        ));
    }

    fn play(&self, step: usize) {
        self.run(&format!(
            "BEGIN; INSERT INTO UserData VALUES ('one', {step});
             UPDATE BaseItems SET DateLastSaved = 'step {step}'; COMMIT;"
        ));
    }
}

struct Pass {
    started: Instant,
    films: Option<i64>,
}

struct Agent {
    passes: Arc<Mutex<Vec<Pass>>>,
    index: SharedIndex,
    trigger: ScanTrigger,
    stop: Stop,
    thread: Option<JoinHandle<()>>,
}

impl Agent {
    fn start(config: Arc<Config>, trigger_distance: Duration, library: &Library) -> Self {
        let stop = Stop::new();
        let index = SharedIndex::new();
        let passes = Arc::new(Mutex::new(Vec::new()));
        let started = Arc::clone(&passes);
        let ended = Arc::new(AtomicBool::new(false));
        let first_ended = Arc::clone(&ended);
        let database = library.database.clone();
        let loaded_database = library.database.clone();
        let faults = Arc::clone(&library.faults);
        let loaded = Arc::new(Mutex::new(None));
        let forget = Arc::clone(&loaded);
        let mut scanner = Scanner::new(ScanCtx {
            roots: Roots::open(&config),
            index: index.clone(),
            state: StateDir::open(&config.state_dir).unwrap(),
            config,
            stop: stop.clone(),
            probe: Box::new(|_| ProbeOutcome::Ok(ProbeMeta::default())),
            begin_pass: Box::new(move || {
                *forget.lock().unwrap() = None;
                let films = Connection::open(&database)
                    .and_then(|open| {
                        open.query_row("SELECT count(*) FROM BaseItems", [], |row| row.get(0))
                    })
                    .ok();
                started.lock().unwrap().push(Pass {
                    started: Instant::now(),
                    films,
                });
            }),
            provider_ids: Box::new(move |root, rel, size| {
                let mut loaded = loaded.lock().unwrap();
                let index = loaded.get_or_insert_with(|| load_numbers(&loaded_database, &faults));
                let ids = match index {
                    Ok(index) => index.lookup_in_root(root.path(), rel, size),
                    Err(_) => None,
                };
                FilmNumbers {
                    ids: ids.unwrap_or_default(),
                    unread_databases: index
                        .as_ref()
                        .err()
                        .map(|reason| ("JELLYFIN_DB", *reason))
                        .into_iter()
                        .collect(),
                }
            }),
            transfers_in_use: Box::new(|| 0),
            on_published: Box::new(|| {}),
            end_pass: Box::new(move |_| ended.store(true, Ordering::SeqCst)),
            trigger_distance,
            retry_pass: RETRY_PASS,
        });
        let agent = Self {
            passes,
            index,
            trigger: scanner.trigger(),
            stop,
            thread: Some(thread::spawn(move || scanner.run())),
        };
        assert!(
            wait_until(|| first_ended.load(Ordering::SeqCst)),
            "no first scan"
        );
        agent
    }

    fn passes(&self) -> usize {
        self.passes.lock().unwrap().len()
    }

    fn size(&self, film: &str) -> Option<u64> {
        let entry = self
            .index
            .load()
            .get(Kind::Movies, &format!("{film}.mkv"))?;
        Some(entry.size)
    }

    fn last_films(&self) -> Option<i64> {
        self.passes.lock().unwrap().last().unwrap().films
    }

    fn reaches(&self, count: usize) -> bool {
        wait_until(|| self.passes() >= count)
    }

    fn stays_at(&self, count: usize) -> bool {
        thread::sleep(SEVERAL_CHECKS);
        self.passes() == count
    }
}

/// Does not open the file: closing it would end the locks that the server in this process holds.
fn touch(file: &Path) {
    let now = Timespec {
        tv_sec: 0,
        tv_nsec: UTIME_NOW,
    };
    let times = Timestamps {
        last_access: now,
        last_modification: now,
    };
    utimensat(CWD, file, &times, AtFlags::empty()).unwrap();
}

fn load_numbers(database: &Path, faults: &LoadFaults) -> Result<ProviderIndex, Unread> {
    if faults.every_load.load(Ordering::SeqCst) {
        return jellyfin(&database.with_extension("missing")).load();
    }
    if faults.too_many_films.load(Ordering::SeqCst) {
        return Err(Unread::TooMany);
    }
    if !faults.next_load_locked.swap(false, Ordering::SeqCst) {
        return jellyfin(database).load();
    }
    let server = Connection::open(database).unwrap();
    server.execute_batch("BEGIN EXCLUSIVE;").unwrap();
    let index = jellyfin(database).load();
    assert!(index.is_err(), "the lock did not stop the load");
    index
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.stop.request();
        let ended = self.thread.take().unwrap().join();
        if !thread::panicking() {
            ended.unwrap();
        }
    }
}

fn wait_until(mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + LOST;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    predicate()
}

#[test]
fn the_start_and_playback_start_no_scan_but_a_film_does() {
    let library = Library::new();
    let server = library.server();
    server.add_film("one");
    let agent = library.start(|_| {});
    for step in 0..30 {
        server.play(step);
        thread::sleep(Duration::from_millis(120));
    }
    assert_eq!(agent.passes(), 1, "playback started a scan");
    let busy: i64 = server
        .connection
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
        .unwrap();
    assert_eq!(busy, 0, "a reader stopped the checkpoint");
    server.add_film("two");
    assert!(agent.reaches(2), "a new film started no scan");
}

#[test]
fn a_new_a_removed_and_a_renumbered_film_each_start_one_scan() {
    let library = Library::new();
    let server = library.server();
    server.add_film("one");
    let agent = library.start(|_| {});
    for (number, change) in [
        "INSERT INTO BaseItems VALUES ('two', 'MediaBrowser.Controller.Entities.Movies.Movie', '/media/movies/two.mkv', NULL, 5, 0, '')",
        "INSERT INTO BaseItemProviders VALUES ('two', 'Tmdb', '603')",
        "UPDATE BaseItemProviders SET ProviderValue = '604' WHERE ItemId = 'two'",
        "UPDATE BaseItems SET Size = 6 WHERE Id = 'two'",
        "DELETE FROM BaseItems WHERE Id = 'two'",
    ]
    .into_iter()
    .enumerate()
    {
        server.run(change);
        assert!(agent.reaches(number + 2), "no scan after: {change}");
        assert!(agent.stays_at(number + 2), "scans go on after: {change}");
    }
}

#[test]
fn ten_changes_in_a_row_start_two_scans_and_the_last_one_counts() {
    let library = Library::new();
    let server = library.server();
    let distance = Duration::from_secs(6);
    let agent = library.start_with(distance, |_| {});
    server.add_film("film-1");
    assert!(agent.reaches(2), "the first change did not start a scan");
    let second = agent.passes.lock().unwrap()[1].started;
    for number in 2..=10 {
        server.add_film(&format!("film-{number}"));
        thread::sleep(Duration::from_millis(300));
    }
    assert_eq!(agent.passes(), 2, "a change did not wait");
    assert!(agent.reaches(3), "the changes in between were lost");
    let third = agent.passes.lock().unwrap()[2].started;
    assert!(third - second >= distance, "{:?}", third - second);
    assert_eq!(agent.last_films(), Some(10));
    assert!(agent.stays_at(3), "scans go on without a change");
}

#[test]
fn a_stopped_server_without_a_wal_file_is_read_and_its_next_start_noticed() {
    let library = Library::new();
    let server = library.server();
    server.add_film("one");
    drop(server);
    assert!(!library.database.with_extension("db-wal").exists());
    library.set_server_folder(0o555);
    let agent = library.start(|_| {});
    assert!(agent.stays_at(1), "a stopped server started a scan");
    assert_eq!(lines_with(&library.database, "cannot be read"), 0);
    library.set_server_folder(0o755);
    let server = library.server();
    server.add_film("two");
    assert!(agent.reaches(2), "the film after the restart was missed");
    drop(server);
    library.set_server_folder(0o555);
    assert!(agent.stays_at(2), "stopping the server started a scan");
    library.set_server_folder(0o755);
}

#[test]
fn a_broken_database_warns_once_and_the_timed_scans_go_on() {
    let library = Library::new();
    library.server().add_film("one");
    let good = fs::read(&library.database).unwrap();
    let agent = library.start(|config| config.rescan_interval = Duration::from_secs(4));
    for broken in [&b"no database at all"[..], &good[..good.len() / 2], b""] {
        fs::write(&library.database, broken).unwrap();
        let warned = lines_with(&library.database, "missing, locked, damaged");
        let healed = lines_with(&library.database, "can be read again");
        let before = agent.passes();
        assert!(
            wait_until(|| lines_with(&library.database, "missing, locked, damaged") > warned),
            "no warning"
        );
        assert!(agent.reaches(before + 1), "the timed scans stopped");
        thread::sleep(SEVERAL_CHECKS);
        assert_eq!(
            lines_with(&library.database, "missing, locked, damaged"),
            warned + 1
        );
        fs::write(&library.database, &good).unwrap();
        assert!(
            wait_until(|| lines_with(&library.database, "can be read again") > healed),
            "the database did not come back"
        );
    }
}

#[test]
fn numbers_missing_in_a_scan_are_added_when_the_database_comes_back() {
    let library = Library::new();
    let agent = library.start(|_| {});
    assert!(agent.stays_at(1), "a missing database started a scan");
    let server = library.server();
    server.add_film("one");
    assert!(agent.reaches(2), "the new database started no scan");
    assert!(agent.stays_at(2), "scans go on without a change");
}

#[test]
fn a_locked_database_starts_a_scan_only_if_it_changed() {
    let library = Library::new();
    let server = library.server();
    server.add_film("one");
    server.run("PRAGMA journal_mode = DELETE;");
    let agent = library.start(|_| {});
    assert!(wait_until(|| library.published().contains("tt1000001")));
    let lock = |change: &str| {
        let warned = lines_with(&library.database, "missing, locked, damaged");
        server.run("BEGIN EXCLUSIVE;");
        server.run(change);
        touch(&library.database);
        let seen =
            wait_until(|| lines_with(&library.database, "missing, locked, damaged") > warned);
        server.run("COMMIT;");
        assert!(seen, "the lock was not met");
    };
    lock("");
    assert!(agent.stays_at(1), "a lock alone started a scan");
    lock("UPDATE BaseItemProviders SET ProviderValue = 'tt1000002';");
    assert!(agent.reaches(2), "the change behind the lock was lost");
}

#[test]
fn entries_that_only_the_wal_file_holds_are_named_as_missing_once() {
    let library = Library::new();
    let server = library.server();
    server.add_film("one");
    server.run("PRAGMA wal_checkpoint(TRUNCATE);");
    server.add_film("two");
    let side_files = |mode| {
        for name in ["jellyfin.db-wal", "jellyfin.db-shm"] {
            let path = library.temp.path().join("server").join(name);
            fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
        }
    };
    side_files(0o000);
    let agent = library.start(|_| {});
    server.add_film("three");
    assert!(agent.stays_at(1));
    assert_eq!(lines_with(&library.database, "cannot be read; new"), 1);
    side_files(0o600);
    server.add_film("four");
    assert!(agent.reaches(2), "readable again, but no scan");
}

#[test]
fn a_database_locked_only_while_it_is_loaded_is_loaded_again_soon() {
    let library = Library::new();
    let server = library.server();
    server.run("PRAGMA journal_mode = DELETE;");
    server.add_film("one");
    let agent = library.start_with(Duration::from_secs(3), |_| {});
    assert!(wait_until(|| library.published().contains("tt1000001")));
    library
        .faults
        .next_load_locked
        .store(true, Ordering::SeqCst);
    server.run("UPDATE BaseItemProviders SET ProviderValue = 'tt1000002';");
    assert!(agent.reaches(2), "the new number started no scan");
    let warnings = || lines_with(&library.database, "during the scan");
    assert!(wait_until(|| warnings() == 1), "no warning");
    assert!(
        library.published().contains("tt1000001"),
        "the film lost its number"
    );
    assert!(
        wait_until(|| library.published().contains("tt1000002")),
        "the new number was lost"
    );
    assert_eq!((agent.passes(), warnings()), (3, 1));
    server.run("DELETE FROM BaseItemProviders;");
    assert!(
        wait_until(|| !library.published().contains("tt1000002")),
        "the removed number stayed"
    );
    assert!(agent.stays_at(4), "scans go on after a good load");
}

#[test]
fn a_replaced_film_does_not_get_the_numbers_of_the_old_one() {
    let library = Library::new();
    library.write_film("two", 1_048_577);
    let server = library.server();
    server.add_film("one");
    server.add_film("two");
    let agent = library.start(|_| {});
    let numbers = || library.published().matches("tt1000001").count();
    assert!(wait_until(|| numbers() == 2), "{}", library.published());
    library.faults.every_load.store(true, Ordering::SeqCst);
    library.write_film("two", 2_000_000);
    server.run("UPDATE BaseItems SET Size = 2000000 WHERE Id = 'two';");
    assert!(wait_until(|| agent.size("two") == Some(2_000_000)));
    assert_eq!(numbers(), 1, "{}", library.published());
}

#[test]
fn a_database_that_never_loads_is_tried_less_and_less_often() {
    let library = Library::new();
    let server = library.server();
    server.run("PRAGMA journal_mode = DELETE;");
    server.add_film("one");
    library.faults.every_load.store(true, Ordering::SeqCst);
    let distance = Duration::from_millis(1_500);
    let agent = library.start_with(distance, |config| {
        config.media_db_check_interval = Duration::ZERO;
    });
    thread::sleep(Duration::from_secs(16));
    let starts: Vec<Instant> = agent
        .passes
        .lock()
        .unwrap()
        .iter()
        .map(|pass| pass.started)
        .collect();
    let waits: Vec<Duration> = starts.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert_eq!(waits.len(), 3, "{waits:?}");
    assert!(waits[1] >= distance * 2, "{waits:?}");
    assert!(waits[2] >= distance * 4, "{waits:?}");
    assert_eq!(
        lines_with(&library.database, "during the scan: missing, locked"),
        1
    );
}

#[test]
fn zero_leaves_the_database_alone() {
    let library = Library::new();
    let server = library.server();
    let agent = library.start(|config| config.media_db_check_interval = Duration::ZERO);
    server.add_film("two");
    assert!(agent.stays_at(1), "the switched off check started a scan");
}

#[test]
fn a_webhook_call_looks_at_folders_and_databases_at_once() {
    let library = Library::new();
    let server = library.server();
    let agent = library.start(|config| config.media_db_check_interval = Duration::ZERO);
    agent.trigger.look_soon();
    assert!(agent.stays_at(1), "a call without a change started a scan");
    library.write_film("two", 1_048_577);
    agent.trigger.look_soon();
    assert!(agent.reaches(2), "the new file was not noticed");
    server.add_film("two");
    agent.trigger.look_soon();
    assert!(agent.reaches(3), "the new entry was not noticed");
    assert!(agent.stays_at(3), "scans go on without a call");
    library.write_film("three", 1_048_577);
    assert!(agent.stays_at(3), "the agent looks again without a call");
}

#[test]
fn many_webhook_calls_share_one_look_and_the_last_one_counts() {
    let library = Library::new();
    drop(library.server());
    let distance = Duration::from_secs(50);
    let agent = library.start_with(distance, |config| {
        config.media_db_check_interval = Duration::ZERO;
    });
    fs::write(&library.database, "no database").unwrap();
    let first_call = Instant::now();
    agent.trigger.look_soon();
    assert!(wait_until(|| lines_with(
        &library.database,
        "cannot be read"
    ) == 1));
    library.write_film("two", 1_048_577);
    let until = Instant::now() + Duration::from_secs(4);
    while Instant::now() < until {
        agent.trigger.look_soon();
        thread::sleep(Duration::from_millis(1));
    }
    assert!(agent.reaches(2), "the last call was lost");
    let second = agent.passes.lock().unwrap()[1].started;
    assert!(
        second - first_call >= distance / 10,
        "the calls were not held back"
    );
}

#[test]
fn a_change_found_by_a_webhook_call_during_the_distance_is_scanned_at_its_end() {
    let library = Library::new();
    let distance = Duration::from_secs(6);
    let agent = library.start_with(distance, |_| {});
    library.write_film("two", 1_048_577);
    agent.trigger.look_soon();
    assert!(agent.reaches(2), "the first change did not start a scan");
    let second = agent.passes.lock().unwrap()[1].started;
    thread::sleep(Duration::from_millis(100));
    library.write_film("three", 1_048_577);
    agent.trigger.look_soon();
    thread::sleep(Duration::from_secs(3));
    assert_eq!(agent.passes(), 2, "the change did not wait");
    assert!(agent.reaches(3), "the change was lost");
    let third = agent.passes.lock().unwrap()[2].started;
    assert!(third - second >= distance, "{:?}", third - second);
}

#[test]
fn a_database_with_too_many_films_is_named_once_and_not_tried_again_soon() {
    let library = Library::new();
    let server = library.server();
    server.add_film("one");
    library.faults.too_many_films.store(true, Ordering::SeqCst);
    let agent = library.start(|_| {});
    assert!(agent.stays_at(1), "it was tried again without a change");
    server.add_film("two");
    assert!(agent.reaches(2), "a new film started no scan");
    assert!(agent.stays_at(2), "it was tried again without a change");
    let named = lines_with(&library.database, "it has more than 229376 films");
    assert_eq!(named, 1);
}

#[test]
fn a_database_that_grows_too_large_again_is_named_again() {
    let library = Library::new();
    let server = library.server();
    server.add_film("one");
    let named = || lines_with(&library.database, "it has more than 229376 films");
    library.faults.too_many_films.store(true, Ordering::SeqCst);
    let agent = library.start(|_| {});
    assert!(wait_until(|| named() == 1));
    let away = library.temp.path().join("away");
    fs::rename(library.film("one"), &away).unwrap();
    server.add_film("two");
    assert!(agent.reaches(2), "a new film started no scan");
    fs::rename(&away, library.film("one")).unwrap();
    server.add_film("three");
    assert!(agent.reaches(3), "a new film started no scan");
    assert!(agent.stays_at(3), "it was tried again without a change");
    assert_eq!(named(), 1, "a scan without a film read no database");
    library.faults.too_many_films.store(false, Ordering::SeqCst);
    server.add_film("four");
    assert!(agent.reaches(4), "a new film started no scan");
    assert!(agent.stays_at(4), "it was tried again without a change");
    library.faults.too_many_films.store(true, Ordering::SeqCst);
    server.add_film("five");
    assert!(agent.reaches(5), "a new film started no scan");
    assert!(wait_until(|| named() == 2), "it is not named again");
}

#[test]
fn a_film_that_is_still_copied_is_looked_at_again_soon() {
    for first_size in [1_048_577, 10] {
        let library = Library::new();
        library.write_film("copied", first_size);
        let film = File::options()
            .write(true)
            .open(library.film("copied"))
            .unwrap();
        film.set_modified(SystemTime::now()).unwrap();
        let agent = library.start_with(Duration::from_secs(1), |config| {
            config.media_db_check_interval = Duration::ZERO;
        });
        film.set_len(5_000_000).unwrap();
        assert!(
            wait_until(|| agent.size("copied") == Some(5_000_000)),
            "{:?}",
            agent.size("copied")
        );
        let passes = agent.passes();
        assert!(agent.stays_at(passes), "scans go on after the copy");
    }
}

fn film_written_before(library: &Library, age: Duration) -> File {
    library.write_film("copied", 1_048_577);
    let film = File::options()
        .write(true)
        .open(library.film("copied"))
        .unwrap();
    film.set_modified(SystemTime::now() - age).unwrap();
    film
}

#[test]
fn a_copy_that_goes_on_after_a_pause_gets_its_final_size() {
    let library = Library::new();
    let film = film_written_before(&library, Duration::from_secs(600));
    let agent = library.start_with(Duration::from_secs(1), |_| {});
    let grows_to = |size| {
        film.set_len(size).unwrap();
        assert!(
            wait_until(|| agent.size("copied") == Some(size)),
            "{size} {:?}",
            agent.size("copied")
        );
    };
    assert!(agent.stays_at(1), "a still film started a scan");
    grows_to(2_000_000);
    assert!(agent.stays_at(2), "one stop started more than one scan");
    grows_to(3_000_000);
    fs::rename(library.film("copied"), library.film("away")).unwrap();
    assert!(agent.stays_at(3), "a missing film started a scan");
    fs::rename(library.film("away"), library.film("copied")).unwrap();
    grows_to(4_000_000);
    film.set_len(5_000_000).unwrap();
    film.set_modified(SystemTime::UNIX_EPOCH).unwrap();
    assert!(
        wait_until(|| agent.size("copied") == Some(5_000_000)),
        "a copy that gets its old date at the end was lost"
    );
}

#[test]
fn a_film_is_not_looked_at_any_more_an_hour_after_its_last_change() {
    let library = Library::new();
    let film = film_written_before(&library, Duration::from_secs(3_598));
    let agent = library.start_with(Duration::from_secs(1), |config| {
        config.media_db_check_interval = Duration::ZERO;
    });
    thread::sleep(SEVERAL_CHECKS);
    film.set_len(2_000_000).unwrap();
    assert!(agent.stays_at(1), "the film is still looked at");
}

#[test]
fn a_film_that_is_written_for_hours_starts_one_scan_after_its_end() {
    let library = Library::new();
    library.write_film("recording", 1_048_577);
    let mut film = File::options()
        .append(true)
        .open(library.film("recording"))
        .unwrap();
    film.set_modified(SystemTime::now()).unwrap();
    let agent = library.start_with(Duration::from_secs(1), |_| {});
    let until = Instant::now() + Duration::from_secs(9);
    while Instant::now() < until {
        film.write_all(b"more").unwrap();
        agent.trigger.look_soon();
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(agent.passes(), 1, "a growing film started scans");
    let size = film.metadata().unwrap().len();
    assert!(wait_until(|| agent.size("recording") == Some(size)));
    assert!(agent.stays_at(2), "scans go on after the end");
}

#[test]
fn a_linked_film_that_is_still_copied_is_looked_at_again_soon() {
    for first_size in [1_048_577, 10] {
        let library = Library::new();
        // Too deep for the scan, so only the link leads to it.
        let target = format!("{}target.mkv", "deep/".repeat(70));
        let path = library.temp.path().join("movies").join(&target);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let film = File::create(path).unwrap();
        film.set_len(first_size).unwrap();
        std::os::unix::fs::symlink(target, library.film("linked")).unwrap();
        let agent = library.start_with(Duration::from_secs(1), |config| {
            config.media_db_check_interval = Duration::ZERO;
        });
        film.set_len(5_000_000).unwrap();
        assert!(
            wait_until(|| agent.size("linked") == Some(5_000_000)),
            "{:?}",
            agent.size("linked")
        );
    }
}

fn plex_server(path: &Path) -> Connection {
    let connection = Connection::open(path).unwrap();
    connection
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE metadata_items (id INTEGER PRIMARY KEY, metadata_type INTEGER, parent_id INTEGER, guid TEXT, updated_at INTEGER);
             CREATE TABLE tags (id INTEGER PRIMARY KEY, tag TEXT);
             CREATE TABLE taggings (id INTEGER PRIMARY KEY, metadata_item_id INTEGER, tag_id INTEGER);
             CREATE TABLE media_items (id INTEGER PRIMARY KEY, metadata_item_id INTEGER);
             CREATE TABLE media_parts (id INTEGER PRIMARY KEY, file TEXT, size INTEGER, media_item_id INTEGER);
             CREATE TABLE metadata_item_settings (guid TEXT, view_offset INTEGER);
             INSERT INTO metadata_items VALUES (1, 1, NULL, 'plex://movie/1', 0), (2, 1, NULL, 'plex://movie/2', 0);
             INSERT INTO media_items VALUES (1, 1), (2, 2);
             INSERT INTO media_parts VALUES (1, '/m/one.mkv', 5, 1), (2, '/m/two.mkv', 6, 2);",
        )
        .unwrap();
    connection
}

#[test]
fn the_plex_fingerprint_follows_films_and_numbers_only() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("plex.db");
    let server = plex_server(&path);
    let mut last = plex(&path).fingerprint().unwrap();
    for (change, counts) in [
        (
            "INSERT INTO metadata_item_settings VALUES ('plex://movie/1', 90)",
            false,
        ),
        ("UPDATE metadata_items SET updated_at = 7", false),
        (
            "INSERT INTO metadata_items VALUES (9, 10, NULL, 'plex://track/9', 0); INSERT INTO media_items VALUES (9, 9); INSERT INTO media_parts VALUES (9, '/music/song.flac', 7, 9)",
            false,
        ),
        (
            "INSERT INTO tags VALUES (1, 'Comedy'); INSERT INTO taggings VALUES (1, 1, 1)",
            false,
        ),
        (
            "INSERT INTO tags VALUES (2, 'imdb://tt1000001'); INSERT INTO taggings VALUES (2, 1, 2)",
            true,
        ),
        (
            "UPDATE tags SET tag = 'imdb://tt1000002' WHERE id = 2",
            true,
        ),
        ("UPDATE media_parts SET size = 8 WHERE id = 1", true),
        (
            "UPDATE media_parts SET file = '/m/three.mkv' WHERE id = 1",
            true,
        ),
        (
            "INSERT INTO metadata_items VALUES (3, 4, 2, 'plex://episode/3', 0); INSERT INTO media_items VALUES (3, 3); INSERT INTO media_parts VALUES (3, '/tv/e.mkv', 9, 3)",
            true,
        ),
        ("DELETE FROM media_parts WHERE id = 2", true),
        ("DELETE FROM taggings WHERE id = 2", true),
    ] {
        server.execute_batch(change).unwrap();
        let now = plex(&path).fingerprint().unwrap();
        assert_eq!(now != last, counts, "{change}");
        assert!(!now.outdated);
        last = now;
    }
    server
        .execute_batch("ALTER TABLE media_parts DROP COLUMN size;")
        .unwrap();
    assert!(plex(&path).fingerprint().is_ok());
    assert!(jellyfin(&path).fingerprint().is_err());
}
