//! What was not built from the sources there are does not run.

use std::process::Command;

/// The programs of an earlier build may well lie beside the harness here.
#[test]
fn a_check_that_cannot_build_runs_nothing() {
    let output = Command::new(env!("CARGO_BIN_EXE_isotape-bench"))
        .arg("check")
        .env("CARGO", "false")
        .output()
        .unwrap();
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success(), "{said}");
    assert!(said.contains("could not build"), "{said}");
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "", "{said}");
}

/// Somebody has switched to another commit while the harness was built.
#[test]
fn a_harness_of_another_commit_does_not_measure() {
    let output = Command::new(env!("CARGO_BIN_EXE_isotape-bench"))
        .args(["try", "empty"])
        .env("ISOTAPE_BENCH_BUILT_ANEW", "another commit")
        .env("CARGO", "false")
        .output()
        .unwrap();
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success(), "{said}");
    assert!(said.contains("the sources changed"), "{said}");
}
