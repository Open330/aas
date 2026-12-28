//! Shared by the tests of several crates through `#[path]`.

// Some of them use it on macOS only.
#![allow(dead_code)]

/// Make a program that a test has just written safe to run.
///
/// Linux refuses to run a file that somebody holds open for writing ("Text file busy"). A process that
/// another test starts while this one writes the file inherits the open file until it runs its own
/// program. So put a copy in its place that only another, finished process has written.
pub fn settle(program: &std::path::Path) {
    let status = std::process::Command::new("/bin/sh")
        .args(["-c", r#"cp -p "$1" "$1.new" && mv -f "$1.new" "$1""#, "sh"])
        .arg(program)
        .env("PATH", "/usr/bin:/bin")
        .status()
        .unwrap();
    assert!(status.success(), "{}", program.display());
}
