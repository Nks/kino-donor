use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::os::fd::AsFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStderr, ChildStdout, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Resource, Rlimit, setrlimit};

use crate::config::LandlockMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub memory_mb: u64,
    pub cpu_seconds: Option<u64>,
    pub file_size_bytes: u64,
    pub max_open_files: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            memory_mb: 512,
            cpu_seconds: None,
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

static MEDIA_CHILD_LOCK: Mutex<()> = Mutex::new(());

pub fn run(spec: ChildSpec) -> Result<ChildOutput, ChildError> {
    run_with_landlock(spec, LandlockMode::Auto)
}

pub fn run_with_landlock(
    spec: ChildSpec,
    landlock: LandlockMode,
) -> Result<ChildOutput, ChildError> {
    let _child_guard = match MEDIA_CHILD_LOCK.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let deadline = Instant::now()
        .checked_add(spec.timeout)
        .unwrap_or_else(Instant::now);
    let cpu_seconds = spec
        .limits
        .cpu_seconds
        .unwrap_or_else(|| spec.timeout.as_secs().max(1));
    let mut cmd = Command::new(sandbox_exe());
    cmd.arg("sandbox-exec");
    cmd.arg("--memory-mb");
    cmd.arg(spec.limits.memory_mb.to_string());
    cmd.arg("--cpu-seconds");
    cmd.arg(cpu_seconds.to_string());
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
    let mut child = cmd.spawn().map_err(|_| ChildError::Spawn)?;
    let pid = child.id();
    let Some(stdout_pipe) = child.stdout.take() else {
        kill_group(pid);
        let _ = child.wait();
        return Err(ChildError::Spawn);
    };
    let Some(stderr_pipe) = child.stderr.take() else {
        kill_group(pid);
        let _ = child.wait();
        return Err(ChildError::Spawn);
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
        Err(_) => {
            kill_group(pid);
            let _ = child.wait();
            return Err(ChildError::Spawn);
        }
    };
    let stderr_reader = thread::Builder::new()
        .name("sandbox-stderr".to_owned())
        .spawn(move || read_stderr(stderr_pipe, deadline));
    let stderr_handle = match stderr_reader {
        Ok(handle) => handle,
        Err(_) => {
            kill_group(pid);
            let _ = child.wait();
            let _ = stdout_handle.join();
            return Err(ChildError::Spawn);
        }
    };
    let mut timed_out = false;
    loop {
        if overflow.load(Ordering::Relaxed) {
            kill_group(pid);
            break;
        }
        match child.try_wait() {
            Ok(Some(_status)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_group(pid);
                    timed_out = true;
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                kill_group(pid);
                break;
            }
        }
    }
    kill_group(pid);
    let status = child.wait();
    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr_tail = stderr_handle.join().unwrap_or_default();
    if overflow.load(Ordering::Relaxed) {
        return Err(ChildError::OutputTooLarge);
    }
    if timed_out {
        return Err(ChildError::Timeout);
    }
    match status {
        Ok(status) => Ok(ChildOutput {
            status_ok: status.success(),
            stdout,
            stderr_tail: String::from_utf8_lossy(&stderr_tail).into_owned(),
        }),
        Err(_) => Err(ChildError::Spawn),
    }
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
    let mut memory_mb = Limits::default().memory_mb;
    let mut cpu_seconds: Option<u64> = None;
    let mut file_size_bytes = Limits::default().file_size_bytes;
    let mut max_open_files = Limits::default().max_open_files;
    let mut landlock = LandlockMode::Auto;
    let mut out_dir: Option<PathBuf> = None;
    let mut program: Option<OsString> = None;
    let mut program_args: Vec<OsString> = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg.as_os_str() == "--" {
            program = iter.next().cloned();
            program_args = iter.cloned().collect();
            break;
        }
        let Some(value) = iter.next() else {
            return ExitCode::from(2);
        };
        match arg.to_str() {
            Some("--memory-mb") => {
                let Some(parsed) = parse_u64(value) else {
                    return ExitCode::from(2);
                };
                memory_mb = parsed;
            }
            Some("--cpu-seconds") => {
                let Some(parsed) = parse_u64(value) else {
                    return ExitCode::from(2);
                };
                cpu_seconds = Some(parsed);
            }
            Some("--file-size-bytes") => {
                let Some(parsed) = parse_u64(value) else {
                    return ExitCode::from(2);
                };
                file_size_bytes = parsed;
            }
            Some("--nofile") => {
                let Some(parsed) = parse_u64(value).and_then(|v| u32::try_from(v).ok()) else {
                    return ExitCode::from(2);
                };
                max_open_files = parsed;
            }
            Some("--landlock") => {
                landlock = match value.to_str() {
                    Some("auto") => LandlockMode::Auto,
                    Some("off") => LandlockMode::Off,
                    Some("require") => LandlockMode::Require,
                    _ => return ExitCode::from(2),
                };
            }
            Some("--out-dir") => {
                out_dir = Some(PathBuf::from(value));
            }
            _ => return ExitCode::from(2),
        }
    }
    let Some(program) = program else {
        return ExitCode::from(2);
    };
    if set_limit(Resource::As, memory_mb.saturating_mul(1024 * 1024)).is_err() {
        eprintln!("sandbox-exec: cannot set address-space limit");
        return ExitCode::from(1);
    }
    if set_limit(Resource::Cpu, cpu_seconds.unwrap_or(20)).is_err() {
        eprintln!("sandbox-exec: cannot set cpu limit");
        return ExitCode::from(1);
    }
    if set_limit(Resource::Fsize, file_size_bytes).is_err() {
        eprintln!("sandbox-exec: cannot set file-size limit");
        return ExitCode::from(1);
    }
    if set_limit(Resource::Nofile, u64::from(max_open_files)).is_err() {
        eprintln!("sandbox-exec: cannot set open-file limit");
        return ExitCode::from(1);
    }
    if set_limit(Resource::Core, 0).is_err() {
        eprintln!("sandbox-exec: cannot set core limit");
        return ExitCode::from(1);
    }
    let _ = rustix::process::nice(19);
    let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
    let program_path = Path::new(&program);
    if let Err(message) = apply_landlock(program_path, out_dir.as_deref(), landlock) {
        eprintln!("{message}");
        return ExitCode::from(1);
    }
    if let Err(message) = apply_seccomp() {
        eprintln!("{message}");
        return ExitCode::from(1);
    }
    let mut cmd = Command::new(program_path);
    cmd.args(&program_args);
    let error = cmd.exec();
    eprintln!("sandbox-exec: {error}");
    ExitCode::from(127)
}

fn sandbox_exe() -> PathBuf {
    if let Ok(guard) = TEST_SANDBOX_EXE.lock() {
        if let Some(path) = guard.as_ref() {
            return path.clone();
        }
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

fn parse_u64(value: &OsString) -> Option<u64> {
    value.to_str()?.parse().ok()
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
                if Instant::now() >= deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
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
                if Instant::now() >= deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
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
        write: out_dir.map(Path::to_path_buf).into_iter().collect(),
        ..Default::default()
    };
    crate::landlock::enforce(&policy, mode)
        .map(|_| ())
        .map_err(|error| format!("sandbox-exec: {error}"))
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn apply_seccomp() -> Result<(), String> {
    Err("sandbox-exec: seccomp is not supported on this architecture".to_owned())
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn apply_seccomp() -> Result<(), String> {
    let self_pid = rustix::process::getpid().as_raw_pid();
    let self_tid = rustix::thread::gettid().as_raw_pid();
    super::syscalls::apply_seccomp(self_pid, self_tid)
}
