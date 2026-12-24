/// Until another system has a sandbox, it has to say so.
pub fn main() -> std::process::ExitCode {
    // SAFETY: this process has one thread, and uses neither descriptors nor the environment afterwards.
    let result = unsafe {
        let closed = isotape_sandbox::close_inherited(&[]).unwrap();
        isotape_sandbox::lock_down(closed)
    };
    assert!(matches!(
        result,
        Err(isotape_sandbox::Unavailable::Platform)
    ));
    std::process::ExitCode::SUCCESS
}
