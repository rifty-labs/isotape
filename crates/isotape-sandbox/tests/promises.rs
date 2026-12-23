//! One test per promise of `docs/api.md`, "Placement", and per way around it, from inside a
//! real process that is locked. Each act is also done without the lock, where it must work:
//! otherwise its failure would prove nothing.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "common/mod.rs"]
mod common;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "promises/linux.rs"]
mod linux;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() -> std::process::ExitCode {
    linux::main()
}

/// Until another system has a sandbox, it has to say so.
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    // SAFETY: this process uses neither descriptors nor the environment afterwards.
    let result = unsafe {
        let closed = isotape_sandbox::close_inherited(&[]).unwrap();
        isotape_sandbox::lock_down(closed)
    };
    assert!(matches!(
        result,
        Err(isotape_sandbox::Unavailable::Platform)
    ));
}
