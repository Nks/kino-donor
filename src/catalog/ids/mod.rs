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
    use std::time::{Duration, Instant};

    use rusqlite::config::DbConfig;
    use rusqlite::limits::Limit;
    use rusqlite::types::ValueRef;
    use rusqlite::{Connection, OpenFlags, Row};

    use super::watch::{Fingerprint, holds_data, side_file};

    pub const MAX_VALUE_BYTES: usize = 4 * 1024;
    pub const LOAD_TIMEOUT: Duration = Duration::from_secs(30);
    const SQLITE_LENGTH_LIMIT: i32 = 1024 * 1024;
    const SQLITE_READONLY_CANTINIT: i32 = 1544;

    /// `None` for a value of the wrong kind or length, `Some(None)` for NULL.
    pub fn text<'r>(row: &'r Row<'_>, column: usize) -> Option<Option<&'r str>> {
        let value = row.get_ref(column).ok()?.as_str_or_null().ok()?;
        (value.map_or(0, str::len) <= MAX_VALUE_BYTES).then_some(value)
    }

    /// `None` for a value of the wrong kind, `Some(None)` for NULL.
    pub fn integer(row: &Row<'_>, column: usize) -> Option<Option<i64>> {
        row.get_ref(column).ok()?.as_i64_or_null().ok()
    }

    /// Runs the first query that fits the tables of this database. A row for which `keep` returns
    /// `None` is left out.
    pub fn for_each_row(
        connection: &Connection,
        variants: &[&str],
        mut keep: impl FnMut(&Row<'_>) -> Option<()>,
    ) -> Option<()> {
        let mut statement = variants
            .iter()
            .find_map(|query| connection.prepare(query).ok())?;
        let mut rows = statement.query([]).ok()?;
        while let Some(row) = rows.next().ok()? {
            keep(row);
        }
        Some(())
    }

    pub struct Opened {
        pub connection: Connection,
        pub outdated: bool,
    }

    pub fn open_database(path: &Path, timeout: Duration) -> Option<Opened> {
        let path = &path.canonicalize().ok()?;
        let is_file = |path: &Path| fs::metadata(path).map(|metadata| metadata.is_file());
        let sides = ["-wal", "-shm", "-journal"].map(|end| side_file(path, end));
        if !is_file(path).unwrap_or(false)
            || !sides.iter().all(|side| is_file(side).unwrap_or(true))
        {
            return None;
        }
        match open_path(path, timeout) {
            Ok(connection) => Some(Opened {
                connection,
                outdated: false,
            }),
            Err(error) if cannot_open(&error) => {
                let connection = open_immutable(immutable_uri(path), timeout).ok()?;
                Some(Opened {
                    connection,
                    outdated: holds_data(&side_file(path, "-wal")),
                })
            }
            Err(_) => None,
        }
    }

    pub fn fingerprint(path: &Path, queries: &[&[&str]]) -> Option<Fingerprint> {
        let Opened {
            connection,
            outdated,
        } = open_database(path, LOAD_TIMEOUT)?;
        let mut sum = 0_u64;
        for variants in queries {
            for_each_row(&connection, variants, |row| {
                let mut hasher = DefaultHasher::new();
                for value in (0..).map_while(|column| row.get_ref(column).ok()) {
                    match value {
                        ValueRef::Null => hasher.write_u8(0),
                        ValueRef::Integer(value) => value.hash(&mut hasher),
                        ValueRef::Real(value) => value.to_bits().hash(&mut hasher),
                        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => bytes.hash(&mut hasher),
                    }
                }
                sum = sum.wrapping_add(hasher.finish());
                Some(())
            })?;
        }
        Some(Fingerprint { sum, outdated })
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
        connection.set_limit(Limit::SQLITE_LIMIT_LENGTH, SQLITE_LENGTH_LIMIT)?;
        connection.execute_batch("PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;")?;
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
        let started = Instant::now();
        connection.progress_handler(1000, Some(move || started.elapsed() >= timeout))?;
        connection.prepare("SELECT 1 FROM sqlite_master LIMIT 1")?;
        Ok(())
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

    use std::time::Duration;

    use rusqlite::Connection;
    use rusqlite::config::DbConfig;
    use rusqlite::limits::Limit;

    use super::database;

    fn open_connection() -> (tempfile::TempDir, Connection) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("test.db");
        drop(Connection::open(&path).unwrap());
        let opened = database::open_database(&path, Duration::from_secs(1)).unwrap();
        assert!(!opened.outdated);
        (temp, opened.connection)
    }

    #[test]
    fn defensive_db_config_is_enabled() {
        let (_temp, connection) = open_connection();
        assert!(
            connection
                .db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE)
                .unwrap()
        );
    }

    #[test]
    fn sqlite_length_limit_is_one_mib() {
        let (_temp, connection) = open_connection();
        assert_eq!(
            connection.limit(Limit::SQLITE_LIMIT_LENGTH).unwrap(),
            1024 * 1024
        );
    }
}
