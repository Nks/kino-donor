#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output};

use kino_donor::landlock::{Enforced, LandlockMode, Policy, enforce};
use tempfile::tempdir;

const CHILD_ENV: &str = "KINO_DONOR_LANDLOCK_CHILD";
const READ_DIR_ENV: &str = "KINO_DONOR_LANDLOCK_READ_DIR";
const WRITE_DIR_ENV: &str = "KINO_DONOR_LANDLOCK_WRITE_DIR";
const EXECUTE_DIR_ENV: &str = "KINO_DONOR_LANDLOCK_EXECUTE_DIR";
const ALLOWED_FILE_ENV: &str = "KINO_DONOR_LANDLOCK_ALLOWED_FILE";
const FORBIDDEN_FILE_ENV: &str = "KINO_DONOR_LANDLOCK_FORBIDDEN_FILE";
const MISSING_PATH_ENV: &str = "KINO_DONOR_LANDLOCK_MISSING_PATH";
const LISTED_PORT_ENV: &str = "KINO_DONOR_LANDLOCK_LISTED_PORT";
const UNLISTED_PORT_ENV: &str = "KINO_DONOR_LANDLOCK_UNLISTED_PORT";

fn run_child(case: &str, vars: &[(&str, String)]) -> Output {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args([
        "--exact",
        "child",
        "--nocapture",
        "--test-threads=1",
        "--ignored",
    ]);
    command.env(CHILD_ENV, case);
    for (name, value) in vars {
        command.env(name, value);
    }
    command.output().unwrap()
}

fn assert_child(output: &Output) {
    assert!(
        output.status.success(),
        "child failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("landlock-ok:") || stdout.contains("landlock-skip:"),
        "no landlock marker in child output: {stdout}"
    );
    println!("{stdout}");
}

fn path_var(name: &str) -> PathBuf {
    PathBuf::from(std::env::var(name).unwrap())
}

fn port_var(name: &str) -> u16 {
    std::env::var(name).unwrap().parse().unwrap()
}

fn listener() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

#[test]
fn landlock_outside_file_cannot_be_opened() {
    let directory = tempdir().unwrap();
    let allowed_dir = directory.path().join("allowed");
    fs::create_dir_all(&allowed_dir).unwrap();
    fs::write(allowed_dir.join("allowed.txt"), b"allowed").unwrap();
    let forbidden = directory.path().join("forbidden.txt");
    fs::write(&forbidden, b"forbidden").unwrap();
    let output = run_child(
        "outside",
        &[
            (READ_DIR_ENV, allowed_dir.to_string_lossy().into_owned()),
            (
                ALLOWED_FILE_ENV,
                allowed_dir
                    .join("allowed.txt")
                    .to_string_lossy()
                    .into_owned(),
            ),
            (FORBIDDEN_FILE_ENV, forbidden.to_string_lossy().into_owned()),
        ],
    );
    assert_child(&output);
}

#[test]
fn landlock_read_path_cannot_be_written() {
    let directory = tempdir().unwrap();
    let read_dir = directory.path().join("read");
    fs::create_dir_all(&read_dir).unwrap();
    fs::write(read_dir.join("existing.txt"), b"existing").unwrap();
    let output = run_child(
        "read_only",
        &[(READ_DIR_ENV, read_dir.to_string_lossy().into_owned())],
    );
    assert_child(&output);
}

#[test]
fn landlock_write_path_can_be_written() {
    let directory = tempdir().unwrap();
    let write_dir = directory.path().join("write");
    fs::create_dir_all(&write_dir).unwrap();
    let output = run_child(
        "write_ok",
        &[(WRITE_DIR_ENV, write_dir.to_string_lossy().into_owned())],
    );
    assert_child(&output);
}

#[test]
fn landlock_non_listed_program_cannot_be_executed() {
    let directory = tempdir().unwrap();
    let execute_dir = directory.path().join("execute");
    fs::create_dir_all(&execute_dir).unwrap();
    let output = run_child(
        "exec_denied",
        &[(EXECUTE_DIR_ENV, execute_dir.to_string_lossy().into_owned())],
    );
    assert_child(&output);
}

#[test]
fn landlock_connect_listed_and_unlisted_ports() {
    let (listed_listener, listed_port) = listener();
    let (unlisted_listener, unlisted_port) = listener();
    let output = run_child(
        "connect",
        &[
            (LISTED_PORT_ENV, listed_port.to_string()),
            (UNLISTED_PORT_ENV, unlisted_port.to_string()),
        ],
    );
    drop(listed_listener);
    drop(unlisted_listener);
    assert_child(&output);
}

#[test]
fn landlock_bind_is_refused() {
    let (listed_listener, listed_port) = listener();
    let output = run_child("bind", &[(LISTED_PORT_ENV, listed_port.to_string())]);
    drop(listed_listener);
    assert_child(&output);
}

#[test]
fn landlock_missing_path_is_skipped() {
    let directory = tempdir().unwrap();
    let allowed_dir = directory.path().join("allowed");
    fs::create_dir_all(&allowed_dir).unwrap();
    fs::write(allowed_dir.join("allowed.txt"), b"allowed").unwrap();
    let missing = directory.path().join("missing");
    let output = run_child(
        "skipped",
        &[
            (READ_DIR_ENV, allowed_dir.to_string_lossy().into_owned()),
            (
                ALLOWED_FILE_ENV,
                allowed_dir
                    .join("allowed.txt")
                    .to_string_lossy()
                    .into_owned(),
            ),
            (MISSING_PATH_ENV, missing.to_string_lossy().into_owned()),
        ],
    );
    assert_child(&output);
}

#[test]
fn landlock_require_enforces_files_and_tcp() {
    let directory = tempdir().unwrap();
    let allowed_dir = directory.path().join("allowed");
    fs::create_dir_all(&allowed_dir).unwrap();
    fs::write(allowed_dir.join("allowed.txt"), b"allowed").unwrap();
    let (listed_listener, listed_port) = listener();
    let output = run_child(
        "require",
        &[
            (READ_DIR_ENV, allowed_dir.to_string_lossy().into_owned()),
            (
                ALLOWED_FILE_ENV,
                allowed_dir
                    .join("allowed.txt")
                    .to_string_lossy()
                    .into_owned(),
            ),
            (LISTED_PORT_ENV, listed_port.to_string()),
        ],
    );
    drop(listed_listener);
    assert_child(&output);
}

#[test]
fn landlock_auto_never_fails() {
    let directory = tempdir().unwrap();
    let allowed_dir = directory.path().join("allowed");
    fs::create_dir_all(&allowed_dir).unwrap();
    fs::write(allowed_dir.join("allowed.txt"), b"allowed").unwrap();
    let output = run_child(
        "auto",
        &[(READ_DIR_ENV, allowed_dir.to_string_lossy().into_owned())],
    );
    assert_child(&output);
}

#[test]
fn landlock_off_does_nothing() {
    let policy = Policy {
        read: vec![PathBuf::from("/nonexistent")],
        ..Policy::default()
    };
    let enforced: Enforced = enforce(&policy, LandlockMode::Off).unwrap();
    assert!(enforced.disabled);
    assert!(!enforced.files_enforced);
    assert_eq!(format!("{enforced}"), "landlock: disabled (off)");
}

#[test]
#[ignore = "landlock child case; run by parent tests"]
fn child() {
    let Ok(case) = std::env::var(CHILD_ENV) else {
        return;
    };
    match case.as_str() {
        "outside" => child_outside(),
        "read_only" => child_read_only(),
        "write_ok" => child_write_ok(),
        "exec_denied" => child_exec_denied(),
        "connect" => child_connect(),
        "bind" => child_bind(),
        "skipped" => child_skipped(),
        "require" => child_require(),
        "auto" => child_auto(),
        _ => panic!("unknown landlock child case: {case}"),
    }
}

fn child_outside() {
    let read_dir = path_var(READ_DIR_ENV);
    let allowed = path_var(ALLOWED_FILE_ENV);
    let forbidden = path_var(FORBIDDEN_FILE_ENV);
    let enforced = enforce(
        &Policy {
            read: vec![read_dir],
            ..Policy::default()
        },
        LandlockMode::Auto,
    )
    .unwrap();
    if !enforced.files_enforced {
        println!("landlock-skip: outside {enforced}");
        return;
    }
    assert_eq!(fs::read(&allowed).unwrap(), b"allowed");
    assert!(fs::read(&forbidden).is_err());
    println!("landlock-ok: outside {enforced}");
}

fn child_read_only() {
    let read_dir = path_var(READ_DIR_ENV);
    let enforced = enforce(
        &Policy {
            read: vec![read_dir.clone()],
            ..Policy::default()
        },
        LandlockMode::Auto,
    )
    .unwrap();
    if !enforced.files_enforced {
        println!("landlock-skip: read_only {enforced}");
        return;
    }
    assert!(fs::write(read_dir.join("probe.txt"), b"probe").is_err());
    assert!(
        fs::OpenOptions::new()
            .write(true)
            .open(read_dir.join("existing.txt"))
            .is_err()
    );
    println!("landlock-ok: read_only {enforced}");
}

fn child_write_ok() {
    let write_dir = path_var(WRITE_DIR_ENV);
    let enforced = enforce(
        &Policy {
            write: vec![write_dir.clone()],
            ..Policy::default()
        },
        LandlockMode::Auto,
    )
    .unwrap();
    if !enforced.files_enforced {
        println!("landlock-skip: write_ok {enforced}");
        return;
    }
    let created = write_dir.join("created.txt");
    fs::write(&created, b"created").unwrap();
    assert_eq!(fs::read(&created).unwrap(), b"created");
    let renamed = write_dir.join("renamed.txt");
    fs::rename(&created, &renamed).unwrap();
    assert_eq!(fs::read(&renamed).unwrap(), b"created");
    fs::remove_file(&renamed).unwrap();
    println!("landlock-ok: write_ok {enforced}");
}

fn child_exec_denied() {
    let execute_dir = path_var(EXECUTE_DIR_ENV);
    let enforced = enforce(
        &Policy {
            execute: vec![execute_dir],
            ..Policy::default()
        },
        LandlockMode::Auto,
    )
    .unwrap();
    if !enforced.files_enforced {
        println!("landlock-skip: exec_denied {enforced}");
        return;
    }
    let status = Command::new("/bin/sh").arg("-c").arg("exit 0").status();
    assert!(status.is_err(), "non-listed program executed");
    println!("landlock-ok: exec_denied {enforced}");
}

fn child_connect() {
    let listed = port_var(LISTED_PORT_ENV);
    let unlisted = port_var(UNLISTED_PORT_ENV);
    let enforced = enforce(
        &Policy {
            connect_ports: vec![listed],
            ..Policy::default()
        },
        LandlockMode::Auto,
    )
    .unwrap();
    if !enforced.network_enforced {
        println!("landlock-skip: connect {enforced}");
        return;
    }
    assert!(TcpStream::connect(("127.0.0.1", listed)).is_ok());
    assert!(TcpStream::connect(("127.0.0.1", unlisted)).is_err());
    println!("landlock-ok: connect {enforced}");
}

fn child_bind() {
    let listed = port_var(LISTED_PORT_ENV);
    let enforced = enforce(
        &Policy {
            connect_ports: vec![listed],
            ..Policy::default()
        },
        LandlockMode::Auto,
    )
    .unwrap();
    if !enforced.network_enforced {
        println!("landlock-skip: bind {enforced}");
        return;
    }
    assert!(TcpListener::bind(("127.0.0.1", 0)).is_err());
    println!("landlock-ok: bind {enforced}");
}

fn child_skipped() {
    let read_dir = path_var(READ_DIR_ENV);
    let allowed = path_var(ALLOWED_FILE_ENV);
    let missing = path_var(MISSING_PATH_ENV);
    let enforced = enforce(
        &Policy {
            read: vec![read_dir, missing.clone()],
            ..Policy::default()
        },
        LandlockMode::Auto,
    )
    .unwrap();
    if !enforced.files_enforced {
        println!("landlock-skip: skipped {enforced}");
        return;
    }
    assert!(enforced.skipped.contains(&missing));
    assert!(fs::read(&allowed).is_ok());
    println!("landlock-ok: skipped {enforced}");
}

fn child_require() {
    let read_dir = path_var(READ_DIR_ENV);
    let listed = port_var(LISTED_PORT_ENV);
    let policy = Policy {
        read: vec![read_dir],
        connect_ports: vec![listed],
        ..Policy::default()
    };
    match enforce(&policy, LandlockMode::Require) {
        Ok(enforced) => {
            assert!(enforced.files_enforced);
            assert!(enforced.network_enforced);
            println!("landlock-ok: require {enforced}");
        }
        Err(error) => println!("landlock-skip: require {error}"),
    }
}

fn child_auto() {
    let read_dir = path_var(READ_DIR_ENV);
    let enforced = enforce(
        &Policy {
            read: vec![read_dir],
            ..Policy::default()
        },
        LandlockMode::Auto,
    )
    .unwrap();
    if !enforced.files_enforced {
        println!("landlock-skip: auto {enforced}");
        return;
    }
    println!("landlock-ok: auto {enforced}");
}
