use std::convert::Infallible;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitCode, ExitStatus, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::process::{Resource, Rlimit, setrlimit};
use rustix::rand::GetRandomFlags;

use crate::config::LandlockMode;
use crate::serve::permits::{Permit, Permits};

const SET_UP_FAILED: u8 = 125;
const SLOT_CHECK_INTERVAL: Duration = Duration::from_millis(100);
const REAP_WAIT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub memory_mb: u64,
    pub file_size_bytes: u64,
    pub max_open_files: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            memory_mb: 512,
            file_size_bytes: 6 * 1024 * 1024,
            max_open_files: 64,
        }
    }
}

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
    pub status: ExitStatus,
    pub status_ok: bool,
    pub set_up_failed: bool,
    pub stdout: Vec<u8>,
    pub stderr_tail: String,
}

impl ChildOutput {
    pub fn why_it_failed(&self) -> String {
        let message = self.stderr_tail.trim();
        if message.is_empty() {
            self.status.to_string()
        } else {
            message.to_owned()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildError {
    Timeout,
    Spawn(Errno),
    OutputTooLarge,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotError {
    Stopped,
    Busy,
}

#[derive(Debug)]
pub struct MediaSlot {
    _permit: Permit,
}

static MEDIA_SLOT: LazyLock<Permits> = LazyLock::new(|| Permits::new(1));
static STUCK_CHILDREN: Mutex<Vec<Child>> = Mutex::new(Vec::new());

pub fn has_stuck_children() -> bool {
    let mut children = STUCK_CHILDREN
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    children.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    !children.is_empty()
}

pub fn media_slot(
    is_stopped: &dyn Fn() -> bool,
    limit: Option<Duration>,
) -> Result<MediaSlot, SlotError> {
    let started = Instant::now();
    loop {
        if is_stopped() {
            return Err(SlotError::Stopped);
        }
        if has_stuck_children() {
            return Err(SlotError::Busy);
        }
        let left = limit.map(|limit| limit.saturating_sub(started.elapsed()));
        let wait = left.map_or(SLOT_CHECK_INTERVAL, |left| left.min(SLOT_CHECK_INTERVAL));
        if let Some(permit) = MEDIA_SLOT.acquire(wait) {
            if has_stuck_children() {
                return Err(SlotError::Busy);
            }
            return Ok(MediaSlot { _permit: permit });
        }
        if left.is_some_and(|left| left.is_zero()) {
            return Err(SlotError::Busy);
        }
    }
}

pub fn run(
    _slot: &MediaSlot,
    spec: ChildSpec,
    landlock: LandlockMode,
    is_stopped: &dyn Fn() -> bool,
) -> Result<ChildOutput, ChildError> {
    let started = Instant::now();
    let deadline = started.checked_add(spec.timeout).unwrap_or(started);
    let mut mark = [0u8; 16];
    let filled =
        rustix::rand::getrandom(&mut mark, GetRandomFlags::empty()).map_err(ChildError::Spawn)?;
    if filled != mark.len() {
        return Err(ChildError::Spawn(Errno::IO));
    }
    let mark = format!("{:032x}", u128::from_ne_bytes(mark));
    let mut cmd = Command::new(sandbox_exe());
    cmd.arg("sandbox-exec");
    cmd.arg("--failure-mark");
    cmd.arg(&mark);
    cmd.arg("--parent-pid");
    cmd.arg(std::process::id().to_string());
    cmd.arg("--memory-mb");
    cmd.arg(spec.limits.memory_mb.to_string());
    cmd.arg("--cpu-seconds");
    cmd.arg(spec.timeout.as_secs().max(1).to_string());
    cmd.arg("--file-size-bytes");
    cmd.arg(spec.limits.file_size_bytes.to_string());
    cmd.arg("--nofile");
    cmd.arg(spec.limits.max_open_files.to_string());
    cmd.arg("--landlock");
    cmd.arg(landlock.as_str());
    if let Some(out_dir) = spec.out_dir {
        cmd.arg("--out-dir");
        cmd.arg(out_dir);
    }
    cmd.arg("--");
    cmd.arg(spec.program);
    cmd.args(spec.args);
    cmd.stdin(Stdio::from(spec.input));
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.env_clear();
    cmd.process_group(0);
    let mut child = cmd.spawn().map_err(|error| not_started(&error))?;
    let (Some(stdout_pipe), Some(stderr_pipe)) = (child.stdout.take(), child.stderr.take()) else {
        reap(child);
        return Err(ChildError::Spawn(Errno::PIPE));
    };
    set_nonblocking(&stdout_pipe);
    set_nonblocking(&stderr_pipe);
    let overflow = Arc::new(AtomicBool::new(false));
    let stdout_overflow = Arc::clone(&overflow);
    let stdout_reader = thread::Builder::new()
        .name("sandbox-stdout".to_owned())
        .spawn(move || read_stdout(stdout_pipe, spec.max_stdout, &stdout_overflow, deadline));
    let stdout_handle = match stdout_reader {
        Ok(handle) => handle,
        Err(error) => {
            reap(child);
            return Err(not_started(&error));
        }
    };
    let stderr_reader = thread::Builder::new()
        .name("sandbox-stderr".to_owned())
        .spawn(move || read_stderr(stderr_pipe, deadline));
    let stderr_handle = match stderr_reader {
        Ok(handle) => handle,
        Err(error) => {
            reap(child);
            return Err(not_started(&error));
        }
    };
    let mut timed_out = false;
    let mut stopped = false;
    while !overflow.load(Ordering::Relaxed) && matches!(child.try_wait(), Ok(None)) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            timed_out = true;
            break;
        }
        if is_stopped() {
            stopped = true;
            break;
        }
        let pause = if started.elapsed() < Duration::from_secs(1) {
            Duration::from_millis(10)
        } else {
            Duration::from_millis(100)
        };
        thread::sleep(pause.min(left));
    }
    let status = reap(child);
    if stopped {
        return Err(ChildError::Stopped);
    }
    let Some(status) = status else {
        return Err(ChildError::Timeout);
    };
    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr_tail = stderr_handle.join().unwrap_or_default();
    if overflow.load(Ordering::Relaxed) {
        return Err(ChildError::OutputTooLarge);
    }
    if timed_out {
        return Err(ChildError::Timeout);
    }
    let stderr_tail = String::from_utf8_lossy(&stderr_tail);
    let set_up_error = stderr_tail.strip_suffix(&format!("{mark}\n"));
    Ok(ChildOutput {
        status,
        status_ok: status.success(),
        set_up_failed: set_up_error.is_some(),
        stdout,
        stderr_tail: set_up_error.unwrap_or(&stderr_tail).to_owned(),
    })
}

fn not_started(error: &std::io::Error) -> ChildError {
    ChildError::Spawn(Errno::from_io_error(error).unwrap_or(Errno::IO))
}

fn reap(mut child: Child) -> Option<ExitStatus> {
    kill_group(child.id());
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if started.elapsed() < REAP_WAIT => thread::sleep(Duration::from_millis(10)),
            _ => break,
        }
    }
    log::warn!(
        "media process {} is still there after the kill; no other film is read until it ends",
        child.id()
    );
    STUCK_CHILDREN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(child);
    None
}

pub fn hide_from_children() {
    let _ = rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable);
}

#[doc(hidden)]
pub fn set_test_sandbox_exe(path: PathBuf) {
    if let Ok(mut guard) = TEST_SANDBOX_EXE.lock() {
        *guard = Some(path);
    }
}

static TEST_SANDBOX_EXE: Mutex<Option<PathBuf>> = Mutex::new(None);

pub fn exec_main(args: &[OsString]) -> ExitCode {
    let (mark, args) = match args {
        [option, mark, args @ ..] if option == "--failure-mark" => (Some(mark), args),
        _ => (None, args),
    };
    let Err(message) = enter(args);
    eprintln!("sandbox-exec: {message}");
    if let Some(mark) = mark {
        eprintln!("{}", mark.display());
    }
    ExitCode::from(SET_UP_FAILED)
}

fn enter(args: &[OsString]) -> Result<Infallible, String> {
    let Limits {
        mut memory_mb,
        mut file_size_bytes,
        mut max_open_files,
    } = Limits::default();
    let mut cpu_seconds: u64 = 20;
    let mut parent_pid: Option<i32> = None;
    let mut landlock = LandlockMode::Auto;
    let mut out_dir: Option<PathBuf> = None;
    let mut iter = args.iter();
    let program = loop {
        let (Some(option), Some(value)) = (iter.next(), iter.next()) else {
            return Err("incomplete arguments".to_owned());
        };
        match option.to_str() {
            Some("--") => break Path::new(value),
            Some("--parent-pid") => parent_pid = Some(parse(value)?),
            Some("--memory-mb") => memory_mb = parse(value)?,
            Some("--cpu-seconds") => cpu_seconds = parse(value)?,
            Some("--file-size-bytes") => file_size_bytes = parse(value)?,
            Some("--nofile") => max_open_files = parse(value)?,
            Some("--landlock") => {
                landlock = match value.to_str() {
                    Some("auto") => LandlockMode::Auto,
                    Some("off") => LandlockMode::Off,
                    Some("require") => LandlockMode::Require,
                    _ => return Err("invalid arguments".to_owned()),
                };
            }
            Some("--out-dir") => out_dir = Some(PathBuf::from(value)),
            _ => return Err("invalid arguments".to_owned()),
        }
    };
    die_with_parent(parent_pid)?;
    for (resource, value, name) in [
        (
            Resource::As,
            memory_mb.saturating_mul(1024 * 1024),
            "address-space",
        ),
        (Resource::Cpu, cpu_seconds, "cpu"),
        (Resource::Fsize, file_size_bytes, "file-size"),
        (Resource::Nofile, u64::from(max_open_files), "open-file"),
        (Resource::Core, 0, "core"),
    ] {
        set_limit(resource, value).map_err(|error| format!("cannot set {name} limit: {error}"))?;
    }
    let _ = rustix::process::nice(19);
    File::options()
        .write(true)
        .open("/proc/self/oom_score_adj")
        .and_then(|mut file| file.write_all(b"1000"))
        .map_err(|error| format!("cannot set oom_score_adj: {error}"))?;
    apply_landlock(program, out_dir.as_deref(), landlock)?;
    apply_seccomp(out_dir.is_some())?;
    Err(Command::new(program).args(iter).exec().to_string())
}

fn die_with_parent(parent_pid: Option<i32>) -> Result<(), String> {
    let parent = || rustix::process::getppid().map(rustix::process::Pid::as_raw_pid);
    let expected = parent_pid.or_else(parent);
    rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL))
        .map_err(|error| format!("cannot set the parent-death signal: {error}"))?;
    if parent() != expected {
        return Err("the parent process is gone".to_owned());
    }
    Ok(())
}

fn sandbox_exe() -> PathBuf {
    if let Ok(guard) = TEST_SANDBOX_EXE.lock()
        && let Some(path) = guard.as_ref()
    {
        return path.clone();
    }
    PathBuf::from("/proc/self/exe")
}

fn kill_group(pid: u32) {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return;
    };
    let Some(pid) = rustix::process::Pid::from_raw(pid_i32) else {
        return;
    };
    let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
}

fn parse<T: FromStr>(value: &OsStr) -> Result<T, String> {
    value
        .to_str()
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| "invalid arguments".to_owned())
}

fn set_nonblocking(fd: &impl AsFd) {
    if let Ok(flags) = rustix::fs::fcntl_getfl(fd.as_fd()) {
        let _ = rustix::fs::fcntl_setfl(fd.as_fd(), flags | rustix::fs::OFlags::NONBLOCK);
    }
}

fn set_limit(resource: Resource, value: u64) -> Result<(), rustix::io::Errno> {
    setrlimit(
        resource,
        Rlimit {
            current: Some(value),
            maximum: Some(value),
        },
    )
}

fn wait_for_data(pipe: &impl AsFd, deadline: Instant) -> bool {
    let left = deadline.saturating_duration_since(Instant::now());
    let Ok(limit) = Timespec::try_from(left) else {
        return false;
    };
    !left.is_zero()
        && matches!(
            poll(&mut [PollFd::new(pipe, PollFlags::IN)], Some(&limit)),
            Ok(_) | Err(Errno::INTR)
        )
}

fn read_stdout(
    mut pipe: ChildStdout,
    max_stdout: usize,
    overflow: &AtomicBool,
    deadline: Instant,
) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len() + n > max_stdout {
                    overflow.store(true, Ordering::Relaxed);
                    break;
                }
                if let Some(slice) = chunk.get(..n) {
                    buf.extend_from_slice(slice);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if !wait_for_data(&pipe, deadline) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    buf
}

fn read_stderr(mut pipe: ChildStderr, deadline: Instant) -> Vec<u8> {
    const TAIL: usize = 4096;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(slice) = chunk.get(..n) {
                    buf.extend_from_slice(slice);
                    if buf.len() > TAIL {
                        let excess = buf.len() - TAIL;
                        buf.drain(..excess);
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if !wait_for_data(&pipe, deadline) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    buf
}

fn apply_landlock(
    program: &Path,
    out_dir: Option<&Path>,
    mode: LandlockMode,
) -> Result<(), String> {
    let libraries = ["/lib", "/usr/lib", "/lib64", "/usr/lib64"].map(PathBuf::from);
    let mut execute = vec![program.to_path_buf()];
    execute.extend(libraries.iter().cloned());
    let policy = crate::landlock::Policy {
        read: libraries.to_vec(),
        execute,
        ..Default::default()
    };
    crate::landlock::enforce_with_output(&policy, out_dir, mode)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn apply_seccomp(_may_write: bool) -> Result<(), String> {
    Err("seccomp is not supported on this architecture".to_owned())
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn apply_seccomp(may_write: bool) -> Result<(), String> {
    let self_pid = rustix::process::getpid().as_raw_pid();
    super::syscalls::apply_seccomp(self_pid, may_write)
}
