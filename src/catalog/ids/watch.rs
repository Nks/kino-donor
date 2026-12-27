use std::fmt;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use log::{info, warn};

use crate::config::Config;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint {
    pub sum: u64,
    pub outdated: bool,
}

/// Why a database could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unread {
    Broken,
    TooSlow,
    TooLarge,
}

impl fmt::Display for Unread {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Broken => "missing, locked, damaged or of an unknown kind",
            Self::TooSlow => "reading it took too long and was stopped",
            Self::TooLarge => "reading it needs more memory than the agent allows",
        })
    }
}

type FileMark = (u64, u64, i64, i64);

struct Database {
    name: &'static str,
    path: PathBuf,
    read: fn(&Path) -> Result<Fingerprint, Unread>,
    marks: [Option<FileMark>; 2],
    current: Option<u64>,
    at_last_pass: Option<u64>,
    unread: Option<Unread>,
    told_outdated: bool,
}

impl Database {
    fn new(
        name: &'static str,
        path: &Option<PathBuf>,
        read: fn(&Path) -> Result<Fingerprint, Unread>,
    ) -> Option<Self> {
        Some(Self {
            name,
            path: path.clone()?,
            read,
            marks: [None; 2],
            current: None,
            at_last_pass: None,
            unread: None,
            told_outdated: false,
        })
    }

    fn look(&mut self) -> Option<u64> {
        let marks = file_marks(&self.path);
        if self.current.is_some() && self.marks == marks {
            return self.current;
        }
        self.marks = marks;
        let read = (self.read)(&self.path);
        self.current = read.ok().map(|read| read.sum);
        let (name, path) = (self.name, self.path.display());
        if read.err() != self.unread {
            self.unread = read.err();
            if let Some(reason) = self.unread {
                warn!(
                    "{name} {path} cannot be read: {reason}; until it can, only the timed scans find new films"
                );
            } else {
                info!("{name} {path} can be read again");
            }
        }
        if read.is_ok_and(|read| read.outdated) && !self.told_outdated {
            self.told_outdated = true;
            warn!(
                "{name} {path}: the newest entries, in the file that ends with -wal, cannot be read; new films are noticed later"
            );
        }
        self.current
    }
}

#[derive(Default)]
pub struct DatabaseWatch {
    databases: Vec<Database>,
}

impl DatabaseWatch {
    #[cfg(feature = "media-dbs")]
    pub fn new(config: &Config) -> Self {
        let databases = [
            Database::new("PLEX_DB", &config.plex_db, super::plex::fingerprint),
            Database::new(
                "JELLYFIN_DB",
                &config.jellyfin_db,
                super::jellyfin::fingerprint,
            ),
        ];
        Self {
            databases: databases.into_iter().flatten().collect(),
        }
    }

    #[cfg(not(feature = "media-dbs"))]
    pub fn new(_config: &Config) -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.databases.is_empty()
    }

    pub fn begin_pass(&mut self) {
        for database in &mut self.databases {
            database.at_last_pass = database.look();
        }
    }

    pub fn lost(&self, unread: &[&str]) -> Option<String> {
        self.databases
            .iter()
            .find(|database| database.at_last_pass.is_some() && unread.contains(&database.name))
            .map(|database| format!("{} {}", database.name, database.path.display()))
    }

    pub fn changed(&mut self) -> bool {
        self.databases.iter_mut().any(|database| {
            let current = database.look();
            current.is_some() && current != database.at_last_pass
        })
    }
}

pub fn side_file(path: &Path, end: &str) -> PathBuf {
    let mut side = path.as_os_str().to_owned();
    side.push(end);
    PathBuf::from(side)
}

pub fn holds_data(path: &Path) -> bool {
    file_mark(path).is_some()
}

fn file_marks(path: &Path) -> [Option<FileMark>; 2] {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    [file_mark(&path), file_mark(&side_file(&path, "-wal"))]
}

fn file_mark(path: &Path) -> Option<FileMark> {
    let metadata = fs::metadata(path).ok()?;
    (metadata.len() > 0).then(|| {
        (
            metadata.ino(),
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec(),
        )
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static READS: AtomicU64 = AtomicU64::new(0);

    fn count_read(path: &Path) -> Result<Fingerprint, Unread> {
        READS.fetch_add(1, Ordering::SeqCst);
        let sum = fs::read(path).map_err(|_| Unread::Broken)?.len() as u64;
        Ok(Fingerprint {
            sum,
            outdated: false,
        })
    }

    #[test]
    fn a_database_is_opened_only_after_one_of_its_files_changed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("server.db");
        let mut database = Database::new("PLEX_DB", &Some(path.clone()), count_read).unwrap();
        let mut reads_of = |expected: Option<u64>| {
            let before = READS.load(Ordering::SeqCst);
            assert_eq!(database.look(), expected);
            READS.load(Ordering::SeqCst) - before
        };
        assert_eq!(reads_of(None), 1);
        assert_eq!(reads_of(None), 1);
        fs::write(&path, "one").unwrap();
        assert_eq!(reads_of(Some(3)), 1);
        assert_eq!(reads_of(Some(3)), 0);
        fs::write(side_file(&path, "-wal"), "").unwrap();
        assert_eq!(reads_of(Some(3)), 0);
        fs::write(side_file(&path, "-wal"), "new").unwrap();
        assert_eq!(reads_of(Some(3)), 1);
        assert_eq!(reads_of(Some(3)), 0);
        fs::remove_file(&path).unwrap();
        assert_eq!(reads_of(None), 1);
    }
}
