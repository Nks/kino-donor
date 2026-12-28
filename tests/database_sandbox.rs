#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

//! Python in the place of the reader tries what a hostile database could make the reader do.

use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::time::Duration;

use kino_donor::config::LandlockMode;
use kino_donor::media::sandbox::{
    ChildSpec, Limits, media_slot, run, run_reader, set_test_sandbox_exe,
};

#[path = "common/landlock.rs"]
mod landlock;

const ATTEMPTS: &str = r#"
import fcntl, os, socket, sys
def attempt(name, work):
    try:
        work()
        print(name, "ALLOWED")
    except OSError:
        print(name, "BLOCKED")
folder = sys.argv[1]
for name in sys.argv[2:]:
    attempt(name, lambda: open(os.path.join(folder, name)).read())
attempt("folder", lambda: os.listdir(folder))
attempt("write", lambda: open(os.path.join(folder, "server.db"), "a"))
attempt("create", lambda: open(os.path.join(folder, "new"), "x"))
attempt("remove", lambda: os.remove(os.path.join(folder, "server.db")))
attempt("tcp", lambda: socket.socket(socket.AF_INET, socket.SOCK_STREAM))
attempt("udp", lambda: socket.socket(socket.AF_INET, socket.SOCK_DGRAM))
attempt("unix", lambda: socket.socket(socket.AF_UNIX, socket.SOCK_STREAM))
attempt("start", lambda: os.fork() or os._exit(0))
attempt("lock", lambda: fcntl.lockf(sys.stdin, fcntl.LOCK_SH | fcntl.LOCK_NB))
"#;

const FILES: [&str; 8] = [
    "server.db",
    "server.db-wal",
    "server.db-shm/film.mkv",
    "server.db-journal",
    "other.db",
    "donor_token",
    "film.mkv",
    "state/catalog.json",
];

fn library() -> tempfile::TempDir {
    set_test_sandbox_exe(env!("CARGO_BIN_EXE_kino-donor").into());
    let folder = tempfile::tempdir().unwrap();
    for inner in ["state", "server.db-shm"] {
        fs::create_dir(folder.path().join(inner)).unwrap();
    }
    for file in FILES {
        fs::write(folder.path().join(file), "text").unwrap();
    }
    let journal = folder.path().join("server.db-journal");
    fs::remove_file(&journal).unwrap();
    symlink("donor_token", journal).unwrap();
    folder
}

fn attempts(folder: &Path) -> ChildSpec<'static> {
    let folder = folder.to_str().unwrap();
    let words = ["-c", ATTEMPTS, folder].into_iter().chain(FILES);
    ChildSpec {
        program: Path::new("/usr/bin/python3"),
        args: words.map(Into::into).collect(),
        input: File::open("/dev/null").unwrap(),
        out_dir: None,
        timeout: Duration::from_secs(20),
        max_stdout: 65_536,
        limits: Limits::default(),
    }
}

fn read_all(mut output: impl Read) -> String {
    let mut text = String::new();
    output.read_to_string(&mut text).unwrap();
    text
}

#[test]
fn the_reader_can_open_only_its_database_and_no_socket() {
    let folder = library();
    let has_landlock = landlock::mode() == "require";
    let mode = if has_landlock {
        LandlockMode::Require
    } else {
        LandlockMode::Off
    };
    let database = folder.path().canonicalize().unwrap().join("server.db");
    let output = run_reader(&database, attempts(folder.path()), mode, read_all).unwrap();
    assert!(output.status.success(), "{output:?}");
    let by_landlock = if has_landlock { "BLOCKED" } else { "ALLOWED" };
    let expected = [
        ("server.db", "ALLOWED"),
        ("server.db-wal", "ALLOWED"),
        ("server.db-shm/film.mkv", by_landlock),
        ("server.db-journal", by_landlock),
        ("other.db", by_landlock),
        ("donor_token", by_landlock),
        ("film.mkv", by_landlock),
        ("state/catalog.json", by_landlock),
        ("folder", by_landlock),
        ("write", "BLOCKED"),
        ("create", "BLOCKED"),
        ("remove", "BLOCKED"),
        ("tcp", "BLOCKED"),
        ("udp", "BLOCKED"),
        ("unix", "BLOCKED"),
        ("start", "BLOCKED"),
        ("lock", "ALLOWED"),
    ];
    let expected = expected.map(|(name, result)| format!("{name} {result}\n"));
    assert_eq!(output.stdout, expected.concat());
}

#[test]
fn a_media_tool_gets_no_right_that_only_the_reader_needs() {
    let folder = library();
    let slot = media_slot(&|| false, None).unwrap();
    let mode = LandlockMode::Auto;
    let output = run(&slot, attempts(folder.path()), mode, &|| false).unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("lock BLOCKED\n"), "{text}");
    if !landlock::skip_requested() {
        assert!(text.contains("server.db BLOCKED\n"), "{text}");
    }
}
