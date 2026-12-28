#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::fs;
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{SocketAddr as UnixSocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use kino_donor::landlock::{Enforced, LandlockMode, Policy, enforce, enforce_with_output};
use tempfile::tempdir;

const CHILD_ENV: &str = "KINO_DONOR_LANDLOCK_CHILD";
const READ_DIR_ENV: &str = "KINO_DONOR_LANDLOCK_READ_DIR";
const WRITE_DIR_ENV: &str = "KINO_DONOR_LANDLOCK_WRITE_DIR";
const EXECUTE_DIR_ENV: &str = "KINO_DONOR_LANDLOCK_EXECUTE_DIR";
const ALLOWED_FILE_ENV: &str = "KINO_DONOR_LANDLOCK_ALLOWED_FILE";
const FORBIDDEN_FILE_ENV: &str = "KINO_DONOR_LANDLOCK_FORBIDDEN_FILE";
const MISSING_PATH_ENV: &str = "KINO_DONOR_LANDLOCK_MISSING_PATH";
const MISSING_WRITE_PATH_ENV: &str = "KINO_DONOR_LANDLOCK_MISSING_WRITE_PATH";
const MISSING_EXECUTE_PATH_ENV: &str = "KINO_DONOR_LANDLOCK_MISSING_EXECUTE_PATH";
const FIFO_PATH_ENV: &str = "KINO_DONOR_LANDLOCK_FIFO_PATH";
const LISTED_PORT_ENV: &str = "KINO_DONOR_LANDLOCK_LISTED_PORT";
const UNLISTED_PORT_ENV: &str = "KINO_DONOR_LANDLOCK_UNLISTED_PORT";
const ABSTRACT_SOCKET_ENV: &str = "KINO_DONOR_LANDLOCK_ABSTRACT_SOCKET";

#[derive(Clone, Copy)]
struct KernelExpectation {
    abi: u32,
    files: bool,
    network: bool,
    scope: bool,
}

static KERNEL_EXPECTATION: OnceLock<KernelExpectation> = OnceLock::new();

fn kernel_expectation() -> KernelExpectation {
    if let Some(expected) = KERNEL_EXPECTATION.get() {
        return *expected;
    }
    let release = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap();
    let mut parts = release.split(['.', '-']);
    let major = parts.next().unwrap().parse::<u32>().unwrap();
    let minor = parts.next().unwrap().parse::<u32>().unwrap();
    let at_least = |required_major, required_minor| {
        major > required_major || (major == required_major && minor >= required_minor)
    };
    let abi = if at_least(7, 2) {
        10
    } else if at_least(7, 1) {
        9
    } else if at_least(7, 0) {
        8
    } else if at_least(6, 15) {
        7
    } else if at_least(6, 12) {
        6
    } else if at_least(6, 10) {
        5
    } else if at_least(6, 7) {
        4
    } else if at_least(6, 2) {
        3
    } else if at_least(5, 19) {
        2
    } else if at_least(5, 13) {
        1
    } else {
        0
    };
    KernelExpectation {
        abi,
        files: abi > 0,
        network: abi >= 4,
        scope: abi >= 6,
    }
}

fn assert_flags(enforced: &Enforced, expected: KernelExpectation) {
    assert_eq!(
        enforced.abi,
        (expected.abi > 0).then_some(expected.abi),
        "{enforced}"
    );
    assert_eq!(enforced.files_enforced, expected.files, "{enforced}");
    assert_eq!(enforced.network_enforced, expected.network, "{enforced}");
    assert_eq!(enforced.scope_enforced, expected.scope, "{enforced}");
}

fn skip_requested() -> bool {
    matches!(std::env::var("KINO_TEST_NO_LANDLOCK"), Ok(value) if value == "1")
}

fn copy_busybox(directory: &Path) {
    let program = directory.join("busybox");
    // In a child for the reason in tests/common/program.rs.
    let status = Command::new("/bin/busybox")
        .args(["cp", "/bin/busybox"])
        .arg(&program)
        .status()
        .unwrap();
    assert!(status.success());
    let mut permissions = fs::metadata(&program).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&program, permissions).unwrap();
}

fn make_fifo(path: &Path) {
    let status = Command::new("/bin/busybox")
        .arg("mkfifo")
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}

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
    let marker = if skip_requested() {
        "landlock-skip:"
    } else {
        "landlock-ok:"
    };
    assert!(
        stdout.contains(marker),
        "no {marker} marker in child output: {stdout}"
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
fn landlock_output_folder_takes_new_files_only() {
    let directory = tempdir().unwrap();
    fs::write(directory.path().join("old.txt"), b"old").unwrap();
    fs::create_dir(directory.path().join("folder")).unwrap();
    let output = run_child(
        "output",
        &[(
            WRITE_DIR_ENV,
            directory.path().to_string_lossy().into_owned(),
        )],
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
fn landlock_read_path_cannot_execute_a_program() {
    let directory = tempdir().unwrap();
    let read_dir = directory.path().join("read");
    fs::create_dir_all(&read_dir).unwrap();
    copy_busybox(&read_dir);
    let output = run_child(
        "read_exec_denied",
        &[(READ_DIR_ENV, read_dir.to_string_lossy().into_owned())],
    );
    assert_child(&output);
}

#[test]
fn landlock_write_path_cannot_execute_a_program() {
    let directory = tempdir().unwrap();
    let write_dir = directory.path().join("write");
    fs::create_dir_all(&write_dir).unwrap();
    copy_busybox(&write_dir);
    let output = run_child(
        "write_exec_denied",
        &[(WRITE_DIR_ENV, write_dir.to_string_lossy().into_owned())],
    );
    assert_child(&output);
}

#[test]
fn landlock_special_paths_leave_the_rest_of_the_policy_in_force() {
    let directory = tempdir().unwrap();
    let read_dir = directory.path().join("read");
    fs::create_dir_all(&read_dir).unwrap();
    let allowed = read_dir.join("allowed.txt");
    fs::write(&allowed, b"allowed").unwrap();
    let forbidden = directory.path().join("forbidden.txt");
    fs::write(&forbidden, b"forbidden").unwrap();
    let fifo = read_dir.join("fifo");
    make_fifo(&fifo);
    let execute_dir = directory.path().join("execute");
    fs::create_dir_all(&execute_dir).unwrap();
    copy_busybox(&execute_dir);
    let program = execute_dir.join("busybox");
    let mut permissions = fs::metadata(&program).unwrap().permissions();
    permissions.set_mode(0o111);
    fs::set_permissions(&program, permissions).unwrap();
    let output = run_child(
        "special_paths",
        &[
            (READ_DIR_ENV, read_dir.to_string_lossy().into_owned()),
            (FIFO_PATH_ENV, fifo.to_string_lossy().into_owned()),
            (EXECUTE_DIR_ENV, execute_dir.to_string_lossy().into_owned()),
            (ALLOWED_FILE_ENV, allowed.to_string_lossy().into_owned()),
            (FORBIDDEN_FILE_ENV, forbidden.to_string_lossy().into_owned()),
        ],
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
fn landlock_refuses_a_new_port_and_keeps_an_open_one() {
    assert_child(&run_child("bind", &[]));
}

#[test]
fn landlock_missing_paths_are_skipped() {
    let directory = tempdir().unwrap();
    let allowed_dir = directory.path().join("allowed");
    fs::create_dir_all(&allowed_dir).unwrap();
    let allowed = allowed_dir.join("allowed.txt");
    fs::write(&allowed, b"allowed").unwrap();
    let forbidden = directory.path().join("forbidden.txt");
    fs::write(&forbidden, b"forbidden").unwrap();
    let missing = directory.path().join("missing");
    let missing_write = directory.path().join("missing-write");
    let missing_execute = directory.path().join("missing-execute");
    let output = run_child(
        "skipped",
        &[
            (READ_DIR_ENV, allowed_dir.to_string_lossy().into_owned()),
            (ALLOWED_FILE_ENV, allowed.to_string_lossy().into_owned()),
            (FORBIDDEN_FILE_ENV, forbidden.to_string_lossy().into_owned()),
            (MISSING_PATH_ENV, missing.to_string_lossy().into_owned()),
            (
                MISSING_WRITE_PATH_ENV,
                missing_write.to_string_lossy().into_owned(),
            ),
            (
                MISSING_EXECUTE_PATH_ENV,
                missing_execute.to_string_lossy().into_owned(),
            ),
        ],
    );
    assert_child(&output);
}

#[test]
fn landlock_require_enforces_files_and_tcp() {
    let directory = tempdir().unwrap();
    let allowed_dir = directory.path().join("allowed");
    fs::create_dir_all(&allowed_dir).unwrap();
    let allowed = allowed_dir.join("allowed.txt");
    fs::write(&allowed, b"allowed").unwrap();
    let missing_write = directory.path().join("missing-write");
    let missing_execute = directory.path().join("missing-execute");
    let (listed_listener, listed_port) = listener();
    let output = run_child(
        "require",
        &[
            (READ_DIR_ENV, allowed_dir.to_string_lossy().into_owned()),
            (ALLOWED_FILE_ENV, allowed.to_string_lossy().into_owned()),
            (
                MISSING_WRITE_PATH_ENV,
                missing_write.to_string_lossy().into_owned(),
            ),
            (
                MISSING_EXECUTE_PATH_ENV,
                missing_execute.to_string_lossy().into_owned(),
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
    let allowed = allowed_dir.join("allowed.txt");
    fs::write(&allowed, b"allowed").unwrap();
    let forbidden = directory.path().join("forbidden.txt");
    fs::write(&forbidden, b"forbidden").unwrap();
    let output = run_child(
        "auto",
        &[
            (READ_DIR_ENV, allowed_dir.to_string_lossy().into_owned()),
            (ALLOWED_FILE_ENV, allowed.to_string_lossy().into_owned()),
            (FORBIDDEN_FILE_ENV, forbidden.to_string_lossy().into_owned()),
        ],
    );
    assert_child(&output);
}

#[test]
fn landlock_proc_write_files_are_inherited() {
    let directory = tempdir().unwrap();
    let execute_dir = directory.path().join("execute");
    fs::create_dir_all(&execute_dir).unwrap();
    copy_busybox(&execute_dir);
    let allowed = execute_dir.join("allowed.txt");
    fs::write(&allowed, b"allowed").unwrap();
    let output = run_child(
        "proc",
        &[
            (EXECUTE_DIR_ENV, execute_dir.to_string_lossy().into_owned()),
            (ALLOWED_FILE_ENV, allowed.to_string_lossy().into_owned()),
        ],
    );
    assert_child(&output);
}

#[test]
fn landlock_scope_flag_matches_abstract_socket_behaviour() {
    let name = format!("kino-donor-guard-{}", std::process::id());
    let address = UnixSocketAddr::from_abstract_name(name.as_bytes()).unwrap();
    let listener = UnixListener::bind_addr(&address).unwrap();
    let output = run_child("scope", &[(ABSTRACT_SOCKET_ENV, name)]);
    drop(listener);
    assert_child(&output);
}

#[test]
fn landlock_udp_dns_is_allowed_when_listed() {
    let output = run_child("udp_listed", &[]);
    assert_child(&output);
}

#[test]
fn landlock_udp_dns_is_denied_when_unlisted() {
    let output = run_child("udp_unlisted", &[]);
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
    if skip_requested() {
        println!("landlock-skip: KINO_TEST_NO_LANDLOCK=1");
        return;
    }
    let _ = KERNEL_EXPECTATION.set(kernel_expectation());
    let Ok(case) = std::env::var(CHILD_ENV) else {
        return;
    };
    match case.as_str() {
        "outside" => child_outside(),
        "read_only" => child_read_only(),
        "write_ok" => child_write_ok(),
        "output" => child_output(),
        "exec_denied" => child_exec_denied(),
        "read_exec_denied" => child_read_exec_denied(),
        "write_exec_denied" => child_write_exec_denied(),
        "special_paths" => child_special_paths(),
        "connect" => child_connect(),
        "bind" => child_bind(),
        "skipped" => child_skipped(),
        "require" => child_require(),
        "auto" => child_auto(),
        "proc" => child_proc(),
        "scope" => child_scope(),
        "udp_listed" => child_udp_listed(),
        "udp_unlisted" => child_udp_unlisted(),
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
    let expected = kernel_expectation();
    assert_flags(&enforced, expected);
    assert_eq!(fs::read(&allowed).unwrap(), b"allowed");
    if expected.files {
        assert!(fs::read(&forbidden).is_err());
    } else {
        assert_eq!(fs::read(&forbidden).unwrap(), b"forbidden");
    }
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
    let expected = kernel_expectation();
    assert_flags(&enforced, expected);
    if expected.files {
        assert!(fs::write(read_dir.join("probe.txt"), b"probe").is_err());
        assert!(
            fs::OpenOptions::new()
                .write(true)
                .open(read_dir.join("existing.txt"))
                .is_err()
        );
    } else {
        fs::write(read_dir.join("probe.txt"), b"probe").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(read_dir.join("existing.txt"))
            .unwrap();
    }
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
    assert_flags(&enforced, kernel_expectation());
    let created = write_dir.join("created.txt");
    fs::write(&created, b"created").unwrap();
    assert_eq!(fs::read(&created).unwrap(), b"created");
    let renamed = write_dir.join("renamed.txt");
    fs::rename(&created, &renamed).unwrap();
    assert_eq!(fs::read(&renamed).unwrap(), b"created");
    fs::remove_file(&renamed).unwrap();
    println!("landlock-ok: write_ok {enforced}");
}

fn child_output() {
    let output = path_var(WRITE_DIR_ENV);
    let enforced =
        enforce_with_output(&Policy::default(), Some(&output), LandlockMode::Auto).unwrap();
    let expected = kernel_expectation();
    assert_flags(&enforced, expected);
    let created = output.join("created.txt");
    for text in ["first", "second"] {
        fs::write(&created, text).unwrap();
    }
    for (what, refused) in [
        ("read a file", fs::read(output.join("old.txt")).is_err()),
        ("list the folder", fs::read_dir(&output).is_err()),
        ("make a folder", fs::create_dir(output.join("new")).is_err()),
        (
            "remove a folder",
            fs::remove_dir(output.join("folder")).is_err(),
        ),
        ("remove a file", fs::remove_file(&created).is_err()),
    ] {
        assert_eq!(refused, expected.files, "{what}");
    }
    println!("landlock-ok: output {enforced}");
}

fn child_exec_denied() {
    let execute_dir = path_var(EXECUTE_DIR_ENV);
    let enforced = enforce(
        &Policy {
            execute: vec![execute_dir, PathBuf::from("/lib")],
            ..Policy::default()
        },
        LandlockMode::Auto,
    )
    .unwrap();
    let expected = kernel_expectation();
    assert_flags(&enforced, expected);
    let status = Command::new("/bin/sh").arg("-c").arg("exit 0").status();
    if expected.files {
        assert!(status.is_err(), "non-listed program executed");
    } else {
        assert!(status.is_ok(), "unrestricted program did not execute");
    }
    println!("landlock-ok: exec_denied {enforced}");
}

fn child_read_exec_denied() {
    let read_dir = path_var(READ_DIR_ENV);
    let program = read_dir.join("busybox");
    let enforced = enforce(
        &Policy {
            read: vec![read_dir],
            execute: vec![PathBuf::from("/lib")],
            ..Policy::default()
        },
        LandlockMode::Auto,
    )
    .unwrap();
    let expected = kernel_expectation();
    assert_flags(&enforced, expected);
    let status = Command::new(program).arg("true").status();
    if expected.files {
        assert!(status.is_err(), "program below read path executed");
    } else {
        assert!(status.is_ok(), "program below read path did not execute");
    }
    println!("landlock-ok: read_exec_denied {enforced}");
}

fn child_write_exec_denied() {
    let write_dir = path_var(WRITE_DIR_ENV);
    let program = write_dir.join("busybox");
    let enforced = enforce(
        &Policy {
            write: vec![write_dir],
            execute: vec![PathBuf::from("/lib")],
            ..Policy::default()
        },
        LandlockMode::Auto,
    )
    .unwrap();
    let expected = kernel_expectation();
    assert_flags(&enforced, expected);
    let status = Command::new(program).arg("true").status();
    if expected.files {
        assert!(status.is_err(), "program below write path executed");
    } else {
        assert!(status.is_ok(), "program below write path did not execute");
    }
    println!("landlock-ok: write_exec_denied {enforced}");
}

fn child_special_paths() {
    let read_dir = path_var(READ_DIR_ENV);
    let fifo = path_var(FIFO_PATH_ENV);
    let execute_dir = path_var(EXECUTE_DIR_ENV);
    let allowed = path_var(ALLOWED_FILE_ENV);
    let forbidden = path_var(FORBIDDEN_FILE_ENV);
    let program = execute_dir.join("busybox");
    let enforced = enforce(
        &Policy {
            read: vec![fifo.clone(), read_dir],
            execute: vec![execute_dir, PathBuf::from("/lib")],
            ..Policy::default()
        },
        LandlockMode::Auto,
    )
    .unwrap();
    let expected = kernel_expectation();
    assert_flags(&enforced, expected);
    assert!(!enforced.skipped.contains(&fifo));
    assert_eq!(fs::read(&allowed).unwrap(), b"allowed");
    if expected.files {
        assert!(fs::read(&forbidden).is_err());
    } else {
        assert_eq!(fs::read(&forbidden).unwrap(), b"forbidden");
    }
    let status = Command::new(program).arg("true").status().unwrap();
    assert!(status.success());
    println!("landlock-ok: special_paths {enforced}");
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
    let expected = kernel_expectation();
    assert_flags(&enforced, expected);
    let listed_result = TcpStream::connect(("127.0.0.1", listed));
    let unlisted_result = TcpStream::connect(("127.0.0.1", unlisted));
    if expected.network {
        assert!(listed_result.is_ok());
        assert!(unlisted_result.is_err());
    } else {
        assert!(listed_result.is_ok());
        assert!(unlisted_result.is_ok());
    }
    println!("landlock-ok: connect {enforced}");
}

fn child_bind() {
    let (open, port) = listener();
    let enforced = enforce(
        &Policy {
            connect_ports: vec![port],
            ..Policy::default()
        },
        LandlockMode::Auto,
    )
    .unwrap();
    let expected = kernel_expectation();
    assert_flags(&enforced, expected);
    let call = TcpStream::connect(("127.0.0.1", port)).unwrap();
    assert_eq!(open.accept().unwrap().1, call.local_addr().unwrap());
    let result = TcpListener::bind(("127.0.0.1", 0));
    if expected.network {
        assert!(result.is_err());
    } else {
        assert!(result.is_ok());
    }
    println!("landlock-ok: bind {enforced}");
}

fn child_skipped() {
    let read_dir = path_var(READ_DIR_ENV);
    let allowed = path_var(ALLOWED_FILE_ENV);
    let forbidden = path_var(FORBIDDEN_FILE_ENV);
    let missing = path_var(MISSING_PATH_ENV);
    let missing_write = path_var(MISSING_WRITE_PATH_ENV);
    let missing_execute = path_var(MISSING_EXECUTE_PATH_ENV);
    let enforced = enforce(
        &Policy {
            read: vec![read_dir, missing.clone()],
            write: vec![missing_write.clone()],
            execute: vec![missing_execute.clone()],
            ..Policy::default()
        },
        LandlockMode::Auto,
    )
    .unwrap();
    let expected = kernel_expectation();
    assert_flags(&enforced, expected);
    assert!(enforced.skipped.contains(&missing));
    assert!(enforced.skipped.contains(&missing_write));
    assert!(enforced.skipped.contains(&missing_execute));
    assert_eq!(fs::read(&allowed).unwrap(), b"allowed");
    if expected.files {
        assert!(fs::read(&forbidden).is_err());
    } else {
        assert_eq!(fs::read(&forbidden).unwrap(), b"forbidden");
    }
    println!("landlock-ok: skipped {enforced}");
}

fn child_require() {
    let read_dir = path_var(READ_DIR_ENV);
    let allowed = path_var(ALLOWED_FILE_ENV);
    let missing_write = path_var(MISSING_WRITE_PATH_ENV);
    let missing_execute = path_var(MISSING_EXECUTE_PATH_ENV);
    let listed = port_var(LISTED_PORT_ENV);
    let policy = Policy {
        read: vec![read_dir],
        write: vec![missing_write.clone()],
        execute: vec![missing_execute.clone()],
        connect_ports: vec![listed],
        ..Policy::default()
    };
    let expected = kernel_expectation();
    if expected.files && expected.network {
        let enforced = enforce(&policy, LandlockMode::Require).unwrap();
        assert_flags(&enforced, expected);
        assert!(enforced.skipped.contains(&missing_write));
        assert!(enforced.skipped.contains(&missing_execute));
        assert_eq!(fs::read(&allowed).unwrap(), b"allowed");
        assert!(TcpStream::connect(("127.0.0.1", listed)).is_ok());
        println!("landlock-ok: require {enforced}");
    } else {
        assert!(enforce(&policy, LandlockMode::Require).is_err());
        println!("landlock-ok: require unavailable");
    }
}

fn child_auto() {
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
    let expected = kernel_expectation();
    assert_flags(&enforced, expected);
    assert_eq!(fs::read(&allowed).unwrap(), b"allowed");
    if expected.files {
        assert!(fs::read(&forbidden).is_err());
    } else {
        assert_eq!(fs::read(&forbidden).unwrap(), b"forbidden");
    }
    println!("landlock-ok: auto {enforced}");
}

fn child_proc() {
    let execute_dir = path_var(EXECUTE_DIR_ENV);
    let program = execute_dir.join("busybox");
    let allowed = path_var(ALLOWED_FILE_ENV);
    let enforced = enforce(
        &Policy {
            execute: vec![execute_dir, PathBuf::from("/lib")],
            write_files: vec![PathBuf::from("/proc"), PathBuf::from("/dev/null")],
            ..Policy::default()
        },
        LandlockMode::Auto,
    )
    .unwrap();
    let expected = kernel_expectation();
    assert_flags(&enforced, expected);
    let parent_environ = format!("/proc/{}/environ", std::process::id());
    let script = if expected.files {
        "echo 1000 >> /proc/self/oom_score_adj || exit 10; \"$2\" cat \"$3\" >/dev/null 2>&1 || exit 12; if \"$2\" cat \"$1\" >/dev/null 2>&1; then exit 11; else exit 0; fi"
    } else {
        "echo 1000 >> /proc/self/oom_score_adj"
    };
    let status = Command::new(&program)
        .arg("sh")
        .arg("-c")
        .arg(script)
        .arg("sh")
        .arg(parent_environ)
        .arg(&program)
        .arg(allowed)
        .status()
        .unwrap();
    assert!(status.success(), "proc child failed");
    println!("landlock-ok: proc {enforced}");
}

fn child_scope() {
    let enforced = enforce(&Policy::default(), LandlockMode::Auto).unwrap();
    let expected = kernel_expectation();
    assert_flags(&enforced, expected);
    let name = std::env::var(ABSTRACT_SOCKET_ENV).unwrap();
    let address = UnixSocketAddr::from_abstract_name(name.as_bytes()).unwrap();
    let socket_result = UnixStream::connect_addr(&address);
    let signal_result = rustix::process::test_kill_process(rustix::process::getppid().unwrap());
    if expected.scope {
        assert_eq!(
            socket_result.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied,
            "abstract socket connection was not denied"
        );
        assert_eq!(
            signal_result.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied,
            "signal to parent was not denied"
        );
    } else {
        assert!(socket_result.is_ok(), "abstract socket was scoped");
        assert!(signal_result.is_ok(), "signal to parent was scoped");
    }
    println!("landlock-ok: scope {enforced}");
}

fn child_udp_listed() {
    let enforced = enforce(
        &Policy {
            connect_ports: vec![53],
            ..Policy::default()
        },
        LandlockMode::Auto,
    )
    .unwrap();
    assert_flags(&enforced, kernel_expectation());
    let socket = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
    assert!(socket.connect(("127.0.0.1", 53)).is_ok());
    assert!(socket.send_to(b"dns", ("127.0.0.1", 53)).is_ok());
    println!("landlock-ok: udp_listed {enforced}");
}

fn child_udp_unlisted() {
    let enforced = enforce(&Policy::default(), LandlockMode::Auto).unwrap();
    let expected = kernel_expectation();
    assert_flags(&enforced, expected);
    let socket = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
    if expected.abi >= 10 {
        assert!(socket.connect(("127.0.0.1", 53)).is_err());
        let sender = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        assert!(sender.send_to(b"dns", ("127.0.0.1", 53)).is_err());
    } else {
        assert!(socket.connect(("127.0.0.1", 53)).is_ok());
        assert!(socket.send_to(b"dns", ("127.0.0.1", 53)).is_ok());
    }
    println!("landlock-ok: udp_unlisted {enforced}");
}
