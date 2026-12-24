//! What the harness needs and cannot build is missing or the wrong one: it says so before the builds, which take minutes.

use std::fs::Permissions;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::{env, fs, process};

#[test]
fn a_missing_node_is_found_before_anything_is_built() {
    let said = refusal(&Programs::new("no-node"));
    assert!(said.contains("cannot start node"), "{said}");
}

/// On a Mac the Intel build of Node runs all the same, translated and slower, and a result would not show it.
#[test]
fn a_node_for_another_processor_is_found_before_anything_is_built() {
    let programs = Programs::new("other-node");
    programs.add(
        "node",
        "case $1 in --version) echo v24.14.1;; *) echo mips;; esac",
    );
    let said = refusal(&programs);
    assert!(said.contains("the Node in PATH is for mips"), "{said}");
}

/// A result would only record its version, and isotape refuses to run on it.
#[test]
fn a_node_that_is_too_old_is_found_before_anything_is_built() {
    for version in ["v22.22.2", "v24.14.0", "v25.8.1", "nonsense"] {
        let programs = Programs::new("old-node");
        programs.add("node", &format!("echo {version}"));
        let said = refusal(&programs);
        assert!(
            said.contains(&format!("the Node in PATH is {version}")),
            "{said}"
        );
        assert!(said.contains("24.14.1 on, or 25.8.2 or newer"), "{said}");
    }
}

/// Volta, asdf and others pick the version of Node by the directory it is started in.
#[test]
fn the_node_that_is_measured_is_the_one_that_was_looked_at() {
    let programs = Programs::new("same-node");
    let processor = match env::consts::ARCH {
        "aarch64" => "arm64",
        _ => "x64",
    };
    // Each time it writes down where it was started. As an engine it then ends, and with it the check.
    programs.add(
        "node",
        &format!(
            "pwd -P >> \"${{0%/*}}/places\"\n\
             case $1 in --version) echo v24.14.1;; -p) echo {processor};; esac"
        ),
    );
    // The check gets as far as Node with the harness that is there.
    let harness = env!("CARGO_BIN_EXE_isotape-bench");
    let built = |program: &str| format!("echo '{{\"executable\":\"{program}\"}}'\n");
    let cargo = built(harness) + &built("/nowhere/isotape-worker");
    let output = Command::new(harness)
        .arg("check")
        .current_dir(&programs.0)
        .env("PATH", &programs.0)
        .env("CARGO", programs.add("cargo", &cargo))
        .output()
        .unwrap();
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(said.contains("client in"), "{said}");
    let places = fs::read_to_string(programs.0.join("places")).unwrap();
    let bench = fs::canonicalize(env!("CARGO_MANIFEST_DIR")).unwrap();
    let bench = bench.to_str().unwrap();
    assert_eq!(places.lines().collect::<Vec<_>>(), [bench; 3]);
}

/// What the harness says with these programs only. It must fail, and before the builds.
fn refusal(programs: &Programs) -> String {
    for program in ["git", "date"] {
        symlink(find(program), programs.0.join(program)).unwrap();
    }
    let output = Command::new(env!("CARGO_BIN_EXE_isotape-bench"))
        .args(["try", "empty"])
        .env("PATH", &programs.0)
        // Nor is there a cargo, so a harness that wants to build first ends at once, too.
        .env_remove("CARGO")
        .output()
        .unwrap();
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success(), "{said}");
    assert!(!said.contains("building into"), "{said}");
    said
}

/// A directory for `PATH`, gone after the test. Only one test at a time has one: while another starts a process,
/// a script written here could not be started.
struct Programs(PathBuf, #[expect(dead_code)] MutexGuard<'static, ()>);

impl Programs {
    fn new(name: &str) -> Self {
        static ONE: Mutex<()> = Mutex::new(());
        let alone = ONE.lock().unwrap_or_else(PoisonError::into_inner);
        let directory = env::temp_dir().join(format!("isotape-bench-{name}-{}", process::id()));
        fs::create_dir(&directory).unwrap();
        Self(directory, alone)
    }

    fn add(&self, name: &str, script: &str) -> PathBuf {
        let file = self.0.join(name);
        fs::write(&file, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&file, Permissions::from_mode(0o755)).unwrap();
        file
    }
}

impl Drop for Programs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn find(program: &str) -> PathBuf {
    let path = env::var_os("PATH").unwrap();
    let mut places = env::split_paths(&path).map(|directory| directory.join(program));
    places.find(|file| Path::exists(file)).unwrap()
}
