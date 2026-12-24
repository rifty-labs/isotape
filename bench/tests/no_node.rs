//! What the harness needs and cannot build is missing or the wrong one: it says so before the builds, which take minutes.

use std::fs::Permissions;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs, process};

#[test]
fn a_missing_node_is_found_before_anything_is_built() {
    let said = refusal("no-node", None);
    assert!(said.contains("cannot start node"), "{said}");
}

/// On a Mac the Intel build of Node runs all the same, translated and slower, and a result would not show it.
#[test]
fn a_node_for_another_processor_is_found_before_anything_is_built() {
    let node = "#!/bin/sh\ncase $1 in --version) echo v24.14.1;; *) echo mips;; esac\n";
    let said = refusal("other-node", Some(node));
    assert!(said.contains("the Node in PATH is for mips"), "{said}");
}

/// What the harness says where this is the only `node`. It must fail, and before the builds.
fn refusal(name: &str, node: Option<&str>) -> String {
    let directory = env::temp_dir().join(format!("isotape-bench-{name}-{}", process::id()));
    fs::create_dir(&directory).unwrap();
    for program in ["git", "date"] {
        symlink(find(program), directory.join(program)).unwrap();
    }
    if let Some(node) = node {
        let file = directory.join("node");
        fs::write(&file, node).unwrap();
        fs::set_permissions(&file, Permissions::from_mode(0o755)).unwrap();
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
    assert!(!said.contains("building into"), "{said}");
    said
}

fn find(program: &str) -> PathBuf {
    let path = env::var_os("PATH").unwrap();
    let mut places = env::split_paths(&path).map(|directory| directory.join(program));
    places.find(|file| Path::exists(file)).unwrap()
}
