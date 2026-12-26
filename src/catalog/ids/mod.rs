pub mod merge;
pub mod nfo;

#[cfg(feature = "media-dbs")]
pub mod jellyfin;
#[cfg(feature = "media-dbs")]
pub mod plex;

pub use nfo::{parse_guid_ids, parse_provider_urls_only};

#[cfg(feature = "media-dbs")]
mod database {
    use std::path::{Path, PathBuf};

    use rusqlite::types::ValueRef;
    use rusqlite::{Connection, OpenFlags, Row};

    pub const MAX_VALUE_BYTES: usize = 4 * 1024;

    pub enum TextValue {
        Null,
        Value(String),
        Skip,
    }

    pub enum IntegerValue {
        Null,
        Value(i64),
        Skip,
    }

    pub fn text(row: &Row<'_>, column: usize) -> TextValue {
        match row.get_ref(column) {
            Ok(ValueRef::Null) => TextValue::Null,
            Ok(ValueRef::Text(bytes)) => {
                if bytes.len() > MAX_VALUE_BYTES {
                    return TextValue::Skip;
                }
                match std::str::from_utf8(bytes) {
                    Ok(value) => TextValue::Value(value.to_owned()),
                    Err(_) => TextValue::Skip,
                }
            }
            _ => TextValue::Skip,
        }
    }

    pub fn integer(row: &Row<'_>, column: usize) -> IntegerValue {
        match row.get_ref(column) {
            Ok(ValueRef::Null) => IntegerValue::Null,
            Ok(ValueRef::Integer(value)) => IntegerValue::Value(value),
            _ => IntegerValue::Skip,
        }
    }

    pub fn positive_size(value: i64) -> Option<u64> {
        u64::try_from(value).ok().filter(|size| *size > 0)
    }

    pub fn open_database(path: &Path) -> Option<Connection> {
        open_once(path, false).or_else(|| open_once(path, true))
    }

    fn open_once(path: &Path, immutable: bool) -> Option<Connection> {
        let connection = if immutable {
            let uri = immutable_uri(path)?;
            Connection::open_with_flags(
                uri,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
            )
            .ok()?
        } else {
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?
        };
        connection
            .execute_batch(
                "PRAGMA query_only = ON; PRAGMA trusted_schema = OFF; PRAGMA defensive = ON;",
            )
            .ok()?;
        connection
            .prepare("SELECT 1 FROM sqlite_master LIMIT 1")
            .ok()?;
        Some(connection)
    }

    fn immutable_uri(path: &Path) -> Option<PathBuf> {
        let absolute = path.canonicalize().ok()?;
        let encoded = encode_uri_path(absolute.as_os_str().as_encoded_bytes());
        Some(PathBuf::from(format!(
            "file://{encoded}?mode=ro&immutable=1"
        )))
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
