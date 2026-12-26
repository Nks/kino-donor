use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::AsFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStderr, ChildStdout, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use landlock::{Access, Compatible, RulesetAttr, RulesetCreatedAttr};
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

pub fn run(spec: ChildSpec) -> Result<ChildOutput, ChildError> {
    run_with_landlock(spec, LandlockMode::Auto)
}

pub fn run_with_landlock(
    spec: ChildSpec,
    landlock: LandlockMode,
) -> Result<ChildOutput, ChildError> {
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

pub fn landlock_abi() -> Option<u32> {
    if !landlock_probe_fs() {
        return None;
    }
    if landlock_probe_net() {
        if landlock_probe_scope() {
            Some(6)
        } else {
            Some(4)
        }
    } else {
        Some(1)
    }
}

fn landlock_probe_fs() -> bool {
    landlock::Ruleset::default()
        .set_compatibility(landlock::CompatLevel::HardRequirement)
        .handle_access(landlock::AccessFs::ReadFile)
        .map(|ruleset| ruleset.create().is_ok())
        .unwrap_or(false)
}

fn landlock_probe_net() -> bool {
    landlock::Ruleset::default()
        .set_compatibility(landlock::CompatLevel::HardRequirement)
        .handle_access(landlock::AccessFs::ReadFile)
        .and_then(|ruleset| ruleset.handle_access(landlock::AccessNet::ConnectTcp))
        .map(|ruleset| ruleset.create().is_ok())
        .unwrap_or(false)
}

fn landlock_probe_scope() -> bool {
    landlock::Ruleset::default()
        .set_compatibility(landlock::CompatLevel::HardRequirement)
        .handle_access(landlock::AccessFs::ReadFile)
        .and_then(|ruleset| {
            ruleset.scope(landlock::BitFlags::from(
                landlock::Scope::AbstractUnixSocket,
            ))
        })
        .map(|ruleset| ruleset.create().is_ok())
        .unwrap_or(false)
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
    if mode == LandlockMode::Off {
        return Ok(());
    }
    let Some(abi_id) = landlock_abi() else {
        if mode == LandlockMode::Auto {
            return Ok(());
        }
        return Err("sandbox-exec: landlock is not supported by the kernel".to_owned());
    };
    let mut scope_flags = landlock::BitFlags::<landlock::Scope>::EMPTY;
    if abi_id >= 4 {
        scope_flags |= landlock::BitFlags::from(landlock::Scope::Signal);
    }
    if abi_id >= 6 {
        scope_flags |= landlock::BitFlags::from(landlock::Scope::AbstractUnixSocket);
    }
    let scope = if scope_flags.is_empty() {
        None
    } else {
        Some(scope_flags)
    };
    let abi = match abi_id {
        1 => landlock::ABI::V1,
        4 => landlock::ABI::V4,
        _ => landlock::ABI::V6,
    };
    let mut attempts: Vec<(bool, Option<landlock::BitFlags<landlock::Scope>>)> = Vec::new();
    if scope.is_some() {
        attempts.push((abi_id >= 4, scope));
    }
    attempts.push((abi_id >= 4, None));
    attempts.push((false, None));
    for (with_net, attempt_scope) in attempts {
        if try_restrict(program, out_dir, abi, with_net, attempt_scope).is_ok() {
            return Ok(());
        }
    }
    Err("sandbox-exec: landlock ruleset could not be enforced".to_owned())
}

fn try_restrict(
    program: &Path,
    out_dir: Option<&Path>,
    abi: landlock::ABI,
    with_net: bool,
    scope: Option<landlock::BitFlags<landlock::Scope>>,
) -> Result<(), ()> {
    let mut ruleset = landlock::Ruleset::default()
        .handle_access(landlock::AccessFs::from_all(abi))
        .map_err(|_| ())?;
    if with_net {
        ruleset = ruleset
            .handle_access(landlock::AccessNet::from_all(abi))
            .map_err(|_| ())?;
    }
    if let Some(scope) = scope {
        ruleset = ruleset.scope(scope).map_err(|_| ())?;
    }
    let mut ruleset = ruleset.create().map_err(|_| ())?;
    ruleset = add_rule(
        ruleset,
        program,
        landlock::AccessFs::ReadFile | landlock::AccessFs::Execute,
    )
    .map_err(|_| ())?;
    if has_interp(program) {
        for dir in ["/lib", "/usr/lib", "/lib64", "/usr/lib64"] {
            if std::fs::metadata(dir).is_ok() {
                ruleset = add_rule(
                    ruleset,
                    Path::new(dir),
                    landlock::AccessFs::ReadFile
                        | landlock::AccessFs::ReadDir
                        | landlock::AccessFs::Execute,
                )
                .map_err(|_| ())?;
            }
        }
    }
    if let Some(dir) = out_dir {
        ruleset = add_rule(
            ruleset,
            dir,
            landlock::AccessFs::ReadFile
                | landlock::AccessFs::ReadDir
                | landlock::AccessFs::WriteFile
                | landlock::AccessFs::Truncate
                | landlock::AccessFs::MakeReg,
        )
        .map_err(|_| ())?;
    }
    let status = ruleset.restrict_self().map_err(|_| ())?;
    if status.ruleset != landlock::RulesetStatus::FullyEnforced {
        return Err(());
    }
    Ok(())
}

fn has_interp(program: &Path) -> bool {
    let Ok(mut file) = File::open(program) else {
        return false;
    };
    let mut head = [0u8; 64];
    if file.read_exact(&mut head).is_err() {
        return false;
    }
    if head.first() != Some(&0x7f)
        || head.get(1) != Some(&b'E')
        || head.get(2) != Some(&b'L')
        || head.get(3) != Some(&b'F')
    {
        return false;
    }
    let is_64 = head.get(4) == Some(&2);
    let is_32 = head.get(4) == Some(&1);
    if !is_64 && !is_32 {
        return false;
    }
    let (phoff, phentsize, phnum) = if is_64 {
        let Some(phoff) = u64_at(&head, 32) else {
            return false;
        };
        let Some(phentsize) = u16_at(&head, 54) else {
            return false;
        };
        let Some(phnum) = u16_at(&head, 56) else {
            return false;
        };
        (phoff, u64::from(phentsize), usize::from(phnum))
    } else {
        let Some(phoff) = u32_at(&head, 28) else {
            return false;
        };
        let Some(phentsize) = u16_at(&head, 42) else {
            return false;
        };
        let Some(phnum) = u16_at(&head, 44) else {
            return false;
        };
        (u64::from(phoff), u64::from(phentsize), usize::from(phnum))
    };
    if !(32..=256).contains(&phentsize) || !(1..=256).contains(&phnum) {
        return false;
    }
    for index in 0..phnum {
        let mut entry = vec![0u8; phentsize as usize];
        if file
            .seek(SeekFrom::Start(phoff + u64::from(index as u32) * phentsize))
            .is_err()
        {
            return false;
        }
        if file.read_exact(&mut entry).is_err() {
            return false;
        }
        if u32_at(&entry, 0) == Some(3) {
            return true;
        }
    }
    false
}

fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset.checked_add(2)?)?;
    let mut arr = [0u8; 2];
    arr.copy_from_slice(slice);
    Some(u16::from_le_bytes(arr))
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    let mut arr = [0u8; 4];
    arr.copy_from_slice(slice);
    Some(u32::from_le_bytes(arr))
}

fn u64_at(bytes: &[u8], offset: usize) -> Option<u64> {
    let slice = bytes.get(offset..offset.checked_add(8)?)?;
    let mut arr = [0u8; 8];
    arr.copy_from_slice(slice);
    Some(u64::from_le_bytes(arr))
}

fn add_rule(
    ruleset: landlock::RulesetCreated,
    path: &Path,
    access: landlock::BitFlags<landlock::AccessFs>,
) -> Result<landlock::RulesetCreated, ()> {
    let fd = landlock::PathFd::new(path).map_err(|_| ())?;
    ruleset
        .add_rule(landlock::PathBeneath::new(fd, access))
        .map_err(|_| ())
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn apply_seccomp() -> Result<(), String> {
    Err("sandbox-exec: seccomp is not supported on this architecture".to_owned())
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn apply_seccomp() -> Result<(), String> {
    #[cfg(target_arch = "x86_64")]
    let arch = seccompiler::TargetArch::x86_64;
    #[cfg(target_arch = "aarch64")]
    let arch = seccompiler::TargetArch::aarch64;
    let self_pid = rustix::process::getpid().as_raw_pid();
    let mut clone3_rules: BTreeMap<i64, Vec<seccompiler::SeccompRule>> = BTreeMap::new();
    clone3_rules.insert(libc::SYS_clone3, vec![]);
    install_seccomp(
        clone3_rules,
        arch,
        seccompiler::SeccompAction::Errno(libc::ENOSYS as u32),
    )?;
    let mut rules: BTreeMap<i64, Vec<seccompiler::SeccompRule>> = BTreeMap::new();
    deny_syscall(&mut rules, libc::SYS_socket)?;
    deny_syscall(&mut rules, libc::SYS_socketpair)?;
    deny_syscall(&mut rules, libc::SYS_ptrace)?;
    deny_syscall(&mut rules, libc::SYS_process_vm_readv)?;
    deny_syscall(&mut rules, libc::SYS_process_vm_writev)?;
    deny_other_pid(&mut rules, libc::SYS_kill, 0, self_pid)?;
    deny_other_pid(&mut rules, libc::SYS_tkill, 0, self_pid)?;
    deny_other_pid(&mut rules, libc::SYS_tgkill, 0, self_pid)?;
    deny_syscall(&mut rules, libc::SYS_pidfd_open)?;
    deny_syscall(&mut rules, libc::SYS_pidfd_getfd)?;
    deny_syscall(&mut rules, libc::SYS_pidfd_send_signal)?;
    deny_syscall(&mut rules, libc::SYS_setsid)?;
    deny_syscall(&mut rules, libc::SYS_setpgid)?;
    deny_other_pid(&mut rules, libc::SYS_prlimit64, 0, self_pid)?;
    deny_clone_without_thread(&mut rules, libc::SYS_clone)?;
    deny_syscall(&mut rules, libc::SYS_fork)?;
    deny_syscall(&mut rules, libc::SYS_vfork)?;
    deny_syscall(&mut rules, libc::SYS_execveat)?;
    deny_syscall(&mut rules, libc::SYS_memfd_create)?;
    deny_syscall(&mut rules, libc::SYS_unshare)?;
    deny_syscall(&mut rules, libc::SYS_setns)?;
    deny_syscall(&mut rules, libc::SYS_mount)?;
    deny_syscall(&mut rules, libc::SYS_umount2)?;
    deny_syscall(&mut rules, libc::SYS_pivot_root)?;
    deny_syscall(&mut rules, libc::SYS_chroot)?;
    deny_syscall(&mut rules, libc::SYS_bpf)?;
    deny_syscall(&mut rules, libc::SYS_perf_event_open)?;
    deny_syscall(&mut rules, libc::SYS_userfaultfd)?;
    deny_syscall(&mut rules, libc::SYS_io_uring_setup)?;
    deny_syscall(&mut rules, libc::SYS_io_uring_enter)?;
    deny_syscall(&mut rules, libc::SYS_io_uring_register)?;
    deny_syscall(&mut rules, libc::SYS_add_key)?;
    deny_syscall(&mut rules, libc::SYS_request_key)?;
    deny_syscall(&mut rules, libc::SYS_keyctl)?;
    deny_syscall(&mut rules, libc::SYS_init_module)?;
    deny_syscall(&mut rules, libc::SYS_finit_module)?;
    deny_syscall(&mut rules, libc::SYS_delete_module)?;
    install_seccomp(
        rules,
        arch,
        seccompiler::SeccompAction::Errno(libc::EPERM as u32),
    )?;
    Ok(())
}

fn install_seccomp(
    rules: BTreeMap<i64, Vec<seccompiler::SeccompRule>>,
    arch: seccompiler::TargetArch,
    match_action: seccompiler::SeccompAction,
) -> Result<(), String> {
    let filter = seccompiler::SeccompFilter::new(
        rules,
        seccompiler::SeccompAction::Allow,
        match_action,
        arch,
    )
    .map_err(|_| "sandbox-exec: seccomp filter could not be built".to_owned())?;
    let program = seccompiler::BpfProgram::try_from(filter)
        .map_err(|_| "sandbox-exec: seccomp filter could not be compiled".to_owned())?;
    seccompiler::apply_filter(&program)
        .map_err(|_| "sandbox-exec: seccomp filter could not be applied".to_owned())?;
    Ok(())
}

fn seccomp_rule(
    conditions: Vec<seccompiler::SeccompCondition>,
) -> Result<seccompiler::SeccompRule, String> {
    seccompiler::SeccompRule::new(conditions)
        .map_err(|_| "sandbox-exec: seccomp rule could not be built".to_owned())
}

fn seccomp_condition(
    arg_index: u8,
    op: seccompiler::SeccompCmpOp,
    value: u64,
) -> Result<seccompiler::SeccompCondition, String> {
    seccompiler::SeccompCondition::new(arg_index, seccompiler::SeccompCmpArgLen::Dword, op, value)
        .map_err(|_| "sandbox-exec: seccomp condition could not be built".to_owned())
}

fn deny_syscall(
    rules: &mut BTreeMap<i64, Vec<seccompiler::SeccompRule>>,
    number: i64,
) -> Result<(), String> {
    rules.insert(number, vec![]);
    Ok(())
}

fn deny_other_pid(
    rules: &mut BTreeMap<i64, Vec<seccompiler::SeccompRule>>,
    number: i64,
    offset: u8,
    self_pid: i32,
) -> Result<(), String> {
    let condition = seccomp_condition(
        offset,
        seccompiler::SeccompCmpOp::Ne,
        u64::try_from(self_pid).unwrap_or(0),
    )?;
    rules
        .entry(number)
        .or_default()
        .push(seccomp_rule(vec![condition])?);
    Ok(())
}

fn deny_clone_without_thread(
    rules: &mut BTreeMap<i64, Vec<seccompiler::SeccompRule>>,
    number: i64,
) -> Result<(), String> {
    let condition = seccomp_condition(
        0,
        seccompiler::SeccompCmpOp::MaskedEq(u64::from(libc::CLONE_THREAD.unsigned_abs())),
        0,
    )?;
    rules.insert(number, vec![seccomp_rule(vec![condition])?]);
    Ok(())
}
