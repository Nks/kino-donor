use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::types::{Kind, ProbeOutcome, ProviderIds};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub kind: Kind,
    pub path: String,
    pub size: u64,
    pub mtime_ns: i64,
    pub probe: ProbeOutcome,
    pub ids: ProviderIds,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Publish {
    pub path: PathBuf,
    pub len: u64,
    pub sha256: String,
    pub items: usize,
}

#[derive(Debug, Clone)]
pub struct StateDir {
    pub path: PathBuf,
}
