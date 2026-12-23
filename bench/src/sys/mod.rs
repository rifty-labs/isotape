//! Everything that differs between operating systems. A new platform is a new file here with
//! the same items:
//!
//! - `facts`: what the machine is;
//! - `ticks`: the system's counters of processor time;
//! - `trouble`: why the machine is slower than it can be, if the system says so;
//! - `SharedBytes`: what the baseline needs for `sharedBytes`.

#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(target_os = "macos", path = "macos.rs")]
mod system;

pub use system::*;
