use std::ffi::OsString;
use std::fs::File;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, Copy, Default)]
pub struct Limits;

pub struct ChildSpec<'a> {
    pub program: &'a Path,
    pub args: Vec<OsString>,
    pub input: File,
    pub out_dir: Option<&'a Path>,
    pub timeout: Duration,
    pub max_stdout: usize,
    pub limits: Limits,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildOutput {
    pub status_ok: bool,
    pub stdout: Vec<u8>,
    pub stderr_tail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildError {
    Timeout,
    Spawn,
    OutputTooLarge,
}
