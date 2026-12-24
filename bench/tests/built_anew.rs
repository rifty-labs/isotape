//! The harness that measures is one built for this measurement, not the one that `cargo run` started.
//!
//! Alone in its file: while another test starts a process, the scripts written here could not be started.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::{env, fs, process};

/// Cargo is a script here that says it has built two others.
#[test]
fn a_harness_built_just_now_measures() {
    let directory = env::temp_dir().join(format!("isotape-bench-anew-{}", process::id()));
    fs::create_dir(&directory).unwrap();
    let script = |name: &str, text: &str| {
        let file = directory.join(name);
        fs::write(&file, format!("#!/bin/sh\n{text}\n")).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        file
    };
    let built = |file: &Path| format!("echo '{{\"executable\":\"{}\"}}'", file.display());
    let harness = script("isotape-bench", "echo \"built just now: $*\"");
    let worker = script("isotape-worker", "exit 1");
    let build = format!(
        "[ \"$1\" = build ] || exit 0\n{}\n{}",
        built(&harness),
        built(&worker)
    );
    let output = Command::new(env!("CARGO_BIN_EXE_isotape-bench"))
        .args(["try", "empty"])
        .env("CARGO", script("cargo", &build))
        .output()
        .unwrap();
    fs::remove_dir_all(&directory).unwrap();
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{said}");
    let printed = String::from_utf8(output.stdout).unwrap();
    assert_eq!(printed, "built just now: try empty\n", "{said}");
}
