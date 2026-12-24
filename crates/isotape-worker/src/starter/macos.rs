//! What the starter asks this system about a worker, and about its memory.

use std::ffi::{CStr, c_int};
use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

use crate::end::end;

/// How often it looks how much memory each worker has.
pub const LOOK_EVERY: Duration = Duration::from_millis(250);

const LEVEL: &CStr = c"kern.memorystatus_vm_pressure_level";

/// The bytes a worker may have while the machine is short of memory: half of what it has. None if nobody looks.
pub fn most_memory() -> Option<u64> {
    let Some(bytes) = number::<u64>(c"hw.memsize") else {
        end("macOS does not say how much memory the machine has");
    };
    // Or no worker would have a bound, and nobody would hear of it.
    if let Err(error) = memory_of(std::process::id()) {
        end(&format!(
            "macOS does not say how much memory a process has: {error}"
        ));
    }
    if number::<c_int>(LEVEL).is_none() {
        end("macOS does not say whether it is short of memory");
    }
    Some(bytes / 2)
}

/// Whether the system has less memory than it would like: its level is 1 as long as all is well, then 2, then 4.
/// `stand_in` is a file with the level, for tests. No answer counts as a yes.
pub fn is_short_of_memory(stand_in: Option<&Path>) -> bool {
    let level = match stand_in {
        None => number::<c_int>(LEVEL),
        Some(file) => fs::read_to_string(file)
            .ok()
            .and_then(|text| text.parse().ok()),
    };
    level != Some(1)
}

/// Those the system's numbers are made of. All bytes make one.
trait Integer: Copy + Default {}
impl Integer for u64 {}
impl Integer for c_int {}

/// A number of the system's that every program may read.
fn number<T: Integer>(name: &CStr) -> Option<T> {
    let mut value = T::default();
    let mut size = size_of::<T>();
    // SAFETY: the kernel writes at most `size` bytes, which is the size of `value`, and all bytes make an integer.
    let result = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut value).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (result == 0 && size == size_of::<T>()).then_some(value)
}

/// The bytes a process has. One that has ended and was not looked at still has some.
///
/// Of two numbers the larger one. The first is that of the Activity Monitor, with compressed pages. A process can take
/// pages out of it, and still use them, by saying that it needs them no more (`MADV_FREE_REUSABLE`). The second counts
/// those too, but no compressed ones: no test here shows that, it would have to fill the machine. Neither has what a process has sent to itself in a Mach message and not received.
/// And both count a page once for each place it is mapped at, such as shared bytes once for each run that reads them.
pub fn memory_of(process: u32) -> io::Result<u64> {
    // SAFETY: all zeros is a valid value, and with this flavor the kernel writes at most its size.
    unsafe {
        let mut about: libc::rusage_info_v0 = std::mem::zeroed();
        let into = (&raw mut about).cast();
        let result = libc::proc_pid_rusage(process as c_int, libc::RUSAGE_INFO_V0, into);
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(about.ri_phys_footprint.max(about.ri_resident_size))
    }
}
