//! Everything that differs between operating systems. A new platform is a new file here with
//! the same two items: `SharedMemory` and `fill_random`.

#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(target_os = "macos", path = "macos.rs")]
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod system;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use system::{SharedMemory, fill_random};

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!(
    "isotape-core runs on Linux and macOS only for now: src/sys has no file for this system"
);
