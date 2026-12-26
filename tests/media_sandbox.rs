#![allow(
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
use std::sync::Once;
use std::time::{Duration, Instant};

use kino_donor::config::LandlockMode;
use kino_donor::media::sandbox::{
    ChildError, ChildOutput, ChildSpec, Limits, hide_from_children, landlock_abi, run,
    run_with_landlock, set_test_sandbox_exe,
};

static SANDBOX_EXE_INIT: Once = Once::new();

fn ensure_sandbox_exe() {
    SANDBOX_EXE_INIT.call_once(|| {
        let path = std::env::var("CARGO_BIN_EXE_kino-donor")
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
            });
        set_test_sandbox_exe(path);
    });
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
    ensure_sandbox_exe();
    run(ChildSpec {
        program,
        args: args.iter().map(OsString::from).collect(),
        input,
        out_dir: None,
        timeout,
        max_stdout,
        limits,
    })
}

fn run_mode(
    program: &Path,
    args: &[&str],
    input: File,
    mode: LandlockMode,
) -> Result<ChildOutput, ChildError> {
    ensure_sandbox_exe();
    run_with_landlock(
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
        output.status_ok,
        "expected caged run to complete: {output:?}"
    );
    let text = stdout_text(output);
    assert!(text.contains("BLOCKED"), "expected BLOCKED, got: {text}");
    assert!(
        !text.contains("ALLOWED"),
        "expected no ALLOWED, got: {text}"
    );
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
        let mut fields = stat[close + 1..].split_whitespace();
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

const READ_SELF_ENVIRON: &str = r#"try:
    open("/proc/self/environ").close()
    print("ALLOWED")
except Exception:
    print("BLOCKED")
"#;

const EXEC_OTHER: &str = r#"import subprocess
try:
    result = subprocess.run(["/bin/true"], timeout=5)
    print("ALLOWED" if result.returncode == 0 else "BLOCKED")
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

const SETSID: &str = r#"import os
try:
    os.setsid()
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
    assert!(output.status_ok);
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
    assert!(!output.status_ok);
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
    assert!(!output.status_ok);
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
    assert!(output.status_ok);
    assert_eq!(output.stdout, b"unset\n");
}

#[test]
fn deadline_kills_long_running_child() {
    let (_dir, input) = write_input(b"");
    let started = Instant::now();
    let result = run_child(
        Path::new("/usr/bin/python3"),
        &["-c", "import time; time.sleep(601)"],
        input,
        Duration::from_secs(1),
        65_536,
        Limits::default(),
    );
    assert_eq!(result.err(), Some(ChildError::Timeout));
    assert!(started.elapsed() < Duration::from_secs(5));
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
    let started = Instant::now();
    let result = run_child(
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
    assert!(!tight.status_ok);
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
    assert!(loose.status_ok);
}

#[test]
fn passwd_read_denied_inside_cage() {
    if landlock_abi().is_none() {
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
    if landlock_abi().is_none() {
        return;
    }
    assert_denied(&run_python(READ_PARENT_ENVIRON, LandlockMode::Auto));
}

#[test]
fn self_environ_allowed_without_cage() {
    assert_direct_allowed(READ_SELF_ENVIRON);
}

#[test]
fn write_outside_out_dir_denied_inside_cage() {
    if landlock_abi().is_none() {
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
    let output = run_with_landlock(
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
    if landlock_abi().is_none() {
        return;
    }
    assert_denied(&run_python(EXEC_OTHER, LandlockMode::Auto));
}

#[test]
fn execute_other_binary_allowed_without_cage() {
    assert_direct_allowed(EXEC_OTHER);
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
        output.status_ok,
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
fn setsid_denied_inside_cage() {
    assert_denied(&run_python(SETSID, LandlockMode::Auto));
}

#[test]
fn setsid_allowed_without_cage() {
    assert_direct_allowed(SETSID);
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
    assert!(output.status_ok);
    for _ in 0..40 {
        if zombie_children().is_empty() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(zombie_children().is_empty());
}

#[test]
fn writes_into_out_dir() {
    let (_dir, input) = write_input(b"");
    let out = tempfile::tempdir().unwrap();
    let target = out.path().join("out.txt");
    let script = format!("echo hi > {}", target.display());
    ensure_sandbox_exe();
    let output = run(ChildSpec {
        program: Path::new("/bin/sh"),
        args: vec![OsString::from("-c"), OsString::from(script)],
        input,
        out_dir: Some(out.path()),
        timeout: Duration::from_secs(10),
        max_stdout: 65_536,
        limits: Limits::default(),
    })
    .expect("run");
    assert!(output.status_ok);
    assert_eq!(std::fs::read(out.path().join("out.txt")).unwrap(), b"hi\n");
}

#[test]
fn hide_from_children_blocks_parent_environ_for_children() {
    hide_from_children();
    let output = run_python(READ_PARENT_ENVIRON, LandlockMode::Off);
    assert!(output.status_ok);
    assert_denied(&output);
}

#[test]
fn landlock_require_matches_kernel_support() {
    let (_dir, input) = write_input(b"");
    let output = run_mode(Path::new("/bin/true"), &[], input, LandlockMode::Require).expect("run");
    if landlock_abi().is_some() {
        assert!(output.status_ok);
    } else {
        assert!(!output.status_ok);
    }
}
