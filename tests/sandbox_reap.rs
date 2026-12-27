#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::fs::{File, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use kino_donor::config::{Config, LandlockMode};
use kino_donor::media::probe::probe;
use kino_donor::media::sandbox::{
    ChildError, ChildSpec, Limits, SlotError, has_stuck_children, media_slot, run,
    set_test_sandbox_exe,
};
use kino_donor::shutdown::Stop;
use kino_donor::types::ProbeOutcome;
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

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
fn a_child_that_outlives_the_kill_bars_new_children_until_it_is_reaped() {
    log::set_logger(&Warnings).unwrap();
    log::set_max_level(log::LevelFilter::Warn);
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let exe = dir.path().join("outside-its-group");
    let script = format!(
        "#!/usr/bin/python3\nimport os, time\nos.setpgid(0, os.getpgid(os.getppid()))\nopen({:?}, 'w').write(str(os.getpid()))\ntime.sleep(12)\n",
        pid_file.to_str().unwrap()
    );
    std::fs::write(&exe, script).unwrap();
    std::fs::set_permissions(&exe, Permissions::from_mode(0o700)).unwrap();
    set_test_sandbox_exe(exe);

    let limit = getrlimit(Resource::Nproc);
    let no_new_threads = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        let current = Some(1);
        setrlimit(Resource::Nproc, Rlimit { current, ..limit }).unwrap();
        assert!(std::thread::Builder::new().spawn(|| ()).is_err());
    });
    let started = Instant::now();
    let result = run(
        &media_slot(&|| false, None).unwrap(),
        ChildSpec {
            program: Path::new("/bin/true"),
            args: Vec::new(),
            input: File::open("/dev/null").unwrap(),
            out_dir: None,
            timeout: Duration::from_secs(1),
            max_stdout: 1024,
            limits: Limits::default(),
        },
        LandlockMode::Off,
        &|| false,
    );
    no_new_threads.join().unwrap();
    assert_eq!(result, Err(ChildError::Timeout));
    assert!(started.elapsed() < Duration::from_secs(8));

    let pid = std::fs::read_to_string(pid_file).unwrap();
    let process = Path::new("/proc").join(&pid);
    assert!(process.exists());
    let warnings = WARNINGS.lock().unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains(&pid), "{warnings:?}");
    let refused = Instant::now();
    assert_eq!(
        media_slot(&|| false, None).unwrap_err(),
        SlotError::Busy,
        "a second child may get stuck like the first"
    );
    let (config, _) =
        Config::from_lookup(&|name| (name == "DONOR_TOKEN").then(|| "test-token".into())).unwrap();
    let outcome = probe(&config, &Stop::new(), File::open("/dev/null").unwrap());
    assert!(matches!(outcome, ProbeOutcome::Failed { at_unix } if at_unix > 0));
    assert!(refused.elapsed() < Duration::from_secs(1));
    while has_stuck_children() {
        assert!(started.elapsed() < Duration::from_secs(20), "never freed");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!process.exists(), "never reaped");
    assert!(media_slot(&|| false, None).is_ok());
}
