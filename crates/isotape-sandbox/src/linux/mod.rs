#[path = "x86_64.rs"]
mod arch;
mod filter;
mod names;
mod report;

use std::ffi::{c_char, c_int, c_long};
use std::fs::File;
use std::io::{self, Read};
use std::ops::Range;
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};

use crate::Unavailable;

/// See [`crate::lock_down`].
pub(crate) unsafe fn lock_down(keep: &[BorrowedFd<'_>]) -> Result<(), Unavailable> {
    // SAFETY: the contract is the same.
    unsafe { lock(keep, false) }
}

/// See [`crate::lock_starter`].
pub(crate) unsafe fn lock_starter(keep: &[BorrowedFd<'_>]) -> Result<(), Unavailable> {
    // SAFETY: the contract is the same.
    unsafe { lock(keep, true) }
}

/// # Safety
///
/// See [`crate::lock_down`].
unsafe fn lock(keep: &[BorrowedFd<'_>], is_starter: bool) -> Result<(), Unavailable> {
    let failed = |what| move |error| Unavailable::Setting { what, error };

    // Through the thread that asks for it the kernel ties the process to its parent, below.
    // Only the main thread stays until the process ends, even if it is made to stop running.
    // SAFETY: neither call has a requirement.
    let (process, thread) = unsafe { (libc::getpid(), libc::gettid()) };
    if process != thread {
        return Err(Unavailable::NotMainThread);
    }

    // No core dump, and nothing to read for other processes of the same user.
    set(libc::PR_SET_DUMPABLE, 0).map_err(failed("PR_SET_DUMPABLE"))?;
    // The starter has to end its workers before it ends, and learns from its orders when to.
    if !is_starter {
        set(libc::PR_SET_PDEATHSIG, libc::SIGKILL).map_err(failed("PR_SET_PDEATHSIG"))?;
    }

    // What needs files is read before the filter, and used after it.
    let environment = environment().map_err(Unavailable::Proc)?;
    let status = File::open("/proc/self/status").map_err(Unavailable::Proc)?;

    // The filter of the starter answers with errors, and sends no signal.
    if !is_starter {
        report::install().map_err(failed("a handler for SIGSYS"))?;
    }
    set(libc::PR_SET_NO_NEW_PRIVS, 1).map_err(failed("PR_SET_NO_NEW_PRIVS"))?;
    install_filter(&if is_starter {
        filter::program_of_starter()
    } else {
        filter::program(process)
    })?;

    // SAFETY: the caller promises that nobody else uses the environment.
    unsafe { erase(environment) };
    // SAFETY: the caller promises that nobody else uses the other descriptors.
    unsafe { close_all_but(keep, status) }.map_err(Unavailable::Proc)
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

/// Has to run under the filter. V8's threads look into a few files when they start, which may
/// be now. Under the filter none of them can get the number of a descriptor we just closed. One
/// that is in the middle of opening a file gets it after we looked, and closes it itself.
///
/// # Safety
///
/// Nobody else needs a descriptor that is not in `keep`.
unsafe fn close_all_but(keep: &[BorrowedFd<'_>], mut status: File) -> io::Result<()> {
    // The size of the table is above every number in use. The kernel writes it when it is
    // read, not when the file is opened.
    let mut text = [0; 4096];
    let len = status.read(&mut text)?;
    // Not all of it is UTF-8: the kernel cuts the name of the process anywhere.
    let size: RawFd = text[..len]
        .split(|byte| *byte == b'\n')
        .find_map(|line| line.strip_prefix(b"FDSize:"))
        .and_then(|size| str::from_utf8(size).ok()?.trim().parse().ok())
        .ok_or_else(|| invalid("/proc/self/status does not say how many descriptors there are"))?;
    drop(status);

    let mut kept: Vec<RawFd> = keep.iter().map(AsRawFd::as_raw_fd).collect();
    kept.sort_unstable();
    let mut first = 0;
    for next in kept.into_iter().chain([size]) {
        if first < next {
            // SAFETY: by the contract of this function nobody needs these descriptors.
            unsafe { close_range(first..next) };
        }
        first = next + 1;
    }
    Ok(())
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
    let stat = &stat[..len];
    // "number (name) state ...": the name may hold anything, also brackets. The places of the
    // environment are fields 50 and 51, counted from 1; the state is field 3.
    let place = |field: usize| -> Option<usize> {
        let after_name = stat.iter().rposition(|byte| *byte == b')')? + 2;
        let rest = str::from_utf8(stat.get(after_name..)?).ok()?;
        let place = rest.split_whitespace().nth(field - 3)?.parse().ok()?;
        (place != 0).then_some(place)
    };
    match (place(50), place(51)) {
        (Some(start), Some(end)) if start <= end => Ok(start..end),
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

    // SAFETY: the kernel says that the environment it wrote for this program lies there, on
    // the stack of the main thread, and by the contract of this function nobody uses it.
    unsafe {
        environ = EMPTY.0.as_ptr();
        std::slice::from_raw_parts_mut(place.start as *mut u8, place.len()).fill(0);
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
