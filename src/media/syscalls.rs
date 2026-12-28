#![cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]

use std::collections::BTreeMap;

use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};

type Rules = BTreeMap<i64, Vec<SeccompRule>>;

pub fn apply_seccomp(self_pid: i32, may_write: bool, may_lock: bool) -> Result<(), String> {
    #[cfg(target_arch = "x86_64")]
    let arch = TargetArch::x86_64;
    #[cfg(target_arch = "aarch64")]
    let arch = TargetArch::aarch64;

    let mut clone3_rules = Rules::new();
    allow(&mut clone3_rules, libc::SYS_clone3);
    install_seccomp(
        clone3_rules,
        arch,
        SeccompAction::Allow,
        SeccompAction::Errno(libc::ENOSYS as u32),
    )?;

    let mut rules = Rules::new();
    allow_common(&mut rules);
    #[cfg(target_arch = "x86_64")]
    allow_x86_64(&mut rules);
    allow_opening(&mut rules, may_write)?;
    allow_conditional(&mut rules, self_pid)?;
    if may_lock {
        allow_commands(&mut rules, &[libc::F_GETLK, libc::F_SETLK])?;
    }
    install_seccomp(
        rules,
        arch,
        SeccompAction::Errno(libc::EPERM as u32),
        SeccompAction::Allow,
    )
}

fn allow_common(rules: &mut Rules) {
    for number in [
        libc::SYS_read,
        libc::SYS_write,
        libc::SYS_readv,
        libc::SYS_writev,
        libc::SYS_pread64,
        libc::SYS_pwrite64,
        libc::SYS_preadv,
        libc::SYS_pwritev,
        libc::SYS_preadv2,
        libc::SYS_pwritev2,
        libc::SYS_lseek,
        libc::SYS_close,
        libc::SYS_newfstatat,
        libc::SYS_fstat,
        libc::SYS_statx,
        libc::SYS_readlinkat,
        libc::SYS_getdents64,
        libc::SYS_getcwd,
        libc::SYS_faccessat,
        libc::SYS_faccessat2,
        libc::SYS_ftruncate,
        libc::SYS_fsync,
        libc::SYS_fdatasync,
        libc::SYS_munmap,
        libc::SYS_mremap,
        libc::SYS_madvise,
        libc::SYS_brk,
        libc::SYS_futex,
        libc::SYS_set_robust_list,
        libc::SYS_set_tid_address,
        libc::SYS_rseq,
        libc::SYS_sched_yield,
        libc::SYS_sched_getaffinity,
        libc::SYS_rt_sigaction,
        libc::SYS_rt_sigprocmask,
        libc::SYS_rt_sigreturn,
        libc::SYS_sigaltstack,
        libc::SYS_clock_gettime,
        libc::SYS_clock_nanosleep,
        libc::SYS_nanosleep,
        libc::SYS_restart_syscall,
        libc::SYS_gettimeofday,
        libc::SYS_ppoll,
        libc::SYS_pselect6,
        libc::SYS_pipe2,
        libc::SYS_eventfd2,
        libc::SYS_dup,
        libc::SYS_dup3,
        libc::SYS_getrandom,
        libc::SYS_uname,
        libc::SYS_sysinfo,
        libc::SYS_getrusage,
        libc::SYS_getpid,
        libc::SYS_getppid,
        libc::SYS_getuid,
        libc::SYS_geteuid,
        libc::SYS_getgid,
        libc::SYS_getegid,
        libc::SYS_getpgid,
        libc::SYS_getsid,
        libc::SYS_gettid,
        libc::SYS_getresuid,
        libc::SYS_getresgid,
        libc::SYS_exit,
        libc::SYS_exit_group,
        libc::SYS_execve,
        libc::SYS_clone3,
    ] {
        allow(rules, number);
    }
}

#[cfg(target_arch = "x86_64")]
fn allow_x86_64(rules: &mut Rules) {
    for number in [
        libc::SYS_stat,
        libc::SYS_lstat,
        libc::SYS_readlink,
        libc::SYS_access,
        libc::SYS_poll,
        libc::SYS_select,
        libc::SYS_pipe,
        libc::SYS_eventfd,
        libc::SYS_dup2,
        libc::SYS_time,
        libc::SYS_getpgrp,
        libc::SYS_arch_prctl,
    ] {
        allow(rules, number);
    }
}

fn allow_opening(rules: &mut Rules, may_write: bool) -> Result<(), String> {
    for (number, flags_index) in [
        (libc::SYS_openat, 2),
        #[cfg(target_arch = "x86_64")]
        (libc::SYS_open, 1),
    ] {
        if may_write {
            allow(rules, number);
        } else {
            allow_when(
                rules,
                number,
                vec![none_of(
                    flags_index,
                    libc::O_WRONLY | libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC,
                )?],
            )?;
        }
    }
    Ok(())
}

fn allow_conditional(rules: &mut Rules, self_pid: i32) -> Result<(), String> {
    let self_pid = u64::try_from(self_pid).map_err(|_| "invalid pid".to_owned())?;
    let clone_thread = u64::from(libc::CLONE_THREAD.unsigned_abs());
    let exec = u64::from(libc::PROT_EXEC.unsigned_abs());
    let write_exec = u64::from((libc::PROT_WRITE | libc::PROT_EXEC).unsigned_abs());

    allow_when(
        rules,
        libc::SYS_mprotect,
        vec![none_of(2, libc::PROT_EXEC)?],
    )?;
    allow_when(rules, libc::SYS_mmap, vec![none_of(2, libc::PROT_EXEC)?])?;
    allow_when(
        rules,
        libc::SYS_mmap,
        vec![
            condition(2, SeccompCmpOp::MaskedEq(write_exec), exec)?,
            none_of(3, libc::MAP_ANONYMOUS)?,
        ],
    )?;

    allow_when(
        rules,
        libc::SYS_clone,
        vec![condition(
            0,
            SeccompCmpOp::MaskedEq(clone_thread),
            clone_thread,
        )?],
    )?;
    allow_when(
        rules,
        libc::SYS_prlimit64,
        vec![condition(0, SeccompCmpOp::Eq, 0)?, null_pointer(2)?],
    )?;
    allow_when(
        rules,
        libc::SYS_prlimit64,
        vec![condition(0, SeccompCmpOp::Eq, self_pid)?, null_pointer(2)?],
    )?;
    allow_when(
        rules,
        libc::SYS_tkill,
        vec![condition(0, SeccompCmpOp::Eq, self_pid)?],
    )?;
    allow_when(
        rules,
        libc::SYS_tgkill,
        vec![condition(0, SeccompCmpOp::Eq, self_pid)?],
    )?;

    allow_commands(
        rules,
        &[
            libc::F_DUPFD,
            libc::F_DUPFD_CLOEXEC,
            libc::F_GETFD,
            libc::F_SETFD,
            libc::F_GETFL,
        ],
    )?;
    allow_when(
        rules,
        libc::SYS_fcntl,
        vec![
            condition(1, SeccompCmpOp::Eq, libc::F_SETFL as u64)?,
            none_of(2, libc::O_ASYNC)?,
        ],
    )?;

    for request in [
        libc::TCGETS as u64,
        libc::TIOCGWINSZ as u64,
        libc::FIONREAD as u64,
    ] {
        allow_when(
            rules,
            libc::SYS_ioctl,
            vec![condition(1, SeccompCmpOp::Eq, request)?],
        )?;
    }

    allow_when(
        rules,
        libc::SYS_prctl,
        vec![condition(0, SeccompCmpOp::Eq, libc::PR_SET_NAME as u64)?],
    )
}

/// Commands of `fcntl`.
fn allow_commands(rules: &mut Rules, commands: &[i32]) -> Result<(), String> {
    for command in commands {
        let command = u64::from(command.unsigned_abs());
        let is_command = condition(1, SeccompCmpOp::Eq, command)?;
        allow_when(rules, libc::SYS_fcntl, vec![is_command])?;
    }
    Ok(())
}

fn allow(rules: &mut Rules, number: i64) {
    rules.insert(number, Vec::new());
}

fn allow_when(
    rules: &mut Rules,
    number: i64,
    conditions: Vec<SeccompCondition>,
) -> Result<(), String> {
    rules.entry(number).or_default().push(rule(conditions)?);
    Ok(())
}

fn rule(conditions: Vec<SeccompCondition>) -> Result<SeccompRule, String> {
    SeccompRule::new(conditions)
        .map_err(|error| format!("seccomp rule could not be built: {error}"))
}

fn condition(arg_index: u8, op: SeccompCmpOp, value: u64) -> Result<SeccompCondition, String> {
    SeccompCondition::new(arg_index, SeccompCmpArgLen::Dword, op, value)
        .map_err(|error| format!("seccomp condition could not be built: {error}"))
}

fn none_of(arg_index: u8, flags: i32) -> Result<SeccompCondition, String> {
    condition(
        arg_index,
        SeccompCmpOp::MaskedEq(u64::from(flags.unsigned_abs())),
        0,
    )
}

fn null_pointer(arg_index: u8) -> Result<SeccompCondition, String> {
    SeccompCondition::new(arg_index, SeccompCmpArgLen::Qword, SeccompCmpOp::Eq, 0)
        .map_err(|error| format!("seccomp condition could not be built: {error}"))
}

fn install_seccomp(
    rules: Rules,
    arch: TargetArch,
    default_action: SeccompAction,
    match_action: SeccompAction,
) -> Result<(), String> {
    let filter = SeccompFilter::new(rules, default_action, match_action, arch)
        .map_err(|error| format!("seccomp filter could not be built: {error}"))?;
    let program = BpfProgram::try_from(filter)
        .map_err(|error| format!("seccomp filter could not be compiled: {error}"))?;
    seccompiler::apply_filter(&program)
        .map_err(|error| format!("seccomp filter could not be applied: {error}"))?;
    Ok(())
}
