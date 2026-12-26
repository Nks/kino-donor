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
use std::path::Path;
use std::time::{Duration, Instant};

use kino_donor::media::sandbox::{ChildError, ChildOutput, ChildSpec, Limits, run};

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

fn proc_cmdlines() -> Vec<String> {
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
        if let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) {
            out.push(String::from_utf8_lossy(&cmdline).into_owned());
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
fn deadline_kills_child_and_its_child() {
    let (_dir, input) = write_input(b"");
    let started = Instant::now();
    let result = run_child(
        Path::new("/bin/sh"),
        &["-c", "sleep 601 & exec sleep 601"],
        input,
        Duration::from_secs(1),
        65_536,
        Limits::default(),
    );
    assert_eq!(result.err(), Some(ChildError::Timeout));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(
        proc_cmdlines()
            .iter()
            .all(|line| !line.contains("sleep 601")),
        "leftover sleep 601 process"
    );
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
fn landlock_blocks_passwd_read_when_available() {
    let (_dir, input) = write_input(b"");
    let output = run_child(
        Path::new("/bin/sh"),
        &["-c", "cat /etc/passwd"],
        input,
        Duration::from_secs(10),
        65_536,
        Limits::default(),
    )
    .expect("run");
    if output.status_ok {
        eprintln!("landlock unavailable: /etc/passwd readable");
        return;
    }
    assert!(output.stdout.is_empty());
}

#[test]
fn landlock_blocks_tcp_connect_when_available() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let script = format!(
        "import socket; socket.create_connection((\"127.0.0.1\", {port}), timeout=5); print(\"connected\")"
    );
    let (_dir, input) = write_input(b"");
    let output = run_child(
        Path::new("/usr/bin/python3"),
        &["-c", script.as_str()],
        input,
        Duration::from_secs(10),
        65_536,
        Limits::default(),
    )
    .expect("run");
    if output.status_ok {
        eprintln!("landlock unavailable: tcp connect succeeded");
        return;
    }
    assert!(!String::from_utf8_lossy(&output.stdout).contains("connected"));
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
