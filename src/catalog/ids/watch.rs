use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use log::{info, warn};

use super::database::{Fingerprint, MediaDatabase, Unread};
use crate::config::Config;

pub type UnreadDatabase = (&'static str, Unread);

type FileMark = (u64, u64, i64, i64);

struct Watched {
    database: MediaDatabase,
    read: fn(&MediaDatabase) -> Result<Fingerprint, Unread>,
    marks: [Option<FileMark>; 2],
    current: Option<u64>,
    at_last_pass: Option<u64>,
    unread: Option<Unread>,
    told_outdated: bool,
    told_too_many: bool,
}

impl Watched {
    fn new(
        database: MediaDatabase,
        read: fn(&MediaDatabase) -> Result<Fingerprint, Unread>,
    ) -> Self {
        Self {
            database,
            read,
            marks: [None; 2],
            current: None,
            at_last_pass: None,
            unread: None,
            told_outdated: false,
            told_too_many: false,
        }
    }

    fn look(&mut self) -> Option<u64> {
        let marks = file_marks(&self.database.path);
        if self.current.is_some() && self.marks == marks {
            return self.current;
        }
        self.marks = marks;
        let read = (self.read)(&self.database);
        self.current = read.ok().map(|read| read.sum);
        let (name, path) = (self.database.setting, self.database.path.display());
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

pub struct DatabaseWatch {
    databases: Vec<Watched>,
}

impl DatabaseWatch {
    pub fn new(config: &Config) -> Self {
        let databases = MediaDatabase::all(config).into_iter();
        Self {
            databases: databases
                .map(|database| Watched::new(database, MediaDatabase::fingerprint))
                .collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.databases.is_empty()
    }

    pub fn begin_pass(&mut self) {
        for watched in &mut self.databases {
            watched.at_last_pass = watched.look();
        }
    }

    /// Says which database could be read before the pass, but not during it. Another pass does
    /// not help if it has too many videos.
    pub fn lost(&mut self, unread: &[UnreadDatabase]) -> Option<String> {
        let mut readable = self
            .databases
            .iter_mut()
            .filter(|watched| watched.at_last_pass.is_some());
        readable.find_map(|watched| {
            let name = watched.database.setting;
            let (_, reason) = unread.iter().find(|(unread, _)| *unread == name)?;
            let path = watched.database.path.display();
            if *reason != Unread::TooMany {
                return Some(format!(
                    "{name} {path} could not be read during the scan: {reason}"
                ));
            }
            if !watched.told_too_many {
                watched.told_too_many = true;
                warn!(
                    "{name} {path} gives no film numbers: {reason}; films keep their last numbers"
                );
            }
            None
        })
    }

    pub fn changed(&mut self) -> bool {
        self.databases.iter_mut().any(|watched| {
            let current = watched.look();
            current.is_some() && current != watched.at_last_pass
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
    use std::time::Duration;

    use super::*;
    use crate::config::LandlockMode;

    static READS: AtomicU64 = AtomicU64::new(0);

    fn count_read(database: &MediaDatabase) -> Result<Fingerprint, Unread> {
        READS.fetch_add(1, Ordering::SeqCst);
        let sum = fs::read(&database.path).map_err(|_| Unread::Broken)?.len() as u64;
        Ok(Fingerprint {
            sum,
            outdated: false,
        })
    }

    #[test]
    fn a_database_is_opened_only_after_one_of_its_files_changed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("server.db");
        let database = MediaDatabase {
            setting: "PLEX_DB",
            server: "plex",
            path: path.clone(),
            landlock: LandlockMode::Off,
            timeout: Duration::from_secs(1),
        };
        let mut watched = Watched::new(database, count_read);
        let mut reads_of = |expected: Option<u64>| {
            let before = READS.load(Ordering::SeqCst);
            assert_eq!(watched.look(), expected);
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
