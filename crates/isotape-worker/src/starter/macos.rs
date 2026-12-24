//! What the starter asks this system about a worker.

use std::ffi::c_int;
use std::time::Duration;

/// How often it looks how much memory each worker has.
pub const LOOK_EVERY: Duration = Duration::from_millis(250);

/// The most bytes a worker may have: half of what the machine has. None if nobody looks.
pub fn most_memory() -> Option<u64> {
    let mut bytes = 0_u64;
    let mut size = size_of_val(&bytes);
    // SAFETY: the name ends in zero, and `size` is the size of `bytes`. A number of the system's that every program
    // may read.
    let result = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut bytes).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    assert_eq!(result, 0, "macOS does not say how much memory it has");
    Some(bytes / 2)
}

/// The bytes a process has, compressed ones too, as the Activity Monitor shows them. None if it has ended.
pub fn memory_of(process: u32) -> Option<u64> {
    // SAFETY: all zeros is a valid value, and with this flavor the kernel writes at most its size.
    unsafe {
        let mut about: libc::rusage_info_v0 = std::mem::zeroed();
        let into = (&raw mut about).cast();
        let result = libc::proc_pid_rusage(process as c_int, libc::RUSAGE_INFO_V0, into);
        (result == 0).then_some(about.ri_phys_footprint)
    }
}
