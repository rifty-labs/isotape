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
    let failed = |what| move |error| Unavailable::Setting { what, error };

    // SAFETY: neither call has a requirement.
    let (process, thread) = unsafe { (libc::getpid(), libc::gettid()) };
    if process != thread {
        return Err(Unavailable::NotMainThread);
    }

    // Closed to other processes first, so that they see as little as possible.
    set(libc::PR_SET_DUMPABLE, 0).map_err(failed("PR_SET_DUMPABLE"))?;
    no_core_dumps().map_err(failed("RLIMIT_CORE"))?;
    set(libc::PR_SET_PDEATHSIG, libc::SIGKILL).map_err(failed("PR_SET_PDEATHSIG"))?;

    // What needs files is read before the filter, and used after it.
    let environment = environment().map_err(Unavailable::Proc)?;
    let status = File::open("/proc/self/status").map_err(Unavailable::Proc)?;

    report::install().map_err(failed("a handler for SIGSYS"))?;
    set(libc::PR_SET_NO_NEW_PRIVS, 1).map_err(failed("PR_SET_NO_NEW_PRIVS"))?;
    install_filter(&filter::program(process))?;

    // SAFETY: the caller promises that nobody else uses the environment.
    unsafe { erase(environment) };
    // SAFETY: the caller promises that nobody else uses the other descriptors.
    unsafe { close_all_but(keep, status) }.map_err(Unavailable::Proc)
}

fn set(option: c_int, value: c_int) -> io::Result<()> {
    // SAFETY: the options used here take a number and three zeros, no pointers.
    check(unsafe {
        libc::prctl(
            option,
            c_long::from(value),
            0 as c_long,
            0 as c_long,
            0 as c_long,
        )
    })
}

fn check(result: c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// `PR_SET_DUMPABLE` prevents them as well. This one also holds should V8 or a library ever
/// turn that back on.
fn no_core_dumps() -> io::Result<()> {
    let none = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `none` is alive during the call.
    check(unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) })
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
    let size: RawFd = str::from_utf8(&text[..len])
        .ok()
        .and_then(|text| text.lines().find_map(|line| line.strip_prefix("FDSize:")))
        .and_then(|size| size.trim().parse().ok())
        .ok_or_else(|| invalid("/proc/self/status does not say how many descriptors there are"))?;
    drop(status);

    // `close_range` would do it in fewer calls, but Linux before 5.9 and older containers do
    // not have it. `poll` tells which descriptors are open, many at once.
    let all: Vec<RawFd> = (0..size).collect();
    for part in all.chunks(256) {
        let mut open: Vec<_> = part
            .iter()
            .map(|fd| libc::pollfd {
                fd: *fd,
                events: 0,
                revents: 0,
            })
            .collect();
        // SAFETY: the pointer and length describe `open`.
        if unsafe { libc::poll(open.as_mut_ptr(), open.len() as libc::nfds_t, 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        for libc::pollfd { fd, revents, .. } in open {
            let kept = keep.iter().any(|kept| kept.as_raw_fd() == fd);
            if revents & libc::POLLNVAL == 0 && !kept {
                // SAFETY: by the contract of this function nobody needs `fd`.
                unsafe { libc::close(fd) };
            }
        }
    }
    Ok(())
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
