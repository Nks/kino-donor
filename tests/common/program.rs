use std::path::Path;
use std::process::Command;

/// Another process writes the program: a handle for writing in this one could pass to the child of
/// another test, and a program that is open for writing cannot start.
pub fn write_program(path: &Path, script: &str) {
    let status = Command::new("/bin/sh")
        .args(["-c", "printf %s \"$1\" > \"$0\" && chmod 700 \"$0\""])
        .arg(path)
        .arg(script)
        .status()
        .unwrap();
    assert!(status.success());
}
