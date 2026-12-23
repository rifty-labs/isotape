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
