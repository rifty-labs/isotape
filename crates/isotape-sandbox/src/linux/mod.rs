#[path = "x86_64.rs"]
mod arch;
mod filter;
mod gvisor;
mod landlock;
mod memory;
mod names;
mod report;

use std::ffi::{c_char, c_int, c_long};
use std::fs::{self, File};
use std::io::{self, Read};
use std::ops::Range;
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};

pub(crate) use gvisor::in_gvisor;
pub(crate) use memory::OwnMemory;

use crate::Unavailable;

/// See [`crate::close_inherited`].
pub(crate) unsafe fn close_inherited(keep: &[BorrowedFd<'_>]) -> Result<(), Unavailable> {
    let status = fs::read("/proc/self/status").map_err(Unavailable::Proc)?;
    // Not all of it is UTF-8: the kernel cuts the name of the process anywhere.
    let number = |name: &str| -> Result<RawFd, Unavailable> {
        status
            .split(|byte| *byte == b'\n')
            .find_map(|line| line.strip_prefix(name.as_bytes())?.strip_prefix(b":"))
            .and_then(|number| str::from_utf8(number).ok()?.trim().parse().ok())
            .ok_or_else(|| {
                let error = format!("/proc/self/status does not say {name}");
                Unavailable::Proc(io::Error::new(io::ErrorKind::InvalidData, error))
            })
    };
    // Another one may have a file open right now, and closes that number later, whoever has it then.
    if number("Threads")? != 1 {
        return Err(Unavailable::NotAlone);
    }
    // The size of the table is above every number in use.
    let size = number("FDSize")?;

    let mut kept: Vec<RawFd> = keep.iter().map(AsRawFd::as_raw_fd).collect();
    kept.sort_unstable();
    let mut first = 0;
    for next in kept.into_iter().chain([size]) {
        if first < next {
            // SAFETY: the caller promises that nobody needs these descriptors.
            unsafe { close_range(first..next) };
        }
        first = next + 1;
    }
    Ok(())
}

/// See [`crate::lock_down`].
pub(crate) unsafe fn lock_down(_kept: &[RawFd]) -> Result<OwnMemory, Unavailable> {
    let memory = OwnMemory::open().map_err(Unavailable::Proc)?;
    // SAFETY: the contract is the same.
    unsafe { lock(Some(&memory))? };
    Ok(memory)
}

/// See [`crate::lock_starter`].
pub(crate) unsafe fn lock_starter() -> Result<(), Unavailable> {
    // SAFETY: the contract is the same.
    unsafe { lock(None) }
}

/// See [`crate::lock_group_keeper`].
pub(crate) fn lock_group_keeper(folder: RawFd, socket: RawFd) -> Result<(), Unavailable> {
    let failed = |what| move |error| Unavailable::Setting { what, error };
    set(libc::PR_SET_DUMPABLE, 0).map_err(failed("PR_SET_DUMPABLE"))?;
    set(libc::PR_SET_NO_NEW_PRIVS, 1).map_err(failed("PR_SET_NO_NEW_PRIVS"))?;
    landlock::only_groups_under(folder).map_err(failed("a rule for files (Landlock)"))?;
    install_filter(&filter::program_of_group_keeper(folder, socket))
}

/// A worker brings what it reads its own memory by, the starter nothing.
///
/// # Safety
///
/// See [`crate::lock_down`].
unsafe fn lock(worker: Option<&OwnMemory>) -> Result<(), Unavailable> {
    let failed = |what| move |error| Unavailable::Setting { what, error };

    // Through the thread that asks for it the kernel ties the process to its parent, below.
    // Only the main thread stays until the process ends, even if it is made to stop running.
    // SAFETY: the call has no requirement.
    let process = unsafe { libc::getpid() };
    // Not `libc::gettid`: the C library has it only since glibc 2.30, and the worker would not start on older ones.
    // SAFETY: as above.
    let thread = unsafe { libc::syscall(libc::SYS_gettid) as libc::pid_t };
    if process != thread {
        return Err(Unavailable::NotMainThread);
    }

    // No core dump, and nothing to read for other processes of the same user.
    set(libc::PR_SET_DUMPABLE, 0).map_err(failed("PR_SET_DUMPABLE"))?;
    // The starter has to end its workers before it ends, and learns from its orders when to.
    if worker.is_some() {
        set(libc::PR_SET_PDEATHSIG, libc::SIGKILL).map_err(failed("PR_SET_PDEATHSIG"))?;
    }

    // Needs a file, so it comes before the filter.
    let environment = environment().map_err(Unavailable::Proc)?;

    // The filter of the starter answers with errors, and sends no signal.
    if worker.is_some() {
        report::install().map_err(failed("a handler for SIGSYS"))?;
    }
    set(libc::PR_SET_NO_NEW_PRIVS, 1).map_err(failed("PR_SET_NO_NEW_PRIVS"))?;
    install_filter(&match worker {
        Some(memory) => filter::program(process, memory.descriptor()),
        None => filter::program_of_starter(),
    })?;

    // SAFETY: the caller promises that nobody else uses the environment.
    unsafe { erase(environment) };
    Ok(())
}

fn set(option: c_int, value: c_int) -> io::Result<()> {
    // SAFETY: the options used here take a number and three zeros, no pointers.
    let result = unsafe {
        libc::prctl(
            option,
            c_long::from(value),
            0 as c_long,
            0 as c_long,
            0 as c_long,
        )
    };
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// # Safety
///
/// Nobody needs a descriptor of `range`, which is not empty.
unsafe fn close_range(range: Range<RawFd>) {
    // SAFETY: the call takes three numbers, and the caller answers for the descriptors.
    if unsafe { libc::syscall(libc::SYS_close_range, range.start, range.end - 1, 0) } == 0 {
        return;
    }
    // Linux before 5.9 and older containers do not have it. Asking first which ones are open
    // would not help: `poll` asks about many at once, but calls one opened with O_PATH closed.
    for fd in range {
        // SAFETY: as above. Most are not open, and the kernel says so.
        unsafe { libc::close(fd) };
    }
}

/// Where the kernel put the environment when the program started. The variables as the C
/// library sees them would not do: one that was changed since is still there in its first form.
fn environment() -> io::Result<Range<usize>> {
    // The kernel gives the line in one piece.
    let mut stat = [0; 2048];
    let len = File::open("/proc/self/stat")?.read(&mut stat)?;
    environment_by(&stat[..len], gvisor::environment_at_first())
}

/// What the kernel says goes first. `at_first` is for a system that has the two fields and says 0 there, as gVisor does.
fn environment_by(stat: &[u8], at_first: Option<Range<usize>>) -> io::Result<Range<usize>> {
    // "number (name) state ...": the name may hold anything, also brackets. The places of the
    // environment are fields 50 and 51, counted from 1; the state is field 3.
    let place = |field: usize| -> Option<usize> {
        let after_name = stat.iter().rposition(|byte| *byte == b')')? + 2;
        let rest = str::from_utf8(stat.get(after_name..)?).ok()?;
        rest.split_whitespace().nth(field - 3)?.parse().ok()
    };
    match (place(50), place(51), at_first) {
        (Some(0), Some(0), Some(at_first)) => Ok(at_first),
        (Some(start), Some(end), _) if start != 0 && start <= end => Ok(start..end),
        _ => Err(invalid(
            "/proc/self/stat does not say where the environment is",
        )),
    }
}

/// Overwrites the environment, so that it is gone for code that reads memory and not only for
/// `getenv`.
///
/// # Safety
///
/// `place` came from [`environment`], and nobody else uses the environment or a pointer into it.
unsafe fn erase(place: Range<usize>) {
    unsafe extern "C" {
        static mut environ: *const *const c_char;
    }
    struct Empty([*const c_char; 1]);
    // SAFETY: it is never written to.
    unsafe impl Sync for Empty {}
    static EMPTY: Empty = Empty([std::ptr::null()]);

    // SAFETY: by the contract of this function nobody uses it.
    unsafe { environ = EMPTY.0.as_ptr() };
    // Without any variable the place may be 0.
    if !place.is_empty() {
        // SAFETY: the environment that the kernel wrote for this program lies there, on the stack of the main thread: the kernel
        // says so, or the list of variables did that it made. By the contract of this function nobody uses it.
        unsafe { std::slice::from_raw_parts_mut(place.start as *mut u8, place.len()) }.fill(0);
    }
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

fn install_filter(program: &[libc::sock_filter]) -> Result<(), Unavailable> {
    let program = libc::sock_fprog {
        len: program.len() as u16,
        filter: program.as_ptr().cast_mut(),
    };
    // SAFETY: the kernel copies the program, which is alive and `len` steps long.
    let result = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::c_ulong::from(libc::SECCOMP_SET_MODE_FILTER),
            // For all threads of the process, or for none.
            libc::SECCOMP_FILTER_FLAG_TSYNC,
            &raw const program,
        )
    };
    match result {
        0 => Ok(()),
        // The thread that could not take over the filter.
        thread @ 1.. => Err(Unavailable::Thread(thread as u32)),
        _ => Err(Unavailable::Filter(io::Error::last_os_error())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line as the kernel writes it, with these two places.
    fn stat(start: usize, end: usize) -> String {
        let before = vec!["7"; 46].join(" ");
        format!("1 (a) b) S {before} {start} {end} 0\n")
    }

    #[test]
    fn what_the_kernel_says_of_the_environment_goes_first() {
        let by = |stat: &str, at_first| environment_by(stat.as_bytes(), at_first).ok();
        let at_first = Some(10..20);
        assert_eq!(by(&stat(4096, 8192), at_first.clone()), Some(4096..8192));
        assert_eq!(by(&stat(4096, 8192), None), Some(4096..8192));
        assert_eq!(by(&stat(0, 0), at_first.clone()), at_first);
        assert_eq!(by(&stat(0, 0), None), None);
        // Neither is what gVisor says.
        for odd in [&stat(0, 8192), &stat(8192, 4096), "1 (a) S 7 7", ""] {
            assert_eq!(by(odd, at_first.clone()), None, "{odd}");
        }
    }

    /// So both ways erase the same. On Linux it is the kernel's word that counts.
    #[test]
    fn before_main_it_lies_where_the_kernel_says() {
        let at_first = gvisor::environment_at_first();
        let stat = fs::read("/proc/self/stat").unwrap();
        let by_kernel = environment_by(&stat, None).ok();
        if in_gvisor() {
            assert!(at_first.is_some_and(|place| !place.is_empty()));
            assert_eq!(by_kernel, None, "then this file needs no other way");
        } else {
            assert!(by_kernel.is_some());
            assert_eq!(at_first, by_kernel);
        }
    }
}
