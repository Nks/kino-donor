#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

//! A program that takes the place of the reader shows what the agent does with a hostile one.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use kino_donor::catalog::ids::database::{MediaDatabase, Unread};
use kino_donor::config::LandlockMode;
use kino_donor::media::sandbox::{has_stuck_children, media_slot, set_test_sandbox_exe};

const FILM: &str = "tt1234567\\t603\\t\\t100\\t/a/b/film.mkv\\0";

const READER: &str = r#"#!/usr/bin/python3
import os, signal, sys, time
with open(sys.argv[-1] + ".runs", "a") as runs:
    runs.write("x")
action = open(sys.argv[-1]).read()
def answer(text):
    sys.stdout.buffer.write(text.encode("latin-1"))
    sys.stdout.flush()
mark = sys.argv[sys.argv.index("--failure-mark") + 1]
exec(action)
"#;

static FOLDER: LazyLock<tempfile::TempDir> = LazyLock::new(|| {
    let folder = tempfile::tempdir().unwrap();
    let program = folder.path().join("reader");
    fs::write(&program, READER).unwrap();
    fs::set_permissions(&program, Permissions::from_mode(0o700)).unwrap();
    set_test_sandbox_exe(program);
    folder
});

fn database(name: &str, action: &str) -> MediaDatabase {
    let path = FOLDER.path().join(name);
    fs::write(&path, action).unwrap();
    MediaDatabase {
        setting: "PLEX_DB",
        server: "plex",
        path,
        landlock: LandlockMode::Off,
        timeout: Duration::from_secs(5),
    }
}

fn runs(database: &MediaDatabase) -> u64 {
    let mut runs = database.path.clone().into_os_string();
    runs.push(".runs");
    fs::metadata(runs).unwrap().len()
}

#[test]
fn a_good_answer_is_taken() {
    let numbers = database("good", &format!("answer('{FILM}')"));
    let ids = numbers
        .load()
        .unwrap()
        .lookup("/a/b/film.mkv", 100)
        .unwrap();
    assert_eq!(ids.imdb.as_deref(), Some("tt1234567"));
    assert_eq!(ids.tmdb.as_deref(), Some("603"));
    assert_eq!(ids.tvdb, None);
    let sum = database("sum", "answer('18446744073709551615\\ttrue\\0')");
    let sum = sum.fingerprint().unwrap();
    assert_eq!((sum.sum, sum.outdated), (u64::MAX, true));
}

#[test]
fn an_answer_that_breaks_the_rules_is_refused() {
    for (name, answer) in [
        ("no-end", "tt1234567\\t603\\t\\t100\\t/a/b/film.mkv"),
        ("wrong-imdb", "tt12345678<\\t\\t\\t1\\t/film.mkv\\0"),
        ("long-tmdb", "\\t12345678901\\t\\t1\\t/film.mkv\\0"),
        ("no-numbers", "\\t\\t\\t1\\t/film.mkv\\0"),
        ("negative-size", "\\t603\\t\\t-1\\t/film.mkv\\0"),
        ("no-path", "\\t603\\t\\t1\\0"),
        ("no-utf-8", "\\t603\\t\\t1\\t/film\\xff.mkv\\0"),
        ("long-path", "\\t603\\t\\t1\\t' + 'x' * 5000 + '\\0"),
        ("only-zeros", "\\0\\0"),
    ] {
        let database = database(name, &format!("answer('{FILM}{answer}')"));
        assert_eq!(database.load().err(), Some(Unread::Broken), "{name}");
    }
    let sum = database("wrong-sum", "answer('1 true')");
    assert_eq!(sum.fingerprint(), Err(Unread::Broken));
}

#[test]
fn an_answer_without_end_is_cut_off() {
    let endless = format!("while True: answer('{FILM}' * 1000)");
    let endless = database("endless", &endless);
    assert_eq!(endless.load().err(), Some(Unread::TooMany));
}

#[test]
fn a_reader_that_fails_after_a_good_part_gives_no_numbers() {
    for (name, end, reason) in [
        (
            "bus",
            "os.kill(os.getpid(), signal.SIGBUS)",
            Unread::Killed(7),
        ),
        (
            "abort",
            "os.kill(os.getpid(), signal.SIGABRT)",
            Unread::TooLarge,
        ),
        (
            "kernel",
            "os.kill(os.getpid(), signal.SIGKILL)",
            Unread::TooLarge,
        ),
        ("memory", "sys.exit(3)", Unread::TooLarge),
        ("error", "sys.exit(1)", Unread::Broken),
        (
            "sandbox",
            "sys.stderr.write(mark + '\\n'); sys.exit(125)",
            Unread::NotStarted,
        ),
    ] {
        let database = database(name, &format!("answer('{FILM}'); {end}"));
        for _ in 0..2 {
            assert_eq!(database.load().err(), Some(reason), "{name}");
        }
        assert_eq!(runs(&database), 2, "{name}");
    }
}

#[test]
fn a_reader_that_hangs_is_ended_and_not_started_again() {
    let hanging = MediaDatabase {
        timeout: Duration::from_millis(1_500),
        ..database("hanging", "time.sleep(60)")
    };
    let started = Instant::now();
    assert_eq!(hanging.load().err(), Some(Unread::TooSlow));
    assert!(started.elapsed() < Duration::from_secs(4));
    assert_eq!(hanging.fingerprint(), Err(Unread::TooSlow));
    assert_eq!(runs(&hanging), 1);
}

#[test]
fn a_reader_that_outlives_the_kill_holds_up_no_film() {
    let stuck = MediaDatabase {
        timeout: Duration::from_secs(1),
        ..database(
            "stuck",
            "os.setpgid(0, os.getpgid(os.getppid())); time.sleep(8)",
        )
    };
    let started = Instant::now();
    assert_eq!(stuck.load().err(), Some(Unread::TooSlow));
    assert!(started.elapsed() < Duration::from_secs(6));
    assert!(!has_stuck_children());
    assert!(media_slot(&|| false, Some(Duration::ZERO)).is_ok());
    let same_file = FOLDER.path().join("stuck-link");
    std::os::unix::fs::symlink(&stuck.path, &same_file).unwrap();
    let again = MediaDatabase {
        path: same_file,
        ..stuck.clone()
    };
    assert_eq!(again.load().err(), Some(Unread::TooSlow));
    assert_eq!(runs(&stuck), 1);
    fs::write(&stuck.path, format!("answer('{FILM}')")).unwrap();
    while again.load().is_err() {
        assert!(started.elapsed() < Duration::from_secs(20), "never freed");
        std::thread::sleep(Duration::from_millis(100));
    }
}
