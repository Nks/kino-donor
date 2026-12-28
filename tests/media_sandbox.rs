#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Once};
use std::time::{Duration, Instant};

use kino_donor::config::LandlockMode;
use kino_donor::landlock::{Policy, enforce};
use kino_donor::media::sandbox::{
    ChildError, ChildOutput, ChildSpec, Limits, MediaSlot, SlotError, media_slot, run,
    set_test_sandbox_exe,
};
use kino_donor::shutdown::Stop;

fn run_caged(spec: ChildSpec, landlock: LandlockMode) -> Result<ChildOutput, ChildError> {
    run(
        &media_slot(&|| false, None).unwrap(),
        spec,
        landlock,
        &|| false,
    )
}

static SANDBOX_EXE_INIT: Once = Once::new();

fn sandbox_exe() -> PathBuf {
    std::env::var("CARGO_BIN_EXE_kino-donor")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| {
                    exe.parent()
                        .and_then(|deps| deps.parent())
                        .map(|dir| dir.join("kino-donor"))
                })
                .unwrap_or_else(|| PathBuf::from("/proc/self/exe"))
        })
}

fn ensure_sandbox_exe() {
    SANDBOX_EXE_INIT.call_once(|| set_test_sandbox_exe(sandbox_exe()));
}

fn kernel_at_least(required_major: u32, required_minor: u32) -> bool {
    let Ok(release) = std::fs::read_to_string("/proc/sys/kernel/osrelease") else {
        return false;
    };
    let mut parts = release.split(['.', '-']);
    let Some(major) = parts.next().and_then(|value| value.parse::<u32>().ok()) else {
        return false;
    };
    let Some(minor) = parts.next().and_then(|value| value.parse::<u32>().ok()) else {
        return false;
    };
    major > required_major || (major == required_major && minor >= required_minor)
}

fn landlock_available() -> bool {
    kernel_at_least(5, 13)
}

fn landlock_require_available() -> bool {
    kernel_at_least(6, 7)
}

fn write_input(content: &[u8]) -> (tempfile::TempDir, File) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.bin");
    std::fs::write(&path, content).unwrap();
    let file = File::open(&path).unwrap();
    (dir, file)
}

fn run_child(
    program: &Path,
    args: &[&str],
    input: File,
    timeout: Duration,
    max_stdout: usize,
    limits: Limits,
) -> Result<ChildOutput, ChildError> {
    let slot = media_slot(&|| false, None).unwrap();
    run_child_in(&slot, program, args, input, timeout, max_stdout, limits)
}

fn run_child_in(
    slot: &MediaSlot,
    program: &Path,
    args: &[&str],
    input: File,
    timeout: Duration,
    max_stdout: usize,
    limits: Limits,
) -> Result<ChildOutput, ChildError> {
    ensure_sandbox_exe();
    run(
        slot,
        ChildSpec {
            program,
            args: args.iter().map(OsString::from).collect(),
            input,
            out_dir: None,
            timeout,
            max_stdout,
            limits,
        },
        LandlockMode::Auto,
        &|| false,
    )
}

fn run_mode(
    program: &Path,
    args: &[&str],
    input: File,
    mode: LandlockMode,
) -> Result<ChildOutput, ChildError> {
    ensure_sandbox_exe();
    run_caged(
        ChildSpec {
            program,
            args: args.iter().map(OsString::from).collect(),
            input,
            out_dir: None,
            timeout: Duration::from_secs(10),
            max_stdout: 65_536,
            limits: Limits::default(),
        },
        mode,
    )
}

fn run_python(script: &str, mode: LandlockMode) -> ChildOutput {
    let (_dir, input) = write_input(b"");
    run_mode(Path::new("/usr/bin/python3"), &["-c", script], input, mode).expect("run")
}

fn stdout_text(output: &ChildOutput) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn run_direct(script: &str) -> std::process::Output {
    std::process::Command::new("/usr/bin/python3")
        .arg("-c")
        .arg(script)
        .output()
        .expect("direct run")
}

fn assert_direct_allowed(script: &str) {
    let output = run_direct(script);
    assert!(output.status.success(), "direct run failed: {output:?}");
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(text.contains("ALLOWED"), "expected ALLOWED, got: {text}");
    assert!(
        !text.contains("BLOCKED"),
        "expected no BLOCKED, got: {text}"
    );
}

fn assert_denied(output: &ChildOutput) {
    assert!(
        output.status.success(),
        "expected caged run to complete: {output:?}"
    );
    let text = stdout_text(output);
    assert!(text.contains("BLOCKED"), "expected BLOCKED, got: {text}");
    assert!(
        !text.contains("ALLOWED"),
        "expected no ALLOWED, got: {text}"
    );
}

fn python_attempt(body: &str) -> String {
    format!(
        "try:\n{body}\nexcept PermissionError as error:\n    print(\"EPERM\" if error.errno == 1 else \"BLOCKED\")\nexcept Exception:\n    print(\"BLOCKED\")\n"
    )
}

fn assert_epperm(output: &ChildOutput) {
    assert!(
        output.status.success(),
        "expected caged run to complete: {output:?}"
    );
    let text = stdout_text(output);
    assert!(text.contains("EPERM"), "expected EPERM, got: {text}");
    assert!(
        !text.contains("ALLOWED"),
        "expected no ALLOWED, got: {text}"
    );
}

fn path_literal(path: &Path) -> String {
    format!("{:?}", path.display().to_string())
}

fn proc_cmdlines() -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let is_numeric = name
            .to_str()
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
        if !is_numeric {
            continue;
        }
        if let Ok(bytes) = std::fs::read(entry.path().join("cmdline")) {
            out.push(
                bytes
                    .split(|byte| *byte == 0)
                    .filter(|part| !part.is_empty())
                    .map(|part| String::from_utf8_lossy(part).into_owned())
                    .collect(),
            );
        }
    }
    out
}

fn zombie_children() -> Vec<u32> {
    let self_pid = std::process::id();
    let mut zombies = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return zombies;
    };
    for entry in entries.flatten() {
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let mut fields = stat.split_at(close + 1).1.split_whitespace();
        if fields.next() == Some("Z")
            && fields
                .next()
                .is_some_and(|ppid| ppid.parse::<u32>().is_ok_and(|v| v == self_pid))
        {
            zombies.push(
                entry
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
                    .parse::<u32>()
                    .unwrap_or(0),
            );
        }
    }
    zombies
}

const READ_PASSWD: &str = r#"try:
    open("/etc/passwd").close()
    print("ALLOWED")
except Exception:
    print("BLOCKED")
"#;

const READ_PARENT_ENVIRON: &str = r#"import os
try:
    open(f"/proc/{os.getppid()}/environ").close()
    print("ALLOWED")
except Exception:
    print("BLOCKED")
"#;

const EXEC_OTHER: &str = r#"import os
print("EXEC", flush=True)
try:
    os.execv("/bin/true", ["/bin/true"])
except Exception:
    print("BLOCKED")
"#;

const FORK: &str = r#"import os
try:
    pid = os.fork()
    if pid == 0:
        os._exit(0)
    print("ALLOWED")
except Exception:
    print("BLOCKED")
"#;

const KILL_PARENT: &str = r#"import os, signal
print("ALLOWED", flush=True)
try:
    os.kill(os.getppid(), signal.SIGKILL)
except Exception:
    print("BLOCKED")
"#;

const SETPGID: &str = r#"import os
try:
    os.setpgid(0, 0)
    print("ALLOWED")
except Exception:
    print("BLOCKED")
"#;

#[test]
fn stdin_carries_input_file() {
    let (_dir, input) = write_input(b"hello\n");
    let output = run_child(
        Path::new("/bin/cat"),
        &[],
        input,
        Duration::from_secs(10),
        65_536,
        Limits::default(),
    )
    .expect("run");
    assert!(output.status.success());
    assert_eq!(output.stdout, b"hello\n");
}

#[test]
fn nonzero_exit_is_not_an_error() {
    let (_dir, input) = write_input(b"");
    let output = run_child(
        Path::new("/bin/false"),
        &[],
        input,
        Duration::from_secs(10),
        65_536,
        Limits::default(),
    )
    .expect("run");
    assert!(!output.status.success());
}

#[test]
fn missing_program_reports_failure() {
    let (_dir, input) = write_input(b"");
    let output = run_child(
        Path::new("/nonexistent-kd-xyz"),
        &[],
        input,
        Duration::from_secs(10),
        65_536,
        Limits::default(),
    )
    .expect("run");
    assert!(!output.status.success());
}

#[test]
fn environment_is_empty() {
    let (_dir, input) = write_input(b"");
    let output = run_child(
        Path::new("/bin/sh"),
        &[
            "-c",
            "if [ -n \"$CARGO\" ]; then echo set; else echo unset; fi",
        ],
        input,
        Duration::from_secs(10),
        65_536,
        Limits::default(),
    )
    .expect("run");
    assert!(output.status.success());
    assert_eq!(output.stdout, b"unset\n");
}

#[test]
fn a_busy_child_meets_the_time_limit_before_the_cpu_limit() {
    let (_dir, input) = write_input(b"");
    let result = run_child(
        Path::new("/usr/bin/python3"),
        &["-c", "while True: pass"],
        input,
        Duration::from_millis(1_900),
        65_536,
        Limits::default(),
    );
    assert_eq!(result.err(), Some(ChildError::Timeout));
}

#[test]
fn deadline_kills_long_running_child() {
    let marker = format!("kd-cage-deadline-{}", std::process::id());
    let (_dir, input) = write_input(b"");
    let slot = media_slot(&|| false, None).unwrap();
    let started = Instant::now();
    let result = run_child_in(
        &slot,
        Path::new("/usr/bin/python3"),
        &["-c", "import time; time.sleep(601)", marker.as_str()],
        input,
        Duration::from_secs(1),
        65_536,
        Limits::default(),
    );
    assert_eq!(result.err(), Some(ChildError::Timeout));
    assert!(started.elapsed() < Duration::from_secs(5));
    let marker_left = || {
        proc_cmdlines()
            .iter()
            .any(|args| args.iter().any(|arg| arg == &marker))
    };
    for _ in 0..40 {
        if !marker_left() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!marker_left(), "child with marker {marker} is still alive");
}

#[test]
fn oom_score_adj_is_1000_in_child() {
    let (_dir, input) = write_input(b"");
    let output = run_mode(
        Path::new("/bin/cat"),
        &["/proc/self/oom_score_adj"],
        input,
        LandlockMode::Off,
    )
    .expect("run");
    assert!(output.status.success(), "caged run failed: {output:?}");
    assert_eq!(stdout_text(&output).trim(), "1000");
}

#[test]
fn oom_score_adj_is_1000_under_the_policy_of_the_agent() {
    const CHILD_ENV: &str = "KINO_DONOR_OOM_CHILD";
    const NAME: &str = "oom_score_adj_is_1000_under_the_policy_of_the_agent";
    if std::env::var_os(CHILD_ENV).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }
    let (dir, input) = write_input(b"");
    let policy = Policy {
        read: vec![dir.path().to_path_buf(), PathBuf::from("/proc")],
        execute: ["/bin", "/lib", "/usr/lib", "/proc/self/exe"]
            .map(PathBuf::from)
            .into_iter()
            .chain([sandbox_exe()])
            .collect(),
        write: vec![dir.path().to_path_buf()],
        write_files: vec![PathBuf::from("/proc"), PathBuf::from("/dev/null")],
        connect_ports: vec![443, 53],
        ..Policy::default()
    };
    enforce(&policy, LandlockMode::Auto).unwrap();
    let output = run_mode(
        Path::new("/bin/cat"),
        &["/proc/self/oom_score_adj"],
        input,
        LandlockMode::Off,
    )
    .expect("run");
    assert!(output.status.success(), "caged run failed: {output:?}");
    assert_eq!(stdout_text(&output).trim(), "1000");
}

fn sandbox_exec(args: &[&str]) -> std::process::Output {
    std::process::Command::new(sandbox_exe())
        .arg("sandbox-exec")
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn a_failed_set_up_has_an_exit_code_of_its_own() {
    for (args, message) in [
        (vec!["--landlock", "off"], "incomplete arguments"),
        (
            vec!["--memory-mb", "many", "--", "/bin/true"],
            "invalid arguments",
        ),
        (
            vec!["--parent-pid", "2147483647", "--", "/bin/true"],
            "the parent process is gone",
        ),
        (vec!["--", "/nonexistent-kd-program"], "No such file"),
    ] {
        let output = sandbox_exec(&args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(125), "{args:?}: {output:?}");
        assert!(stderr.starts_with("sandbox-exec: "), "{stderr}");
        assert!(stderr.contains(message), "{stderr}");
    }

    let (_dir, input) = write_input(b"");
    let missing = Path::new("/nonexistent-kd-program");
    let output = run_mode(missing, &[], input, LandlockMode::Auto).unwrap();
    assert!(
        output.set_up_failed && !output.status.success(),
        "{output:?}"
    );
    assert!(output.stderr_tail.starts_with("sandbox-exec: "));
    assert_eq!(output.stderr_tail.lines().count(), 1, "{output:?}");
    for (script, said) in [
        ("exit 1", ""),
        (
            "echo 'sandbox-exec: a lie' >&2; exit 125",
            "sandbox-exec: a lie",
        ),
        (
            "read -r line < /proc/$$/cmdline; echo \"$line\" >&2; exit 125",
            "-cread -r line",
        ),
    ] {
        let (_dir, input) = write_input(b"");
        let shell = Path::new("/bin/sh");
        let output = run_mode(shell, &["-c", script], input, LandlockMode::Off).unwrap();
        assert!(
            !output.set_up_failed && !output.status.success(),
            "{output:?}"
        );
        assert!(output.stderr_tail.contains(said), "{output:?}");
        assert!(!output.stderr_tail.contains("--failure-mark"), "{output:?}");
    }
}

#[test]
fn the_caged_program_dies_with_the_agent() {
    let script = format!(
        r#"import os, subprocess, time
child = subprocess.Popen(
    [{:?}, "sandbox-exec", "--parent-pid", str(os.getpid()), "--", "/bin/sleep", "20"],
    stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    process_group=0)
for _ in range(200):
    if open(f"/proc/{{child.pid}}/cmdline").read().startswith("/bin/sleep"):
        print(child.pid, flush=True)
        break
    time.sleep(0.02)
os._exit(0)
"#,
        sandbox_exe().to_str().unwrap()
    );
    let output = run_direct(&script);
    let pid = String::from_utf8(output.stdout.clone()).unwrap();
    let pid = pid.trim();
    assert!(!pid.is_empty(), "the program never started: {output:?}");
    let cmdline = Path::new("/proc").join(pid).join("cmdline");
    let deadline = Instant::now() + Duration::from_secs(3);
    while std::fs::read(&cmdline).is_ok_and(|text| !text.is_empty()) {
        assert!(Instant::now() < deadline, "the program outlived its parent");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_running_child_ends_when_the_agent_is_stopped_or_blocked() {
    ensure_sandbox_exe();
    let marker = format!("kd-cage-stopped-{}", std::process::id());
    let is_running = || {
        proc_cmdlines()
            .iter()
            .any(|args| args.iter().any(|arg| arg == &marker))
    };
    let (_dir, input) = write_input(b"");
    let slot = media_slot(&|| false, None).unwrap();
    let started = Instant::now();
    let result = run(
        &slot,
        ChildSpec {
            program: Path::new("/usr/bin/python3"),
            args: ["-c", "import time; time.sleep(601)", marker.as_str()]
                .map(OsString::from)
                .to_vec(),
            input,
            out_dir: None,
            timeout: Duration::from_secs(10),
            max_stdout: 1024,
            limits: Limits::default(),
        },
        LandlockMode::Auto,
        &|| started.elapsed() > Duration::from_millis(500),
    );
    assert_eq!(result, Err(ChildError::Stopped));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(!is_running());
}

#[test]
fn a_long_run_is_watched_less_often_but_ends_in_time() {
    let looks = AtomicU64::new(0);
    let run_sleep = |limit: Duration, is_stopped: &dyn Fn(Instant) -> bool| {
        let (_dir, input) = write_input(b"");
        ensure_sandbox_exe();
        let slot = media_slot(&|| false, None).unwrap();
        let started = Instant::now();
        let spec = ChildSpec {
            program: Path::new("/bin/sleep"),
            args: vec![OsString::from("20")],
            input,
            out_dir: None,
            timeout: limit,
            max_stdout: 1024,
            limits: Limits::default(),
        };
        looks.store(0, Ordering::Relaxed);
        let result = run(&slot, spec, LandlockMode::Off, &|| {
            looks.fetch_add(1, Ordering::Relaxed);
            is_stopped(started)
        });
        (result.unwrap_err(), started.elapsed())
    };
    let limit = Duration::from_millis(3_050);
    let least_delay = |error: ChildError, is_stopped: &dyn Fn(Instant) -> bool, limit: Duration| {
        (0..3)
            .map(|_| {
                let (ended, took) = run_sleep(limit, is_stopped);
                assert_eq!(ended, error);
                assert!(looks.load(Ordering::Relaxed) < 140, "{looks:?} looks");
                took.saturating_sub(Duration::from_millis(3_050))
            })
            .min()
            .unwrap()
    };
    let most = Duration::from_millis(150);
    let late = least_delay(ChildError::Timeout, &|_| false, limit);
    assert!(late < most, "the time limit was {late:?} late");
    let late = least_delay(
        ChildError::Stopped,
        &|started| started.elapsed() >= limit,
        Duration::from_secs(10),
    );
    assert!(late < most, "the stop was {late:?} late");
}

#[test]
fn the_readers_of_a_silent_child_sleep_until_it_writes() {
    let (_dir, input) = write_input(b"");
    let slot = media_slot(&|| false, None).unwrap();
    let wake_ups = || -> u64 {
        std::fs::read_dir("/proc/self/task")
            .unwrap()
            .flatten()
            .filter_map(|task| std::fs::read_to_string(task.path().join("status")).ok())
            .filter(|status| status.starts_with("Name:\tsandbox-std"))
            .filter_map(|status| {
                let line = status
                    .lines()
                    .find(|line| line.starts_with("voluntary_ctxt_switches"))?;
                line.split_whitespace().nth(1)?.parse::<u64>().ok()
            })
            .sum()
    };
    let most = AtomicU64::new(0);
    let done = AtomicBool::new(false);
    let output = std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                most.fetch_max(wake_ups(), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let output = run_child_in(
            &slot,
            Path::new("/usr/bin/python3"),
            &["-c", "import time; time.sleep(2); print('late')"],
            input,
            Duration::from_secs(10),
            1024,
            Limits::default(),
        );
        done.store(true, Ordering::Relaxed);
        output
    })
    .unwrap();
    assert_eq!(output.stdout, b"late\n");
    let most = most.load(Ordering::Relaxed);
    assert!((1..=20).contains(&most), "{most} wake-ups");
}

#[test]
fn waiting_for_the_slot_ends_with_the_limit_or_the_stop_signal() {
    let held = media_slot(&|| false, None).unwrap();
    let started = Instant::now();
    let limit = Duration::from_millis(300);
    let busy = media_slot(&|| false, Some(limit)).unwrap_err();
    assert_eq!(busy, SlotError::Busy);
    assert!(started.elapsed() >= limit);

    let stop = Stop::new();
    let waiter = std::thread::spawn({
        let stop = stop.clone();
        move || media_slot(&|| stop.is_set(), None).map(|_| ())
    });
    std::thread::sleep(Duration::from_millis(300));
    assert!(!waiter.is_finished());
    stop.request();
    let stopped = Instant::now();
    while !waiter.is_finished() {
        assert!(stopped.elapsed() < Duration::from_secs(2), "blind to stop");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(waiter.join().unwrap(), Err(SlotError::Stopped));
    drop(held);
    assert!(media_slot(&|| false, None).is_ok());
}

#[test]
fn concurrent_calls_never_have_two_children_alive() {
    ensure_sandbox_exe();
    let marker = format!("kd-cage-concurrent-{}", std::process::id());
    let barrier = Arc::new(Barrier::new(3));
    let (sender, receiver) = std::sync::mpsc::channel();
    let mut handles = Vec::new();
    for _ in 0..2 {
        let barrier = Arc::clone(&barrier);
        let sender = sender.clone();
        let marker = marker.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let (_dir, input) = write_input(b"");
            let result = run_child(
                Path::new("/usr/bin/python3"),
                &["-c", "import time; time.sleep(3)", marker.as_str()],
                input,
                Duration::from_secs(5),
                65_536,
                Limits::default(),
            );
            sender.send(result).unwrap();
        }));
    }
    drop(sender);
    barrier.wait();
    let mut results = Vec::new();
    let mut max_alive = 0;
    let deadline = Instant::now() + Duration::from_secs(60);
    while results.len() < 2 && Instant::now() < deadline {
        let alive = proc_cmdlines()
            .iter()
            .filter(|args| args.iter().any(|arg| arg == &marker))
            .count();
        max_alive = max_alive.max(alive);
        while let Ok(result) = receiver.try_recv() {
            results.push(result);
        }
        if results.len() < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    for handle in handles {
        handle.join().unwrap();
    }
    while let Ok(result) = receiver.try_recv() {
        results.push(result);
    }
    assert_eq!(results.len(), 2, "children did not finish");
    for result in results {
        assert!(result.is_ok(), "child run failed: {result:?}");
    }
    assert!(max_alive > 0, "no marked child was observed");
    assert!(max_alive <= 1, "two marked children were alive");
}

#[test]
fn proc_cmdlines_splits_arguments_on_nul() {
    let entries = proc_cmdlines();
    assert!(
        entries
            .iter()
            .all(|args| args.iter().all(|arg| !arg.contains('\0')))
    );
    assert!(entries.iter().any(|args| {
        args.first()
            .is_some_and(|arg| arg.contains("media_sandbox"))
    }));
}

#[test]
fn endless_stdout_exceeds_cap() {
    let (_dir, input) = write_input(b"");
    let slot = media_slot(&|| false, None).unwrap();
    let started = Instant::now();
    let result = run_child_in(
        &slot,
        Path::new("/bin/sh"),
        &["-c", "while true; do echo line; done"],
        input,
        Duration::from_secs(10),
        1024,
        Limits::default(),
    );
    assert_eq!(result.err(), Some(ChildError::OutputTooLarge));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn overflow_after_fast_exit_is_reported() {
    let (_dir, input) = write_input(b"");
    let result = run_child(
        Path::new("/usr/bin/python3"),
        &["-c", "print('x' * 5000)"],
        input,
        Duration::from_secs(10),
        1024,
        Limits::default(),
    );
    assert_eq!(result.err(), Some(ChildError::OutputTooLarge));
}

#[test]
fn memory_limit_blocks_large_allocation() {
    let script = "x = bytearray(600 * 1024 * 1024); print(len(x))";
    let (_dir, input) = write_input(b"");
    let tight = run_child(
        Path::new("/usr/bin/python3"),
        &["-c", script],
        input,
        Duration::from_secs(20),
        65_536,
        Limits {
            memory_mb: 256,
            ..Default::default()
        },
    )
    .expect("tight run");
    assert!(!tight.status.success());
    let (_dir, input) = write_input(b"");
    let loose = run_child(
        Path::new("/usr/bin/python3"),
        &["-c", script],
        input,
        Duration::from_secs(20),
        65_536,
        Limits {
            memory_mb: 1024,
            ..Default::default()
        },
    )
    .expect("loose run");
    assert!(loose.status.success());
}

#[test]
fn passwd_read_denied_inside_cage() {
    if !landlock_available() {
        return;
    }
    assert_denied(&run_python(READ_PASSWD, LandlockMode::Auto));
}

#[test]
fn passwd_read_allowed_without_cage() {
    assert_direct_allowed(READ_PASSWD);
}

#[test]
fn parent_environ_denied_inside_cage() {
    if !landlock_available() {
        return;
    }
    assert_denied(&run_python(READ_PARENT_ENVIRON, LandlockMode::Auto));
}

#[test]
fn parent_environ_allowed_without_cage() {
    assert_direct_allowed(READ_PARENT_ENVIRON);
}

#[test]
fn write_outside_out_dir_denied_inside_cage() {
    if !landlock_available() {
        return;
    }
    let out = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("escape.txt");
    let script = format!(
        "try:\n    open({target:?}, \"w\").write(\"x\")\n    print(\"ALLOWED\")\nexcept Exception:\n    print(\"BLOCKED\")\n",
        target = target.display().to_string()
    );
    let (_dir, input) = write_input(b"");
    ensure_sandbox_exe();
    let output = run_caged(
        ChildSpec {
            program: Path::new("/usr/bin/python3"),
            args: vec![OsString::from("-c"), OsString::from(script)],
            input,
            out_dir: Some(out.path()),
            timeout: Duration::from_secs(10),
            max_stdout: 65_536,
            limits: Limits::default(),
        },
        LandlockMode::Auto,
    )
    .expect("run");
    assert_denied(&output);
    assert!(!target.exists());
}

#[test]
fn write_outside_out_dir_allowed_without_cage() {
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("escape.txt");
    let script = format!(
        "try:\n    open({target:?}, \"w\").write(\"x\")\n    print(\"ALLOWED\")\nexcept Exception:\n    print(\"BLOCKED\")\n",
        target = target.display().to_string()
    );
    assert_direct_allowed(&script);
    assert_eq!(std::fs::read(&target).unwrap(), b"x");
}

#[test]
fn execute_other_binary_denied_inside_cage() {
    if !landlock_available() {
        return;
    }
    assert_denied(&run_python(EXEC_OTHER, LandlockMode::Auto));
}

#[test]
fn execute_other_binary_allowed_without_cage() {
    let output = run_direct(EXEC_OTHER);
    assert!(output.status.success(), "direct run failed: {output:?}");
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(text.contains("EXEC"), "expected EXEC, got: {text}");
    assert!(!text.contains("BLOCKED"), "unexpected BLOCKED: {text}");
}

#[test]
fn tcp_connect_denied_inside_cage() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let script = format!(
        "import socket\ntry:\n    socket.create_connection((\"127.0.0.1\", {port}), timeout=5)\n    print(\"ALLOWED\")\nexcept Exception:\n    print(\"BLOCKED\")\n"
    );
    assert_denied(&run_python(&script, LandlockMode::Auto));
}

#[test]
fn tcp_connect_allowed_without_cage() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let script = format!(
        "import socket\ntry:\n    socket.create_connection((\"127.0.0.1\", {port}), timeout=5)\n    print(\"ALLOWED\")\nexcept Exception:\n    print(\"BLOCKED\")\n"
    );
    assert_direct_allowed(&script);
}

#[test]
fn udp_send_denied_inside_cage() {
    let script = r#"import socket
try:
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.sendto(b"x", ("127.0.0.1", 9))
    sock.close()
    print("ALLOWED")
except Exception:
    print("BLOCKED")
"#;
    assert_denied(&run_python(script, LandlockMode::Auto));
}

#[test]
fn udp_send_allowed_without_cage() {
    let script = r#"import socket
try:
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.sendto(b"x", ("127.0.0.1", 9))
    sock.close()
    print("ALLOWED")
except Exception:
    print("BLOCKED")
"#;
    assert_direct_allowed(script);
}

#[test]
fn unix_socket_denied_inside_cage() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let script = format!(
        "import socket\ntry:\n    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n    sock.settimeout(5)\n    sock.connect({path:?})\n    sock.close()\n    print(\"ALLOWED\")\nexcept Exception:\n    print(\"BLOCKED\")\n",
        path = path.display().to_string()
    );
    assert_denied(&run_python(&script, LandlockMode::Auto));
    drop(listener);
}

#[test]
fn unix_socket_allowed_without_cage() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let script = format!(
        "import socket\ntry:\n    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n    sock.settimeout(5)\n    sock.connect({path:?})\n    sock.close()\n    print(\"ALLOWED\")\nexcept Exception:\n    print(\"BLOCKED\")\n",
        path = path.display().to_string()
    );
    assert_direct_allowed(&script);
    drop(listener);
}

#[test]
fn fork_denied_inside_cage() {
    assert_denied(&run_python(FORK, LandlockMode::Auto));
}

#[test]
fn fork_allowed_without_cage() {
    assert_direct_allowed(FORK);
}

#[test]
fn kill_parent_denied_inside_cage() {
    let output = run_python(KILL_PARENT, LandlockMode::Auto);
    assert!(
        output.status.success(),
        "expected caged run to survive the kill attempt: {output:?}"
    );
    assert!(stdout_text(&output).contains("BLOCKED"));
}

#[test]
fn kill_parent_allowed_without_cage() {
    let helper = "import subprocess, sys\nsubprocess.run([sys.executable, \"-c\", sys.argv[1]])\n";
    let output = std::process::Command::new("/usr/bin/python3")
        .arg("-c")
        .arg(helper)
        .arg(KILL_PARENT)
        .output()
        .expect("direct run");
    assert!(
        !output.status.success(),
        "expected control kill to take the parent down: {output:?}"
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("ALLOWED"));
}

#[test]
fn setpgid_denied_inside_cage() {
    assert_denied(&run_python(SETPGID, LandlockMode::Auto));
}

#[test]
fn setpgid_allowed_without_cage() {
    assert_direct_allowed(SETPGID);
}

#[test]
fn no_zombie_children_remain() {
    let (_dir, input) = write_input(b"");
    let output = run_child(
        Path::new("/bin/true"),
        &[],
        input,
        Duration::from_secs(10),
        65_536,
        Limits::default(),
    )
    .expect("run");
    assert!(output.status.success());
    for _ in 0..40 {
        if zombie_children().is_empty() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(zombie_children().is_empty());
}

#[test]
fn output_folder_cannot_be_read_inside_cage() {
    if !landlock_available() {
        return;
    }
    let out = tempfile::tempdir().unwrap();
    let target = out.path().join("out.txt");
    std::fs::write(&target, "x").unwrap();
    let script = format!(
        "try:\n    open({:?}).read()\n    print(\"ALLOWED\")\nexcept Exception:\n    print(\"BLOCKED\")\n",
        target.display().to_string()
    );
    let (_dir, input) = write_input(b"");
    ensure_sandbox_exe();
    let output = run_caged(
        ChildSpec {
            program: Path::new("/usr/bin/python3"),
            args: vec![OsString::from("-c"), OsString::from(script)],
            input,
            out_dir: Some(out.path()),
            timeout: Duration::from_secs(10),
            max_stdout: 65_536,
            limits: Limits::default(),
        },
        LandlockMode::Auto,
    )
    .expect("run");
    assert_denied(&output);
}

#[test]
fn writes_into_out_dir() {
    let (_dir, input) = write_input(b"");
    let out = tempfile::tempdir().unwrap();
    let target = out.path().join("out.txt");
    let script = format!("echo hi > {}", target.display());
    ensure_sandbox_exe();
    let output = run_caged(
        ChildSpec {
            program: Path::new("/bin/sh"),
            args: vec![OsString::from("-c"), OsString::from(script)],
            input,
            out_dir: Some(out.path()),
            timeout: Duration::from_secs(10),
            max_stdout: 65_536,
            limits: Limits::default(),
        },
        LandlockMode::Auto,
    )
    .expect("run");
    assert!(output.status.success());
    assert_eq!(std::fs::read(out.path().join("out.txt")).unwrap(), b"hi\n");
}

fn generate_video(dir: &Path, name: &str, codec: &str) -> PathBuf {
    let path = dir.join(name);
    let output = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=32x32:rate=1",
            "-frames:v",
            "1",
            "-c:v",
            codec,
        ])
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "ffmpeg generate {name}: {output:?}"
    );
    path
}

fn generate_subtitle(
    dir: &Path,
    input_name: &str,
    content: &str,
    output_name: &str,
    codec: &str,
) -> PathBuf {
    let input = dir.join(input_name);
    let output_path = dir.join(output_name);
    std::fs::write(&input, content).unwrap();
    let output = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-i"])
        .arg(&input)
        .args(["-c:s", codec])
        .arg(&output_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "ffmpeg subtitle generate {output_name}: {output:?}"
    );
    output_path
}

fn run_ffprobe(path: &Path) -> ChildOutput {
    let input = File::open(path).unwrap();
    run_mode(
        Path::new("/usr/bin/ffprobe"),
        &[
            "-v",
            "error",
            "-protocol_whitelist",
            "fd",
            "-fd",
            "0",
            "-i",
            "fd:",
            "-show_format",
            "-show_streams",
            "-of",
            "json",
        ],
        input,
        LandlockMode::Off,
    )
    .expect("ffprobe run")
}

fn run_ffmpeg(input_path: &Path, args: &[&str], output_path: &Path) -> ChildOutput {
    let input = File::open(input_path).unwrap();
    let mut owned_args = args.iter().map(OsString::from).collect::<Vec<_>>();
    owned_args.push(output_path.as_os_str().to_owned());
    let out_dir = output_path.parent().unwrap();
    ensure_sandbox_exe();
    run_caged(
        ChildSpec {
            program: Path::new("/usr/bin/ffmpeg"),
            args: owned_args,
            input,
            out_dir: Some(out_dir),
            timeout: Duration::from_secs(20),
            max_stdout: 65_536,
            limits: Limits::default(),
        },
        LandlockMode::Off,
    )
    .expect("ffmpeg run")
}

#[test]
fn chmod_is_refused_inside_cage() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chmod");
    std::fs::write(&path, b"x").unwrap();
    let literal = path_literal(&path);
    let direct = python_attempt(&format!(
        "    import os\n    os.chmod({literal}, 0o644)\n    print(\"ALLOWED\")"
    ));
    assert_direct_allowed(&direct);
    let caged = python_attempt(&format!(
        "    import os\n    os.chmod({literal}, 0o600)\n    print(\"ALLOWED\")"
    ));
    assert_epperm(&run_python(&caged, LandlockMode::Off));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o644
    );
}

#[test]
fn utime_is_refused_inside_cage() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("utime");
    std::fs::write(&path, b"x").unwrap();
    let literal = path_literal(&path);
    let direct = python_attempt(&format!(
        "    import os\n    os.utime({literal}, (1600000000, 1600000000))\n    print(\"ALLOWED\")"
    ));
    assert_direct_allowed(&direct);
    let caged = python_attempt(&format!(
        "    import os\n    os.utime({literal}, (1600000001, 1600000001))\n    print(\"ALLOWED\")"
    ));
    assert_epperm(&run_python(&caged, LandlockMode::Off));
    use std::os::unix::fs::MetadataExt;
    assert_eq!(std::fs::metadata(&path).unwrap().mtime(), 1_600_000_000);
}

#[test]
fn setxattr_is_refused_inside_cage() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("setxattr");
    std::fs::write(&path, b"x").unwrap();
    let literal = path_literal(&path);
    let direct = python_attempt(&format!(
        "    import os\n    os.setxattr({literal}, \"user.kd_cage\", b\"before\")\n    print(\"ALLOWED\")"
    ));
    assert_direct_allowed(&direct);
    let caged = python_attempt(&format!(
        "    import os\n    os.setxattr({literal}, \"user.kd_cage\", b\"after\")\n    print(\"ALLOWED\")"
    ));
    assert_epperm(&run_python(&caged, LandlockMode::Off));
    let verify = python_attempt(&format!(
        "    import os\n    value = os.getxattr({literal}, \"user.kd_cage\")\n    print(\"ALLOWED\" if value == b\"before\" else \"BLOCKED\")"
    ));
    assert_direct_allowed(&verify);
}

#[test]
fn rt_sigqueueinfo_to_parent_is_refused_inside_cage() {
    let script = r#"import ctypes, os, signal
libc = ctypes.CDLL(None, use_errno=True)
libc.sigqueue.restype = ctypes.c_int
result = libc.sigqueue(ctypes.c_int(os.getppid()), ctypes.c_int(signal.SIGWINCH), ctypes.c_void_p(0))
if result == 0:
    print("ALLOWED")
elif result == -1 and ctypes.get_errno() == 1:
    print("EPERM")
else:
    print("BLOCKED", result, ctypes.get_errno())
"#;
    assert_direct_allowed(script);
    assert_epperm(&run_python(script, LandlockMode::Off));
}

#[test]
fn fcntl_setown_is_refused_inside_cage() {
    let script = python_attempt(
        "    import fcntl, os\n    read_fd, write_fd = os.pipe()\n    fcntl.fcntl(read_fd, fcntl.F_SETOWN, os.getppid())\n    os.close(read_fd)\n    os.close(write_fd)\n    print(\"ALLOWED\")",
    );
    assert_direct_allowed(&script);
    assert_epperm(&run_python(&script, LandlockMode::Off));
}

#[test]
fn setpriority_on_parent_is_refused_inside_cage() {
    let direct = python_attempt(
        "    import os\n    parent = os.getppid()\n    current = os.getpriority(os.PRIO_PROCESS, parent)\n    os.setpriority(os.PRIO_PROCESS, parent, current)\n    print(\"ALLOWED\")",
    );
    assert_direct_allowed(&direct);
    let caged = python_attempt(
        "    import os\n    os.setpriority(os.PRIO_PROCESS, os.getppid(), 19)\n    print(\"ALLOWED\")",
    );
    assert_epperm(&run_python(&caged, LandlockMode::Off));
}

#[test]
fn prlimit_on_parent_is_refused_inside_cage() {
    let script = python_attempt(
        "    import os, resource\n    resource.prlimit(os.getppid(), resource.RLIMIT_NOFILE)\n    print(\"ALLOWED\")",
    );
    assert_direct_allowed(&script);
    assert_epperm(&run_python(&script, LandlockMode::Off));
}

#[test]
fn prlimit_on_self_works_inside_cage() {
    let script = python_attempt(
        "    import os, resource\n    resource.prlimit(0, resource.RLIMIT_NOFILE)\n    resource.prlimit(os.getpid(), resource.RLIMIT_NOFILE)\n    print(\"ALLOWED\")",
    );
    assert_direct_allowed(&script);
    let output = run_python(&script, LandlockMode::Off);
    assert!(output.status.success(), "expected caged run: {output:?}");
    let text = stdout_text(&output);
    assert!(text.contains("ALLOWED"), "expected ALLOWED, got: {text}");
    assert!(!text.contains("EPERM"), "unexpected EPERM: {text}");
    assert!(!text.contains("BLOCKED"), "unexpected BLOCKED: {text}");
}

#[test]
fn a_caged_program_has_a_small_stack() {
    let script = "import resource; print(resource.getrlimit(resource.RLIMIT_STACK))";
    let output = run_python(script, LandlockMode::Off);
    assert_eq!(
        stdout_text(&output).trim(),
        "(1048576, 1048576)",
        "{output:?}"
    );
}

#[test]
fn prlimit_that_sets_a_limit_is_refused_inside_cage() {
    for target in ["0", "os.getpid()"] {
        let script = python_attempt(&format!(
            "    import os, resource\n    limit = resource.getrlimit(resource.RLIMIT_NOFILE)\n    resource.prlimit({target}, resource.RLIMIT_NOFILE, limit)\n    print(\"ALLOWED\")"
        ));
        assert_direct_allowed(&script);
        assert_epperm(&run_python(&script, LandlockMode::Off));
    }
}

#[test]
fn opening_for_writing_is_refused_without_out_dir() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("existing");
    let literal = path_literal(&path);
    let created = path_literal(&dir.path().join("created"));
    for (target, flags) in [
        (&literal, "os.O_WRONLY"),
        (&literal, "os.O_RDWR"),
        (&created, "os.O_RDONLY | os.O_CREAT"),
        (&literal, "os.O_RDONLY | os.O_TRUNC"),
    ] {
        let script = python_attempt(&format!(
            "    import os\n    os.close(os.open({target}, {flags}))\n    print(\"ALLOWED\")"
        ));
        std::fs::write(&path, b"x").unwrap();
        assert_direct_allowed(&script);
        let _ = std::fs::remove_file(dir.path().join("created"));
        std::fs::write(&path, b"x").unwrap();
        assert_epperm(&run_python(&script, LandlockMode::Off));
        assert_eq!(std::fs::read(&path).unwrap(), b"x", "{flags}");
        assert!(!dir.path().join("created").exists(), "{flags}");
    }
}

fn raw_syscall(number: i64, arguments: &str) -> String {
    format!(
        "import ctypes, mmap, os\nlibc = ctypes.CDLL(None, use_errno=True)\nlibc.syscall.restype = ctypes.c_long\nresult = libc.syscall(ctypes.c_long({number}), {arguments})\nprint(\"OK\" if result >= 0 else ctypes.get_errno(), flush=True)\nos._exit(0)\n"
    )
}

fn assert_raw_syscall(number: i64, arguments: &str, direct: &str, caged: &str) {
    let script = raw_syscall(number, arguments);
    let output = run_direct(&script);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        direct,
        "direct {arguments}: {output:?}"
    );
    let output = run_python(&script, LandlockMode::Off);
    assert_eq!(
        stdout_text(&output).trim(),
        caged,
        "caged {arguments}: {output:?}"
    );
}

#[cfg(target_arch = "x86_64")]
#[test]
fn old_open_call_cannot_write_without_out_dir() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("existing");
    std::fs::write(&path, b"x").unwrap();
    let literal = path_literal(&path);
    for (flags, caged) in [
        (libc::O_RDONLY, "OK"),
        (libc::O_WRONLY, "1"),
        (libc::O_RDWR, "1"),
        (libc::O_CREAT, "1"),
        (libc::O_TRUNC, "1"),
    ] {
        assert_raw_syscall(
            libc::SYS_open,
            &format!("{literal}.encode(), ctypes.c_long({flags}), ctypes.c_long(0o600)"),
            "OK",
            caged,
        );
    }
}

#[test]
fn openat2_is_refused_inside_cage() {
    assert_raw_syscall(
        libc::SYS_openat2,
        "ctypes.c_long(-100), b\"/\", ctypes.byref((ctypes.c_uint64 * 3)()), ctypes.c_long(24)",
        "OK",
        "1",
    );
}

fn seccomp_filters(status: &[u8]) -> u32 {
    String::from_utf8_lossy(status)
        .lines()
        .find_map(|line| line.strip_prefix("Seccomp_filters:"))
        .and_then(|count| count.trim().parse().ok())
        .unwrap()
}

#[test]
fn clone3_is_reported_as_missing_inside_cage() {
    let script = raw_syscall(libc::SYS_clone3, "ctypes.c_long(0), ctypes.c_long(0)");
    let direct = run_direct(&script);
    let direct = String::from_utf8_lossy(&direct.stdout).trim().to_owned();
    assert!(["22", "38"].contains(&direct.as_str()), "direct: {direct}");
    let caged = run_python(&script, LandlockMode::Off);
    assert_eq!(stdout_text(&caged).trim(), "38", "{caged:?}");

    let own = seccomp_filters(&std::fs::read("/proc/self/status").unwrap());
    let (_dir, input) = write_input(b"");
    let caged = run_mode(
        Path::new("/bin/cat"),
        &["/proc/self/status"],
        input,
        LandlockMode::Off,
    )
    .expect("run");
    assert_eq!(seccomp_filters(&caged.stdout), own + 2);
}

#[test]
fn new_executable_memory_is_refused_inside_cage() {
    let anonymous = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
    let read_exec = libc::PROT_READ | libc::PROT_EXEC;
    let all = read_exec | libc::PROT_WRITE;
    let file = "os.open(\"/usr/bin/python3\", os.O_RDONLY)";
    for (protection, flags, descriptor, caged) in [
        (libc::PROT_READ | libc::PROT_WRITE, anonymous, "-1", "OK"),
        (read_exec, anonymous, "-1", "1"),
        (all, anonymous, "-1", "1"),
        (read_exec, libc::MAP_PRIVATE, file, "OK"),
        (all, libc::MAP_PRIVATE, file, "1"),
    ] {
        assert_raw_syscall(
            libc::SYS_mmap,
            &format!(
                "ctypes.c_long(0), ctypes.c_long(4096), ctypes.c_long({protection}), ctypes.c_long({flags}), ctypes.c_long({descriptor}), ctypes.c_long(0)"
            ),
            "OK",
            caged,
        );
    }
    for (protection, caged) in [(libc::PROT_READ, "OK"), (read_exec, "1")] {
        assert_raw_syscall(
            libc::SYS_mprotect,
            &format!(
                "ctypes.c_void_p(ctypes.addressof(ctypes.c_char.from_buffer(memory := mmap.mmap(-1, 4096)))), ctypes.c_long(4096), ctypes.c_long({protection})"
            ),
            "OK",
            caged,
        );
    }
}

#[test]
fn restart_syscall_is_allowed_inside_cage() {
    assert_raw_syscall(libc::SYS_restart_syscall, "ctypes.c_long(0)", "4", "4");
}

#[test]
fn threads_work_inside_cage() {
    let script = python_attempt(
        "    import threading\n    result = []\n    def worker():\n        result.append(1)\n    thread = threading.Thread(target=worker)\n    thread.start()\n    thread.join()\n    print(\"ALLOWED\" if result == [1] else \"BLOCKED\")",
    );
    assert_direct_allowed(&script);
    let output = run_python(&script, LandlockMode::Off);
    assert!(output.status.success(), "expected caged run: {output:?}");
    let text = stdout_text(&output);
    assert!(text.contains("ALLOWED"), "expected ALLOWED, got: {text}");
    assert!(!text.contains("BLOCKED"), "unexpected BLOCKED: {text}");
}

#[cfg(target_arch = "x86_64")]
#[test]
fn x32_syscall_is_refused_inside_cage() {
    let number = 0x4000_0000_i64 + libc::SYS_getpid;
    let script = format!(
        r#"import ctypes
libc = ctypes.CDLL(None, use_errno=True)
libc.syscall.restype = ctypes.c_long
result = libc.syscall(ctypes.c_long({number}))
error = ctypes.get_errno()
if result >= 0:
    print("ALLOWED")
elif error == 1:
    print("EPERM")
elif error == 38:
    print("ENOSYS")
else:
    print("BLOCKED")
"#,
        number = number
    );
    let direct = run_direct(&script);
    assert!(direct.status.success(), "direct run failed: {direct:?}");
    let text = String::from_utf8_lossy(&direct.stdout);
    assert!(
        text.contains("ALLOWED") || text.contains("ENOSYS"),
        "unexpected direct result: {text}"
    );
    assert!(!text.contains("EPERM"), "direct EPERM: {text}");
    assert_epperm(&run_python(&script, LandlockMode::Off));
}

#[test]
fn ffprobe_reads_supported_formats_inside_cage() {
    let dir = tempfile::tempdir().unwrap();
    for (name, codec) in [
        ("sample.mkv", "mpeg4"),
        ("sample.mp4", "mpeg4"),
        ("sample.avi", "mpeg4"),
        ("sample.ts", "mpeg2video"),
    ] {
        let path = generate_video(dir.path(), name, codec);
        let output = run_ffprobe(&path);
        assert!(output.status.success(), "ffprobe {name}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("\"streams\""),
            "ffprobe {name} returned no streams"
        );
    }
    let broken = dir.path().join("broken.bin");
    std::fs::write(&broken, b"not a media file").unwrap();
    let output = run_ffprobe(&broken);
    assert!(!output.status.success(), "broken input unexpectedly probed");
    assert!(
        output.stderr_tail.contains("Invalid data"),
        "unexpected broken-input error: {output:?}"
    );
}

#[test]
fn ffmpeg_writes_subtitle_formats_inside_cage() {
    let dir = tempfile::tempdir().unwrap();
    let srt = "1\n00:00:00,000 --> 00:00:01,000\nKD-CAGE\n";
    let ass = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,KD-CAGE\n";
    let webvtt = "WEBVTT\n\n00:00.000 --> 00:01.000\nKD-CAGE\n";
    let cases = [
        (
            generate_subtitle(dir.path(), "in-srt.srt", srt, "srt.mkv", "copy"),
            "srt",
            "srt",
        ),
        (
            generate_subtitle(dir.path(), "in-ass.ass", ass, "ass.mkv", "copy"),
            "copy",
            "ass",
        ),
        (
            generate_subtitle(dir.path(), "in-vtt.vtt", webvtt, "vtt.mkv", "copy"),
            "copy",
            "vtt",
        ),
        (
            generate_subtitle(dir.path(), "in-mp4.srt", srt, "mp4.mp4", "mov_text"),
            "srt",
            "srt",
        ),
    ];
    for (index, (input, codec, extension)) in cases.into_iter().enumerate() {
        let output_path = dir.path().join(format!("out-{index}.{extension}"));
        let output = run_ffmpeg(
            &input,
            &[
                "-y",
                "-nostdin",
                "-hide_banner",
                "-v",
                "error",
                "-protocol_whitelist",
                "fd,file",
                "-fd",
                "0",
                "-i",
                "fd:",
                "-map",
                "0:s:0",
                "-c:s",
                codec,
            ],
            &output_path,
        );
        assert!(output.status.success(), "ffmpeg {input:?}: {output:?}");
        let converted = std::fs::read_to_string(&output_path).unwrap();
        assert!(
            converted.contains("KD-CAGE"),
            "{output_path:?}: {converted}"
        );
    }
    let broken = dir.path().join("broken.bin");
    std::fs::write(&broken, b"not a media file").unwrap();
    let output_path = dir.path().join("broken.srt");
    let output = run_ffmpeg(
        &broken,
        &[
            "-y",
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-protocol_whitelist",
            "fd,file",
            "-fd",
            "0",
            "-i",
            "fd:",
            "-map",
            "0:s:0",
            "-c:s",
            "srt",
        ],
        &output_path,
    );
    assert!(
        !output.status.success(),
        "broken input unexpectedly converted"
    );
    assert!(
        output.stderr_tail.contains("Invalid data"),
        "unexpected broken-input error: {output:?}"
    );
}

#[test]
fn landlock_require_matches_kernel_support() {
    let (_dir, input) = write_input(b"");
    let output = run_mode(Path::new("/bin/true"), &[], input, LandlockMode::Require).expect("run");
    if landlock_require_available() {
        assert!(output.status.success());
    } else {
        assert!(!output.status.success());
    }
}
