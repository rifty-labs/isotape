use std::process::Command;

#[test]
fn version_names_the_worker_and_its_v8() {
    let output = Command::new(env!("CARGO_BIN_EXE_isotape-worker"))
        .arg("--version")
        .output()
        .unwrap();

    assert!(output.status.success());
    let expected = format!(
        "isotape-worker {} (V8 {})\n",
        env!("CARGO_PKG_VERSION"),
        isotape_core::v8_version()
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
}

#[test]
fn it_says_which_v8_it_runs() {
    let output = Command::new(env!("CARGO_BIN_EXE_isotape-worker"))
        .arg("--v8")
        .output()
        .unwrap();
    assert!(output.status.success());
    isotape_core::start_v8(|why| panic!("{why}"));
    let v8 = isotape_core::v8_identity();
    let flags = isotape_core::V8_FLAGS.join("\", \"");
    let expected = format!(
        "{{\"version\":\"{}\",\"flags\":[\"{flags}\"],\"cache_tag\":{},\"heap_ceiling_bytes\":{}}}\n",
        v8.version, v8.cache_tag, v8.heap_ceiling_bytes
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
}

/// They connect to services of the system before `main`. One such right that ended by itself while the
/// worker gave them back made it refuse to run.
#[test]
#[cfg(target_os = "macos")]
fn it_loads_no_framework_of_apple() {
    // Also what a library brings that the worker does not name itself.
    let output = Command::new(env!("CARGO_BIN_EXE_isotape-worker"))
        .arg("--v8")
        .env("DYLD_PRINT_LIBRARIES", "1")
        .output()
        .unwrap();
    let libraries = String::from_utf8(output.stderr).unwrap();
    assert!(libraries.contains("/usr/lib/libSystem"), "{libraries}");
    assert!(!libraries.contains(".framework/"), "{libraries}");
}
