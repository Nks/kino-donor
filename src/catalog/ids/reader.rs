//! What runs in the child process that reads a media database. SQLite is C code and the file is
//! hostile, so nothing here may be needed to keep the agent safe: that is the work of the sandbox.

use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use rusqlite::config::DbConfig;
use rusqlite::limits::Limit;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, OpenFlags, Row};

use super::database::{MAX_VALUE_BYTES, NEEDS_MORE_MEMORY};
use super::merge::Numbers;
use super::watch::{holds_data, side_file};
use super::{jellyfin, plex};
use crate::types::ProviderIds;

const SQLITE_LENGTH_LIMIT: i32 = 1024 * 1024;
const SQLITE_READONLY_CANTINIT: i32 = 1544;
/// The cache size has to follow the first look at the schema, because that sets it to a value from
/// the file.
const SETTINGS: &str = "PRAGMA temp_store = MEMORY; PRAGMA query_only = ON; \
    PRAGMA trusted_schema = OFF; PRAGMA cell_size_check = ON; \
    SELECT 1 FROM sqlite_schema LIMIT 1; PRAGMA cache_size = -2000;";

pub type Done = Result<(), Box<dyn Error>>;

/// Each query is a list of variants; the first one that fits the tables of the database counts.
pub type Query = &'static [&'static str];

pub fn main(args: &[OsString]) -> ExitCode {
    let mut out = BufWriter::new(io::stdout().lock());
    let done = match args {
        [server, wanted, path] => answer(server.to_str(), wanted.to_str(), path.as_ref(), &mut out),
        _ => Err("it needs a server, a question and a path".into()),
    };
    let Err(error) = done.and_then(|()| Ok(out.flush()?)) else {
        return ExitCode::SUCCESS;
    };
    eprintln!("{error}");
    let code = error.downcast_ref::<rusqlite::Error>();
    match code.and_then(rusqlite::Error::sqlite_error_code) {
        Some(ErrorCode::OutOfMemory | ErrorCode::TooBig) => ExitCode::from(NEEDS_MORE_MEMORY),
        _ => ExitCode::FAILURE,
    }
}

fn answer(server: Option<&str>, wanted: Option<&str>, path: &Path, out: &mut dyn Write) -> Done {
    let (database, outdated) = open_database(path)?;
    match (server, wanted) {
        (Some("plex"), Some("numbers")) => plex::write_videos(&database, out),
        (Some("jellyfin"), Some("numbers")) => jellyfin::write_videos(&database, out),
        (Some("plex"), Some("fingerprint")) => {
            write_fingerprint(&database, outdated, &plex::QUERIES, out)
        }
        (Some("jellyfin"), Some("fingerprint")) => {
            write_fingerprint(&database, outdated, &jellyfin::QUERIES, out)
        }
        _ => Err("unknown server or question".into()),
    }
}

fn write_fingerprint(
    database: &Connection,
    outdated: bool,
    queries: &[Query],
    out: &mut dyn Write,
) -> Done {
    let mut sum = 0_u64;
    for query in queries {
        for_each_row(database, query, |row| {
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
            Ok(())
        })?;
    }
    Ok(write!(out, "{sum}\t{outdated}\0")?)
}

pub fn write_video(out: &mut dyn Write, numbers: Numbers, size: u64, path: &str) -> io::Result<()> {
    if numbers.is_empty() || path.contains('\0') {
        return Ok(());
    }
    let ids = ProviderIds::from(numbers);
    for number in [ids.imdb, ids.tmdb, ids.tvdb] {
        write!(out, "{}\t", number.unwrap_or_default())?;
    }
    write!(out, "{size}\t{path}\0")
}

pub fn for_each_row(
    database: &Connection,
    query: Query,
    mut visit: impl FnMut(&Row<'_>) -> io::Result<()>,
) -> Done {
    for variant in query {
        let mut statement = match database.prepare(variant) {
            Ok(statement) => statement,
            Err(error) if names_something_missing(&error) => continue,
            Err(error) => return Err(error.into()),
        };
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            visit(row)?;
        }
        return Ok(());
    }
    Err("the tables are of an unknown kind".into())
}

/// `None` for a value of the wrong kind or length, `Some(None)` for NULL.
pub fn text<'r>(row: &'r Row<'_>, column: usize) -> Option<Option<&'r str>> {
    let value = row.get_ref(column).ok()?.as_str_or_null().ok()?;
    (value.map_or(0, str::len) <= MAX_VALUE_BYTES).then_some(value)
}

/// `None` for a value of the wrong kind, `Some(None)` for NULL.
pub fn integer(row: &Row<'_>, column: usize) -> Option<Option<i64>> {
    row.get_ref(column).ok()?.as_i64_or_null().ok()
}

fn open_database(path: &Path) -> Result<(Connection, bool), Box<dyn Error>> {
    let is_file = |path: &Path| fs::metadata(path).map(|metadata| metadata.is_file());
    let sides = ["-wal", "-shm", "-journal"].map(|end| side_file(path, end));
    if !is_file(path)? || !sides.iter().all(|side| is_file(side).unwrap_or(true)) {
        return Err("it is not a normal file".into());
    }
    let read_only = OpenFlags::SQLITE_OPEN_READ_ONLY;
    match open_with(path, read_only) {
        Err(error) if cannot_open(&error) => {
            let database = open_with(&immutable_uri(path), read_only | OpenFlags::SQLITE_OPEN_URI)?;
            Ok((database, holds_data(&side_file(path, "-wal"))))
        }
        opened => Ok((opened?, false)),
    }
}

fn open_with(path: &Path, flags: OpenFlags) -> rusqlite::Result<Connection> {
    let database = Connection::open_with_flags(path, flags)?;
    database.set_limit(Limit::SQLITE_LIMIT_LENGTH, SQLITE_LENGTH_LIMIT)?;
    database.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    database.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_VIEW, false)?;
    database.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?;
    database.execute_batch(SETTINGS)?;
    Ok(database)
}

fn names_something_missing(error: &rusqlite::Error) -> bool {
    matches!(error, rusqlite::Error::SqlInputError { .. })
        || error.sqlite_error_code() == Some(ErrorCode::Unknown)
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn a_file_is_opened_with_the_settings_for_hostile_files() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("test.db");
        let server = Connection::open(&path).unwrap();
        server
            .execute_batch("CREATE TABLE films (id); PRAGMA default_cache_size = 1000000;")
            .unwrap();
        let (database, outdated) = open_database(&path).unwrap();
        assert!(!outdated);
        for (config, expected) in [
            (DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true),
            (DbConfig::SQLITE_DBCONFIG_ENABLE_VIEW, false),
            (DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false),
            (DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false),
        ] {
            assert_eq!(database.db_config(config).unwrap(), expected);
        }
        let length = database.limit(Limit::SQLITE_LIMIT_LENGTH).unwrap();
        assert_eq!(length, SQLITE_LENGTH_LIMIT);
        for (setting, expected) in [
            ("cache_size", -2000),
            ("temp_store", 2),
            ("query_only", 1),
            ("cell_size_check", 1),
            ("mmap_size", 0),
        ] {
            let value: i64 = database
                .query_row(&format!("PRAGMA {setting}"), [], |row| row.get(0))
                .unwrap();
            assert_eq!(value, expected, "{setting}");
        }
    }
}
