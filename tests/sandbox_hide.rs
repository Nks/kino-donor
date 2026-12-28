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
use std::time::Duration;

use kino_donor::config::LandlockMode;
use kino_donor::media::sandbox::{
    ChildError, ChildOutput, ChildSpec, Limits, hide_from_children, media_slot, run,
    set_test_sandbox_exe,
};

fn run_caged(spec: ChildSpec, landlock: LandlockMode) -> Result<ChildOutput, ChildError> {
    run(
        &media_slot(&|| false, None).unwrap(),
        spec,
        landlock,
        &|| false,
    )
}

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

#[test]
fn hide_from_children_blocks_parent_environ_for_children() {
    ensure_sandbox_exe();
    hide_from_children();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.bin");
    std::fs::write(&path, b"").unwrap();
    let input = File::open(&path).unwrap();
    let output = run_caged(
        ChildSpec {
            program: Path::new("/usr/bin/python3"),
            args: vec![
                OsString::from("-c"),
                OsString::from(
                    r#"import os
try:
    open(f"/proc/{os.getppid()}/environ").close()
    print("ALLOWED")
except Exception:
    print("BLOCKED")
"#,
                ),
            ],
            input,
            out_dir: None,
            timeout: Duration::from_secs(10),
            max_stdout: 65_536,
            limits: Limits::default(),
        },
        LandlockMode::Off,
    )
    .expect("run");
    assert!(output.status.success(), "caged run failed: {output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("BLOCKED"), "expected BLOCKED: {text}");
    assert!(!text.contains("ALLOWED"), "unexpected ALLOWED: {text}");
}
