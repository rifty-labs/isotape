//! Everything that differs between operating systems. A new platform is a new file here with
//! the same items:
//!
//! - `facts`: what the machine is;
//! - `ticks`: the system's counters of processor time;
//! - `obstacle`: why the machine cannot be measured on until somebody changes something;
//! - `heat`: why it is slower than it can be right now, if the system says so;
//! - `LOAD_LIMIT`: the highest one-minute load average before a run, if it says there whether a machine is quiet;
//! - `CLOCK`: the clock of [`now`];
//! - `SharedBytes`: what the baseline needs for `sharedBytes`.

#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(target_os = "macos", path = "macos.rs")]
mod system;

pub use system::*;

/// The time on a clock that all processes of a machine share. An `Instant` cannot leave its process.
pub fn now() -> std::time::Duration {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the pointer is to a local.
    let code = unsafe { libc::clock_gettime(CLOCK, &mut now) };
    assert_eq!(code, 0, "{}", std::io::Error::last_os_error());
    std::time::Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}
