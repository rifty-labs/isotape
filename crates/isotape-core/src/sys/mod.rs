//! Everything that differs between operating systems. A new platform is a new file here with
//! the same two items: `SharedMemory` and `fill_random`.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::{SharedMemory, fill_random};

#[cfg(not(target_os = "linux"))]
compile_error!("isotape-core runs on Linux only for now: src/sys has no file for this system");
