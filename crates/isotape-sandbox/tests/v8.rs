//! An honest V8 lives in a locked process: everything it does after its start needs no system
//! call that the sandbox forbids.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod common;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "v8/linux.rs"]
mod linux;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() -> std::process::ExitCode {
    linux::main()
}

/// Nothing to live in yet.
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {}
