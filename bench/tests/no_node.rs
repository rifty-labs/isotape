//! What the harness needs and cannot build is missing: it says so before the builds, which take minutes.
//!
//! Only on Linux isotape is measured from Node.
#![cfg(target_os = "linux")]

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs, process};

#[test]
fn a_missing_node_is_found_before_anything_is_built() {
    let directory = env::temp_dir().join(format!("isotape-bench-no-node-{}", process::id()));
    fs::create_dir(&directory).unwrap();
    for program in ["git", "date"] {
        symlink(find(program), directory.join(program)).unwrap();
    }
    let output = Command::new(env!("CARGO_BIN_EXE_isotape-bench"))
        .args(["try", "empty"])
        .env("PATH", &directory)
        // Nor is there a cargo, so a harness that wants to build first ends at once, too.
        .env_remove("CARGO")
        .output()
        .unwrap();
    fs::remove_dir_all(&directory).unwrap();
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success(), "{said}");
    assert!(said.contains("cannot start node"), "{said}");
    assert!(!said.contains("building into"), "{said}");
}

fn find(program: &str) -> PathBuf {
    let path = env::var_os("PATH").unwrap();
    let mut places = env::split_paths(&path).map(|directory| directory.join(program));
    places.find(|file| Path::exists(file)).unwrap()
}
