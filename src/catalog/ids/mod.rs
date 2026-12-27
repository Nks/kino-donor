pub mod merge;
pub mod nfo;

#[cfg(feature = "media-dbs")]
pub mod jellyfin;
#[cfg(feature = "media-dbs")]
pub mod plex;
#[cfg_attr(not(feature = "media-dbs"), allow(dead_code))]
pub mod watch;

pub use nfo::{parse_guid_ids, parse_provider_urls_only};

#[cfg(feature = "media-dbs")]
mod database {
    use std::fs;
    use std::hash::{DefaultHasher, Hash, Hasher};
    use std::path::{Path, PathBuf};
    use std::sync::mpsc;
    use std::sync::{Mutex, PoisonError};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use log::warn;
    use rusqlite::config::DbConfig;
    use rusqlite::limits::Limit;
    use rusqlite::types::ValueRef;
    use rusqlite::{Connection, ErrorCode, OpenFlags, Row};

    use super::watch::{Fingerprint, Unread, holds_data, side_file};

    const MAX_VALUE_BYTES: usize = 4 * 1024;
    const MAX_KEPT_BYTES: usize = 160 * 1024 * 1024;
    pub const LOAD_TIMEOUT: Duration = Duration::from_secs(30);
    /// SQLite looks at the clock only between two steps, and one step can be long.
    const STEP_GRACE: Duration = Duration::from_secs(10);
    const PAUSE_AFTER_SLOW_READ: Duration = Duration::from_secs(600);
    const SQLITE_LENGTH_LIMIT: i32 = 1024 * 1024;
    const SQLITE_READONLY_CANTINIT: i32 = 1544;
    /// The heap limit counts for the whole process. The cache size has to follow the first look at
    /// the schema, because that sets it to a value from the file.
    const SETTINGS: &str = "PRAGMA hard_heap_limit = 33554432; PRAGMA temp_store = MEMORY; \
        PRAGMA query_only = ON; PRAGMA trusted_schema = OFF; PRAGMA cell_size_check = ON; \
        SELECT 1 FROM sqlite_schema LIMIT 1; PRAGMA cache_size = -2000;";

    /// Virtual tables and generated columns run code that the file chooses, and one call of a function
    /// can take minutes. SQLite reads a name up to its first zero byte, and so does `printf`.
    const IS_UNUSUAL: &str = "SELECT CASE WHEN EXISTS (SELECT 1 FROM sqlite_schema \
        WHERE printf('%s', name) = ?1 COLLATE NOCASE AND sql NOT LIKE 'CREATE TABLE %') \
        THEN TRUE ELSE EXISTS (SELECT 1 FROM pragma_table_xinfo(?1) WHERE hidden <> 0) END";

    struct SlowRead {
        path: PathBuf,
        reason: Unread,
        pause_until: Instant,
        reader: JoinHandle<()>,
    }

    static SLOW_READS: Mutex<Vec<SlowRead>> = Mutex::new(Vec::new());

    /// `None` for a value of the wrong kind or length, `Some(None)` for NULL.
    pub fn text<'r>(row: &'r Row<'_>, column: usize) -> Option<Option<&'r str>> {
        let value = row.get_ref(column).ok()?.as_str_or_null().ok()?;
        (value.map_or(0, str::len) <= MAX_VALUE_BYTES).then_some(value)
    }

    /// `None` for a value of the wrong kind, `Some(None)` for NULL.
    pub fn integer(row: &Row<'_>, column: usize) -> Option<Option<i64>> {
        row.get_ref(column).ok()?.as_i64_or_null().ok()
    }

    pub struct Database {
        pub connection: Connection,
        pub outdated: bool,
        kept_bytes: usize,
    }

    impl Database {
        /// Runs the first query that fits the tables of this database. `keep` returns how much
        /// memory the row takes from now on, or `None` if it is left out.
        pub fn for_each_row(
            &mut self,
            variants: &[&str],
            mut keep: impl FnMut(&Row<'_>) -> Option<usize>,
        ) -> Result<(), Unread> {
            for query in variants {
                let mut statement = match self.connection.prepare(query) {
                    Ok(statement) => statement,
                    Err(error) if names_something_missing(&error) => continue,
                    Err(error) => return Err(reason(&error)),
                };
                let mut rows = statement.query([]).map_err(|error| reason(&error))?;
                while let Some(row) = rows.next().map_err(|error| reason(&error))? {
                    self.kept_bytes += keep(row).unwrap_or(0);
                    if self.kept_bytes > MAX_KEPT_BYTES {
                        return Err(Unread::TooLarge);
                    }
                }
                return Ok(());
            }
            Err(Unread::Broken)
        }

        fn holds_only_plain_tables(&self, tables: &[&str]) -> rusqlite::Result<bool> {
            let mut statement = self.connection.prepare(IS_UNUSUAL)?;
            for table in tables {
                if statement.query_row([table], |row| row.get(0))? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
    }

    pub fn load<T: Send + 'static>(
        path: &Path,
        timeout: Duration,
        tables: &'static [&str],
        collect: impl FnOnce(&mut Database) -> Result<T, Unread> + Send + 'static,
    ) -> Option<T> {
        read(path, timeout, tables, collect)
            .inspect_err(|reason| {
                if *reason != Unread::Broken {
                    warn!("no film numbers from {}: {reason}", path.display());
                }
            })
            .ok()
    }

    pub fn fingerprint(
        path: &Path,
        tables: &'static [&str],
        queries: &'static [&[&str]],
    ) -> Result<Fingerprint, Unread> {
        read(path, LOAD_TIMEOUT, tables, move |database| {
            let mut sum = 0_u64;
            for variants in queries {
                database.for_each_row(variants, |row| {
                    let mut hasher = DefaultHasher::new();
                    for value in (0..).map_while(|column| row.get_ref(column).ok()) {
                        match value {
                            ValueRef::Null => hasher.write_u8(0),
                            ValueRef::Integer(value) => value.hash(&mut hasher),
                            ValueRef::Real(value) => value.to_bits().hash(&mut hasher),
                            ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
                                bytes.hash(&mut hasher)
                            }
                        }
                    }
                    sum = sum.wrapping_add(hasher.finish());
                    None
                })?;
            }
            Ok(Fingerprint {
                sum,
                outdated: database.outdated,
            })
        })
    }

    fn read<T: Send + 'static>(
        path: &Path,
        timeout: Duration,
        tables: &'static [&str],
        work: impl FnOnce(&mut Database) -> Result<T, Unread> + Send + 'static,
    ) -> Result<T, Unread> {
        let target = path.to_owned();
        read_in_thread(path, timeout + STEP_GRACE, move || {
            let mut database = open_database(&target, timeout)?;
            match database.holds_only_plain_tables(tables) {
                Ok(true) => work(&mut database),
                Ok(false) => Err(Unread::Broken),
                Err(error) => Err(reason(&error)),
            }
        })
    }

    /// A thread of its own, because nothing ends a read that hangs in the file system, for example
    /// at a named pipe that took the place of the database after the check.
    pub(super) fn read_in_thread<T: Send + 'static>(
        path: &Path,
        limit: Duration,
        work: impl FnOnce() -> Result<T, Unread> + Send + 'static,
    ) -> Result<T, Unread> {
        let started = Instant::now();
        let mut slow_reads = SLOW_READS.lock().unwrap_or_else(PoisonError::into_inner);
        slow_reads.retain(|slow| slow.pause_until > started || !slow.reader.is_finished());
        if let Some(slow) = slow_reads.iter().find(|slow| slow.path == path) {
            return Err(slow.reason);
        }
        drop(slow_reads);
        let (sender, receiver) = mpsc::channel();
        let reader = thread::Builder::new()
            .name("media-database".to_owned())
            .spawn(move || {
                let _ = sender.send(work());
            })
            .map_err(|_| Unread::Broken)?;
        let result = receiver.recv_timeout(limit).unwrap_or(Err(Unread::TooSlow));
        if let Err(reason) = result
            && started.elapsed() >= limit / 2
        {
            let mut slow_reads = SLOW_READS.lock().unwrap_or_else(PoisonError::into_inner);
            slow_reads.push(SlowRead {
                path: path.to_owned(),
                reason,
                pause_until: Instant::now() + PAUSE_AFTER_SLOW_READ,
                reader,
            });
        }
        result
    }

    pub(super) fn open_database(path: &Path, timeout: Duration) -> Result<Database, Unread> {
        let path = path.canonicalize().map_err(|_| Unread::Broken)?;
        let is_file = |path: &Path| fs::metadata(path).map(|metadata| metadata.is_file());
        let sides = ["-wal", "-shm", "-journal"].map(|end| side_file(&path, end));
        if !is_file(&path).unwrap_or(false)
            || !sides.iter().all(|side| is_file(side).unwrap_or(true))
        {
            return Err(Unread::Broken);
        }
        let (connection, outdated) = match open_path(&path, timeout) {
            Err(error) if cannot_open(&error) => (
                open_immutable(immutable_uri(&path), timeout),
                holds_data(&side_file(&path, "-wal")),
            ),
            opened => (opened, false),
        };
        Ok(Database {
            connection: connection.map_err(|error| reason(&error))?,
            outdated,
            kept_bytes: 0,
        })
    }

    fn reason(error: &rusqlite::Error) -> Unread {
        match error.sqlite_error_code() {
            Some(ErrorCode::OperationInterrupted) => Unread::TooSlow,
            Some(ErrorCode::OutOfMemory | ErrorCode::TooBig) => Unread::TooLarge,
            _ => Unread::Broken,
        }
    }

    fn names_something_missing(error: &rusqlite::Error) -> bool {
        matches!(error, rusqlite::Error::SqlInputError { .. })
            || error.sqlite_error_code() == Some(ErrorCode::Unknown)
    }

    fn open_path(path: &Path, timeout: Duration) -> rusqlite::Result<Connection> {
        let mut connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        configure(&mut connection, timeout)?;
        Ok(connection)
    }

    fn open_immutable(uri: PathBuf, timeout: Duration) -> rusqlite::Result<Connection> {
        let mut connection = Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )?;
        configure(&mut connection, timeout)?;
        Ok(connection)
    }

    fn configure(connection: &mut Connection, timeout: Duration) -> rusqlite::Result<()> {
        let started = Instant::now();
        connection.progress_handler(1000, Some(move || started.elapsed() >= timeout))?;
        connection.set_limit(Limit::SQLITE_LIMIT_LENGTH, SQLITE_LENGTH_LIMIT)?;
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_VIEW, false)?;
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?;
        connection.execute_batch(SETTINGS)
    }

    fn cannot_open(error: &rusqlite::Error) -> bool {
        let wal_cannot_initialize = match error {
            rusqlite::Error::SqliteFailure(error, _) => {
                error.extended_code.get() == SQLITE_READONLY_CANTINIT
            }
            _ => false,
        };
        error.sqlite_error_code() == Some(rusqlite::ErrorCode::CannotOpen)
            || wal_cannot_initialize
            || error.to_string().contains("cannot open")
    }

    fn immutable_uri(absolute: &Path) -> PathBuf {
        let encoded = encode_uri_path(absolute.as_os_str().as_encoded_bytes());
        PathBuf::from(format!("file://{encoded}?mode=ro&immutable=1"))
    }

    fn encode_uri_path(bytes: &[u8]) -> String {
        let mut encoded = String::new();
        for byte in bytes {
            let value = *byte;
            match value {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                    encoded.push(char::from(value))
                }
                _ => encoded.push_str(&format!("%{value:02X}")),
            }
        }
        encoded
    }
}

#[cfg(all(test, feature = "media-dbs"))]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented
    )]

    use std::time::{Duration, Instant};

    use rusqlite::Connection;
    use rusqlite::config::DbConfig;
    use rusqlite::limits::Limit;

    use super::database::{open_database, read_in_thread};
    use super::watch::Unread;

    #[test]
    fn a_file_is_opened_with_the_limits_for_hostile_files() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("test.db");
        let server = Connection::open(&path).unwrap();
        server
            .execute_batch("CREATE TABLE films (id); PRAGMA default_cache_size = 1000000;")
            .unwrap();
        let opened = open_database(&path, Duration::from_secs(1)).unwrap();
        assert!(!opened.outdated);
        let connection = opened.connection;
        for (config, expected) in [
            (DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true),
            (DbConfig::SQLITE_DBCONFIG_ENABLE_VIEW, false),
            (DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false),
            (DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false),
        ] {
            assert_eq!(connection.db_config(config).unwrap(), expected);
        }
        let length = connection.limit(Limit::SQLITE_LIMIT_LENGTH).unwrap();
        assert_eq!(length, 1024 * 1024);
        for (setting, expected) in [
            ("hard_heap_limit", 32 * 1024 * 1024),
            ("cache_size", -2000),
            ("temp_store", 2),
            ("query_only", 1),
            ("cell_size_check", 1),
            ("mmap_size", 0),
        ] {
            let value: i64 = connection
                .query_row(&format!("PRAGMA {setting}"), [], |row| row.get(0))
                .unwrap();
            assert_eq!(value, expected, "{setting}");
        }
    }

    #[test]
    fn a_read_that_hangs_or_fails_slowly_is_not_started_again() {
        let temp = tempfile::tempdir().unwrap();
        let limit = Duration::from_millis(400);
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let path = |name: &str| temp.path().join(name);
        let started = Instant::now();
        let hanging = read_in_thread(&path("hanging"), limit, move || {
            let _ = wait.recv();
            Ok(())
        });
        assert_eq!(hanging, Err(Unread::TooSlow));
        assert!(started.elapsed() >= limit);
        let slow = read_in_thread(&path("slow"), limit, move || -> Result<(), _> {
            std::thread::sleep(limit / 2);
            Err(Unread::TooLarge)
        });
        assert_eq!(slow, Err(Unread::TooLarge));
        for (name, reason) in [("hanging", Unread::TooSlow), ("slow", Unread::TooLarge)] {
            let next = read_in_thread(&path(name), limit, || Ok(()));
            assert_eq!(next, Err(reason));
        }
        let quick = read_in_thread(&path("other"), limit, || -> Result<(), _> {
            Err(Unread::Broken)
        });
        assert_eq!(quick, Err(Unread::Broken));
        let other = read_in_thread(&path("other"), limit, || Ok(1));
        assert_eq!(other, Ok(1));
        drop(release);
    }
}
