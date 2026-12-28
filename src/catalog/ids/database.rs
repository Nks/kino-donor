//! The agent never opens a media database itself: a sandboxed child process does, see `reader`.
//! Its answer is as hostile as the database.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::merge::{Numbers, ProviderIndex};
use crate::config::{Config, LandlockMode};
use crate::media::probe::warn_sandbox;
use crate::media::sandbox::{self, ChildError, ChildSpec, Limits};
use crate::sync::lock;
use crate::types::ProviderIds;

pub const READER_COMMAND: &str = "read-database";
pub const NEEDS_MORE_MEMORY: u8 = 3;
pub const MAX_VALUE_BYTES: usize = 4 * 1024;
const MAX_RECORD_BYTES: usize = MAX_VALUE_BYTES + 100;
/// The reader runs beside `ffmpeg`, so both and the agent have to fit into the container.
const READER_MEMORY_MB: u64 = 64;
const TIMEOUT: Duration = Duration::from_secs(30);
const PAUSE_AFTER_SLOW_READ: Duration = Duration::from_secs(600);

static PAUSES: Mutex<BTreeMap<PathBuf, (Instant, Unread)>> = Mutex::new(BTreeMap::new());

/// Why a database could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unread {
    Broken,
    TooSlow,
    TooLarge,
    TooMany,
    Killed(i32),
    NotStarted,
}

impl fmt::Display for Unread {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Broken => "missing, locked, damaged or of an unknown kind",
            Self::TooSlow => "reading it took too long and was stopped",
            Self::TooLarge => "reading it needs more memory than the agent allows",
            Self::TooMany => {
                return write!(
                    formatter,
                    "it has more than {} films and episodes",
                    ProviderIndex::MAX_VIDEOS
                );
            }
            Self::Killed(signal) => {
                return write!(
                    formatter,
                    "signal {signal} ended its reader, so it is damaged or was changed meanwhile"
                );
            }
            Self::NotStarted => "its reader could not start in the sandbox",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint {
    pub sum: u64,
    pub outdated: bool,
}

#[derive(Debug, Clone)]
pub struct MediaDatabase {
    pub setting: &'static str,
    pub server: &'static str,
    pub path: PathBuf,
    pub landlock: LandlockMode,
    pub timeout: Duration,
}

impl MediaDatabase {
    /// Jellyfin comes first, because its numbers win over those of Plex.
    pub fn all(config: &Config) -> Vec<Self> {
        let databases = [
            ("JELLYFIN_DB", "jellyfin", &config.jellyfin_db),
            ("PLEX_DB", "plex", &config.plex_db),
        ];
        databases
            .into_iter()
            .filter_map(|(setting, server, path)| {
                Some(Self {
                    setting,
                    server,
                    path: path.clone()?,
                    landlock: config.landlock,
                    timeout: TIMEOUT,
                })
            })
            .collect()
    }

    pub fn load(&self) -> Result<ProviderIndex, Unread> {
        self.read("numbers", |mut answer| {
            let mut index = ProviderIndex::default();
            let mut videos = 0;
            while let Some(record) = next_record(&mut answer)? {
                let (numbers, size, path) = parse_video(&record).ok_or(Unread::Broken)?;
                videos += 1;
                if videos > ProviderIndex::MAX_VIDEOS {
                    return Err(Unread::TooMany);
                }
                index.add_video(path, numbers, size);
            }
            Ok(index)
        })
    }

    pub fn fingerprint(&self) -> Result<Fingerprint, Unread> {
        self.read("fingerprint", |mut answer| {
            let record = next_record(&mut answer)?.unwrap_or_default();
            let (sum, outdated) = record.split_once('\t').ok_or(Unread::Broken)?;
            Ok(Fingerprint {
                sum: sum.parse().map_err(|_| Unread::Broken)?,
                outdated: outdated.parse().map_err(|_| Unread::Broken)?,
            })
        })
    }

    /// After a slow failure the database is left alone for a while. Otherwise the checks of the
    /// scanner would keep the disk and one processor busy.
    fn read<T: Send + 'static>(
        &self,
        wanted: &str,
        take: impl FnOnce(&mut dyn BufRead) -> Result<T, Unread> + Send + 'static,
    ) -> Result<T, Unread> {
        let started = Instant::now();
        let pauses = || lock(&PAUSES);
        if let Some((end, reason)) = pauses().get(&self.path)
            && started < *end
        {
            return Err(*reason);
        }
        let result = self.run_reader(wanted, take);
        if let Err(reason) = result
            && started.elapsed() >= self.timeout / 3
        {
            let end = Instant::now() + PAUSE_AFTER_SLOW_READ;
            pauses().insert(self.path.clone(), (end, reason));
        }
        result
    }

    fn run_reader<T: Send + 'static>(
        &self,
        wanted: &str,
        take: impl FnOnce(&mut dyn BufRead) -> Result<T, Unread> + Send + 'static,
    ) -> Result<T, Unread> {
        let not_started = |cause: &str| {
            warn_sandbox(cause);
            Unread::NotStarted
        };
        let path = self.path.canonicalize().map_err(|_| Unread::Broken)?;
        let spec = ChildSpec {
            program: &sandbox::agent_exe(),
            args: vec![
                READER_COMMAND.into(),
                self.server.into(),
                wanted.into(),
                path.clone().into(),
            ],
            input: no_input().map_err(|error| not_started(&error.to_string()))?,
            out_dir: None,
            timeout: self.timeout,
            max_stdout: ProviderIndex::MAX_VIDEOS * MAX_RECORD_BYTES,
            limits: Limits {
                memory_mb: READER_MEMORY_MB,
                ..Limits::default()
            },
        };
        let take = |answer| take(&mut BufReader::new(answer));
        let output = match sandbox::run_reader(&path, spec, self.landlock, take) {
            Ok(output) if output.set_up_failed => return Err(not_started(&output.stderr_tail)),
            Ok(output) => output,
            Err(ChildError::Spawn(cause)) => return Err(not_started(&cause.to_string())),
            Err(ChildError::OutputTooLarge) => return Err(Unread::TooLarge),
            Err(ChildError::Timeout | ChildError::Stopped) => return Err(Unread::TooSlow),
        };
        if output.status.success() {
            return output.stdout;
        }
        log::debug!("{}: {}", path.display(), output.why_it_failed());
        Err(match (output.status.code(), output.status.signal()) {
            (Some(code), _) if code == i32::from(NEEDS_MORE_MEMORY) => Unread::TooLarge,
            // Without memory Rust ends a program with SIGABRT, and the kernel with SIGKILL.
            (_, Some(libc::SIGABRT | libc::SIGKILL)) => Unread::TooLarge,
            (_, Some(signal)) => Unread::Killed(signal),
            _ => output.stdout.err().unwrap_or(Unread::Broken),
        })
    }
}

/// The sandbox of the agent lets it open this file only for writing.
fn no_input() -> std::io::Result<File> {
    File::options().write(true).open("/dev/null")
}

fn next_record(answer: &mut dyn BufRead) -> Result<Option<String>, Unread> {
    let mut record = Vec::new();
    let limit = u64::try_from(MAX_RECORD_BYTES).unwrap_or(u64::MAX);
    match answer.take(limit).read_until(0, &mut record) {
        Ok(0) => Ok(None),
        Ok(_) if record.pop() == Some(0) => String::from_utf8(record)
            .map(Some)
            .map_err(|_| Unread::Broken),
        _ => Err(Unread::Broken),
    }
}

fn parse_video(record: &str) -> Option<(Numbers, u64, &str)> {
    let mut fields = record.splitn(5, '\t');
    let mut number = || {
        let text = fields.next()?;
        Some((!text.is_empty()).then(|| text.to_owned()))
    };
    let numbers = Numbers::from(&ProviderIds {
        imdb: number()?,
        tmdb: number()?,
        tvdb: number()?,
    });
    let size = fields.next()?.parse().ok()?;
    let path = fields.next()?;
    (!numbers.is_empty()).then_some((numbers, size, path))
}
