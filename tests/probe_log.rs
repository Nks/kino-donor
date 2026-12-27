#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::fs::{File, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use kino_donor::config::{Config, LandlockMode};
use kino_donor::media::probe::probe;
use kino_donor::media::sandbox::set_test_sandbox_exe;
use kino_donor::shutdown::Stop;
use kino_donor::types::ProbeOutcome;

static WARNINGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Warnings;

impl log::Log for Warnings {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        WARNINGS.lock().unwrap().push(record.args().to_string());
    }

    fn flush(&self) {}
}

#[test]
fn a_failed_probe_names_the_film_and_the_reason_but_does_not_flood_the_log() {
    log::set_logger(&Warnings).unwrap();
    log::set_max_level(log::LevelFilter::Warn);
    set_test_sandbox_exe(PathBuf::from(env!("CARGO_BIN_EXE_kino-donor")));
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("library");
    let film = library.join("A folder/broken film.mkv");
    std::fs::create_dir_all(film.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&library, dir.path().join("mounted")).unwrap();
    std::fs::write(&film, b"not a media file").unwrap();
    let (mut config, _) =
        Config::from_lookup(&|name| (name == "DONOR_TOKEN").then(|| "test-token".into())).unwrap();
    config.movies_dir = dir.path().join("other");
    config.tv_dir = dir.path().join("mounted");
    config.ffprobe_path = PathBuf::from("/usr/bin/ffprobe");
    let warnings = |config: &Config| {
        let outcome = probe(config, &Stop::new(), File::open(&film).unwrap());
        assert!(matches!(outcome, ProbeOutcome::Failed { .. }));
        std::mem::take(&mut *WARNINGS.lock().unwrap())
    };
    let line = |reason: &str| format!("ffprobe failed for A folder/broken film.mkv: {reason}");
    let real = warnings(&config);
    assert_eq!(real.len(), 1, "{real:?}");
    assert!(real[0].starts_with(&line("")), "{real:?}");
    assert!(real[0].contains("Invalid data found"), "{real:?}");

    config.landlock = LandlockMode::Off;
    config.ffprobe_path = dir.path().join("failing-ffprobe");
    config.probe_timeout = Duration::from_secs(1);
    let fail_with = |script: &str| {
        std::fs::write(&config.ffprobe_path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&config.ffprobe_path, Permissions::from_mode(0o700)).unwrap();
        warnings(&config)
    };
    for (script, reason) in [
        ("echo first >&2; echo last >&2; exit 1", "last"),
        ("exit 3", "exit status: 3"),
        ("exec sleep 20", "it did not end within 1 s"),
        ("exec head -c 2000000 /dev/zero", "its answer is too long"),
        ("echo junk", "its answer cannot be read"),
    ] {
        assert_eq!(fail_with(script), [line(reason)]);
    }
    let rest: Vec<_> = (0..30).flat_map(|_| fail_with("exit 3")).collect();
    let named = rest.iter().filter(|text| **text == line("exit status: 3"));
    assert_eq!(named.count(), 14, "{rest:?}");
    assert_eq!(rest.len(), 15, "{rest:?}");
    assert!(rest[14].contains("not logged for an hour"), "{rest:?}");

    config.ffprobe_path = PathBuf::from("/usr/bin/ffprobe");
    set_test_sandbox_exe(dir.path().join("missing"));
    let sandbox = warnings(&config);
    assert_eq!(sandbox.len(), 1, "{sandbox:?}");
    assert!(
        sandbox[0].contains("could not start: No such file"),
        "{sandbox:?}"
    );
}
