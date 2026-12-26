//! Everything that differs between operating systems. A new platform is a new file here with
//! the same items as `linux.rs`.

mod printed;
mod stack;
#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(target_os = "macos", path = "macos.rs")]
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod system;

pub(crate) use printed::{Printer, take_c_output};
#[cfg(test)]
pub(crate) use stack::stack_left;
pub(crate) use stack::{catch_overflows, guard_stack, lost_at_zero};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use system::{Filling, Semaphore, SharedMemory, ThreadClock, fill_random};
#[cfg(target_os = "linux")]
pub(crate) use system::{has_own_proc, nice, own_thread, set_nice, set_nice_of, threads};

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!(
    "isotape-core runs on Linux and macOS only for now: src/sys has no file for this system"
);
