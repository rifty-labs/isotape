//! What the starter asks this system about a worker, and about its memory.

use std::ffi::{CStr, c_int};
use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

/// How often it looks how much memory each worker has.
pub const LOOK_WITHIN: Duration = Duration::from_millis(250);

const LEVEL: &CStr = c"kern.memorystatus_vm_pressure_level";

/// Whether something else ends a worker that takes all memory. Nothing does, so no worker may run if nobody can look.
pub const HAS_ANOTHER_BOUND: bool = false;

/// The bytes a worker may have while the machine is short of memory: half of what it has.
pub fn most_memory() -> io::Result<u64> {
    let of = |what| move |error| io::Error::other(format!("{what}: {error}"));
    let bytes: u64 = number(c"hw.memsize").map_err(of("how much memory the machine has"))?;
    memory_of(std::process::id()).map_err(of("how much memory a process has"))?;
    threads_of(std::process::id()).map_err(of("how many threads a process has"))?;
    is_short_of_memory(None).map_err(of("whether it is short of memory"))?;
    Ok(bytes / 2)
}

/// The machine is all there is here.
pub fn sees_limits() -> io::Result<()> {
    Ok(())
}

/// Whether the system has less memory than it would like: its level is 1 as long as all is well, then 2, then 4.
/// `stand_in` is a file with the level, for tests.
pub fn is_short_of_memory(stand_in: Option<&Path>) -> io::Result<bool> {
    let level: c_int = match stand_in {
        None => number(LEVEL)?,
        Some(file) => fs::read_to_string(file)?
            .parse()
            .map_err(io::Error::other)?,
    };
    Ok(level != 1)
}

/// Those the system's numbers are made of. All bytes make one.
trait Integer: Copy + Default {}
impl Integer for u64 {}
impl Integer for c_int {}

/// A number of the system's that every program may read.
fn number<T: Integer>(name: &CStr) -> io::Result<T> {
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
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    if size != size_of::<T>() {
        return Err(io::Error::other("the number has another size"));
    }
    Ok(value)
}

/// What a process has.
pub struct Held {
    /// Never None. See `linux.rs`: here a process whose first thread has ended shows what it has all the same.
    pub bytes: Option<u64>,
    pub threads: u64,
    /// Never, for the same reason.
    pub is_headless: bool,
}

pub fn held_by(process: u32) -> io::Result<Held> {
    Ok(Held {
        bytes: Some(memory_of(process)?),
        threads: match threads_of(process) {
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => 0,
            threads => threads?,
        },
        is_headless: false,
    })
}

/// ESRCH if it has ended, also if nobody has looked at that.
fn threads_of(process: u32) -> io::Result<u64> {
    const SIZE: c_int = size_of::<libc::proc_taskinfo>() as c_int;
    // SAFETY: all zeros is a valid value, and the kernel writes at most `SIZE` bytes, which is its size.
    unsafe {
        let mut about: libc::proc_taskinfo = std::mem::zeroed();
        let into = (&raw mut about).cast();
        match libc::proc_pidinfo(process as c_int, libc::PROC_PIDTASKINFO, 0, into, SIZE) {
            SIZE => u64::try_from(about.pti_threadnum).map_err(io::Error::other),
            ..=0 => Err(io::Error::last_os_error()),
            _ => Err(io::Error::other("what it has of threads has another size")),
        }
    }
}

/// The bytes a process has. One that has ended and was not looked at still has some.
///
/// Of two numbers the larger one. The first is that of the Activity Monitor, with compressed pages. A process can take
/// pages out of it, and still use them, by saying that it needs them no more (`MADV_FREE_REUSABLE`). The second counts
/// those too, but no compressed ones: no test here shows that, it would have to fill the machine. Neither has pages that
/// the process holds and cannot reach at the moment, such as those it made inaccessible.
/// And both count a page once for each place it is mapped at, such as shared bytes once for each run that reads them.
fn memory_of(process: u32) -> io::Result<u64> {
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

/// It makes no difference here: the service is told nothing about one that somebody else killed.
pub fn was_killed(_: u32) -> bool {
    false
}

/// There is no such number here. See `linux.rs`.
pub struct FirstToEnd;

impl FirstToEnd {
    pub fn new() -> io::Result<Self> {
        Ok(Self)
    }

    pub fn is_before_service(&self) -> io::Result<()> {
        Ok(())
    }

    pub fn begin(&self) -> io::Result<()> {
        Ok(())
    }

    pub fn end(&self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    #[test]
    fn a_worker_may_have_half_of_the_machine() {
        let said = Command::new("/usr/sbin/sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .unwrap();
        let bytes: u64 = String::from_utf8(said.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(super::most_memory().unwrap(), bytes / 2);
    }

    /// The starter takes that answer for "it is about to end". Any other would end the starter.
    #[test]
    fn a_process_that_is_no_more_has_no_memory_to_tell_of() {
        let mut child = Command::new("/usr/bin/true").spawn().unwrap();
        child.wait().unwrap();
        let error = super::memory_of(child.id()).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ESRCH));
    }
}
