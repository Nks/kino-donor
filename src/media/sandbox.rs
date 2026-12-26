use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStderr, ChildStdout, Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use landlock::{RulesetAttr, RulesetCreatedAttr};
use rustix::process::{Resource, Rlimit, setrlimit};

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

pub fn run(spec: ChildSpec) -> Result<ChildOutput, ChildError> {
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
    let overflow = Arc::new(AtomicBool::new(false));
    let stdout_overflow = Arc::clone(&overflow);
    let stdout_reader = thread::Builder::new()
        .name("sandbox-stdout".to_owned())
        .spawn(move || read_stdout(stdout_pipe, spec.max_stdout, &stdout_overflow));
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
        .spawn(move || read_stderr(stderr_pipe));
    let stderr_handle = match stderr_reader {
        Ok(handle) => handle,
        Err(_) => {
            kill_group(pid);
            let _ = child.wait();
            let _ = stdout_handle.join();
            return Err(ChildError::Spawn);
        }
    };
    let deadline = Instant::now()
        .checked_add(spec.timeout)
        .unwrap_or_else(Instant::now);
    let mut timed_out = false;
    let mut overflowed = false;
    loop {
        if overflow.load(Ordering::Relaxed) {
            kill_group(pid);
            overflowed = true;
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
    let status = child.wait();
    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr_tail = stderr_handle.join().unwrap_or_default();
    if overflowed {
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

pub fn exec_main(args: &[OsString]) -> ExitCode {
    let mut memory_mb = Limits::default().memory_mb;
    let mut cpu_seconds: Option<u64> = None;
    let mut file_size_bytes = Limits::default().file_size_bytes;
    let mut max_open_files = Limits::default().max_open_files;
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
            Some("--out-dir") => {
                out_dir = Some(PathBuf::from(value));
            }
            _ => return ExitCode::from(2),
        }
    }
    let Some(program) = program else {
        return ExitCode::from(2);
    };
    set_limit(Resource::As, memory_mb.saturating_mul(1024 * 1024));
    set_limit(Resource::Cpu, cpu_seconds.unwrap_or(20));
    set_limit(Resource::Fsize, file_size_bytes);
    set_limit(Resource::Nofile, u64::from(max_open_files));
    set_limit(Resource::Core, 0);
    let _ = rustix::process::nice(19);
    let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
    let program_path = Path::new(&program);
    apply_landlock(program_path, out_dir.as_deref());
    let mut cmd = Command::new(program_path);
    cmd.args(&program_args);
    let error = cmd.exec();
    eprintln!("sandbox-exec: {error}");
    ExitCode::from(127)
}

fn sandbox_exe() -> PathBuf {
    if let Ok(current) = std::env::current_exe() {
        if current.file_name().is_some_and(|name| name == "kino-donor") {
            return current;
        }
        if let Some(parent) = current.parent().and_then(|dir| dir.parent()) {
            let candidate = parent.join("kino-donor");
            if candidate.is_file() {
                return candidate;
            }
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

fn set_limit(resource: Resource, value: u64) {
    let _ = setrlimit(
        resource,
        Rlimit {
            current: Some(value),
            maximum: Some(value),
        },
    );
}

fn read_stdout(mut pipe: ChildStdout, max_stdout: usize, overflow: &AtomicBool) -> Vec<u8> {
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
            Err(_) => break,
        }
    }
    buf
}

fn read_stderr(mut pipe: ChildStderr) -> Vec<u8> {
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
            Err(_) => break,
        }
    }
    buf
}

fn apply_landlock(program: &Path, out_dir: Option<&Path>) {
    let Some(ruleset) =
        build_ruleset(program, out_dir, true).or_else(|| build_ruleset(program, out_dir, false))
    else {
        return;
    };
    let _ = ruleset.restrict_self();
}

fn build_ruleset(
    program: &Path,
    out_dir: Option<&Path>,
    with_net: bool,
) -> Option<landlock::RulesetCreated> {
    let mut ruleset = landlock::Ruleset::default()
        .handle_access(all_fs_access())
        .ok()?;
    if with_net {
        ruleset = ruleset.handle_access(all_net_access()).ok()?;
    }
    let mut ruleset = ruleset.create().ok()?;
    for ancestor in program.ancestors().skip(1) {
        ruleset = add_rule(ruleset, ancestor, landlock::AccessFs::Execute.into())?;
    }
    ruleset = add_rule(
        ruleset,
        program,
        landlock::AccessFs::ReadFile | landlock::AccessFs::Execute,
    )?;
    for dir in ["/lib", "/usr/lib", "/lib64", "/usr/lib64"] {
        if std::fs::metadata(dir).is_ok() {
            ruleset = add_rule(
                ruleset,
                Path::new(dir),
                landlock::AccessFs::ReadFile
                    | landlock::AccessFs::ReadDir
                    | landlock::AccessFs::Execute,
            )?;
        }
    }
    if let Some(dir) = out_dir {
        for ancestor in dir.ancestors().skip(1) {
            ruleset = add_rule(ruleset, ancestor, landlock::AccessFs::Execute.into())?;
        }
        ruleset = add_rule(
            ruleset,
            dir,
            landlock::AccessFs::ReadFile
                | landlock::AccessFs::ReadDir
                | landlock::AccessFs::WriteFile
                | landlock::AccessFs::Truncate
                | landlock::AccessFs::MakeReg,
        )?;
    }
    Some(ruleset)
}

fn all_fs_access() -> landlock::BitFlags<landlock::AccessFs> {
    landlock::AccessFs::Execute
        | landlock::AccessFs::WriteFile
        | landlock::AccessFs::ReadFile
        | landlock::AccessFs::ReadDir
        | landlock::AccessFs::RemoveDir
        | landlock::AccessFs::RemoveFile
        | landlock::AccessFs::MakeChar
        | landlock::AccessFs::MakeDir
        | landlock::AccessFs::MakeReg
        | landlock::AccessFs::MakeSock
        | landlock::AccessFs::MakeFifo
        | landlock::AccessFs::MakeBlock
        | landlock::AccessFs::MakeSym
        | landlock::AccessFs::Refer
        | landlock::AccessFs::Truncate
        | landlock::AccessFs::IoctlDev
        | landlock::AccessFs::ResolveUnix
}

fn all_net_access() -> landlock::BitFlags<landlock::AccessNet> {
    landlock::AccessNet::BindTcp
        | landlock::AccessNet::ConnectTcp
        | landlock::AccessNet::BindUdp
        | landlock::AccessNet::ConnectSendUdp
}

fn add_rule(
    ruleset: landlock::RulesetCreated,
    path: &Path,
    access: landlock::BitFlags<landlock::AccessFs>,
) -> Option<landlock::RulesetCreated> {
    if std::fs::metadata(path).is_err() {
        return Some(ruleset);
    }
    let fd = landlock::PathFd::new(path).ok()?;
    ruleset
        .add_rule(landlock::PathBeneath::new(fd, access))
        .ok()
}
