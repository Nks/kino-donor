use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::usage::PauseReason;

pub const STATUS_FILE: &str = "status.json";

const MAX_STATUS_BYTES: usize = 64 * 1024;
pub const STALE_AFTER_SEC: u64 = 120;
const STARTUP_GRACE_SEC: u64 = 120;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub written_at: u64,
    pub started_at: u64,
    pub active_since: u64,
    pub last_heartbeat_ok: Option<u64>,
    pub interval_sec: u64,
    pub blocked: Option<PauseReason>,
    pub active_streams: u64,
    pub observed_mbps: f64,
    pub movies: u64,
    pub tv: u64,
    pub version: String,
}

pub fn write(dir: &Path, status: &Status) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let data = serde_json::to_vec(status).map_err(json_error)?;
    let final_path = dir.join(STATUS_FILE);
    for _ in 0..128 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_path: PathBuf = dir.join(format!(
            ".{STATUS_FILE}.{}.{counter}.tmp",
            std::process::id()
        ));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        match options.open(&temp_path) {
            Ok(mut file) => {
                let result = file.write_all(&data).and_then(|()| file.flush());
                drop(file);
                match result {
                    Ok(()) => match fs::rename(&temp_path, &final_path) {
                        Ok(()) => return Ok(()),
                        Err(error) => {
                            let _ = fs::remove_file(&temp_path);
                            return Err(error);
                        }
                    },
                    Err(error) => {
                        let _ = fs::remove_file(&temp_path);
                        return Err(error);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a status temporary file",
    ))
}

pub fn read(dir: &Path) -> io::Result<Status> {
    let file = fs::File::open(dir.join(STATUS_FILE))?;
    let mut data = Vec::new();
    file.take((MAX_STATUS_BYTES as u64).saturating_add(1))
        .read_to_end(&mut data)?;
    if data.len() > MAX_STATUS_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "status file is too large",
        ));
    }
    serde_json::from_slice(&data).map_err(json_error)
}

pub fn verdict(status: &Status, now: u64) -> Result<(), String> {
    let future = status.written_at.saturating_sub(now);
    if future > STALE_AFTER_SEC {
        return Err(format!(
            "status written {future} s in the future, beyond {STALE_AFTER_SEC} s"
        ));
    }
    if now.saturating_sub(status.written_at) > STALE_AFTER_SEC {
        return Err(format!(
            "status written {} s ago, older than {STALE_AFTER_SEC} s",
            now.saturating_sub(status.written_at)
        ));
    }
    if status.blocked.is_some() {
        return Ok(());
    }
    let latest = now.saturating_add(STALE_AFTER_SEC);
    if status.active_since <= latest && now.saturating_sub(status.active_since) <= STARTUP_GRACE_SEC
    {
        return Ok(());
    }
    let last_heartbeat_ok = status.last_heartbeat_ok.filter(|time| *time <= latest);
    let Some(last_heartbeat_ok) = last_heartbeat_ok else {
        return Err("no successful heartbeat".to_owned());
    };
    let heartbeat_age = now.saturating_sub(last_heartbeat_ok);
    if heartbeat_age < status.interval_sec.saturating_mul(3) {
        return Ok(());
    }
    Err(format!(
        "last successful heartbeat {} s ago, interval is {} s",
        heartbeat_age, status.interval_sec
    ))
}

fn json_error(error: serde_json::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}
