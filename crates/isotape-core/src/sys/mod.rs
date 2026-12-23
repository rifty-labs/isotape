//! Everything that differs between operating systems. A new platform is a new file here with
//! the same items.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::{
    Printer, Semaphore, SharedMemory, ThreadClock, catch_overflows, fill_random, guard_stack,
    take_c_output,
};

#[cfg(test)]
pub(crate) use linux::stack_left;

#[cfg(not(target_os = "linux"))]
compile_error!("isotape-core runs on Linux only for now: src/sys has no file for this system");
