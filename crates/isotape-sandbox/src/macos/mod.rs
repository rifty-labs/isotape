mod check;
mod checker;
mod memory;
mod ports;
mod trial;

use std::ffi::{CStr, c_char, c_int};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};

pub(crate) use memory::OwnMemory;

use crate::Unavailable;

pub use checker::{NotShown, check};
pub use trial::{Act, do_and_tell, end_within, try_out};

unsafe extern "C" {
    fn sandbox_init(profile: *const c_char, flags: u64, error: *mut *mut c_char) -> c_int;
    fn tzset();
    fn _simple_asl_get_fd() -> c_int;
    static mut bootstrap_port: libc::mach_port_t;
    static mut environ: *const *const c_char;
    fn _NSGetArgc() -> *mut c_int;
    fn _NSGetArgv() -> *mut *mut *mut c_char;
}

/// The first version of macOS the tests ran on. The profile names routines of the kernel that 15.3 does not
/// have yet, and there `sandbox_init` would fail with a reason that helps nobody.
const OLDEST: (u32, u32) = (15, 8);

const TIME_ZONE: &CStr = c"TZ=UTC";

/// Who hears from the kernel that this process crashed, or was ended for something forbidden.
#[derive(Clone, Copy)]
pub(crate) enum Crashes {
    /// Every worker. The system writes its report.
    ToldToNobody,
    /// A trial, see `trial.rs`: the one right to another process that is not given up.
    ToldToChecker,
}

/// See [`crate::close_inherited`]. Only a trial passes something else than [`Crashes::ToldToNobody`].
pub(crate) unsafe fn close_inherited(
    keep: &[BorrowedFd<'_>],
    crashes: Crashes,
) -> Result<(), Unavailable> {
    let version = version().map_err(failed("to say which version of macOS this is"))?;
    if is_too_old(&version) {
        return Err(Unavailable::TooOld(version));
    }
    // Another one may have a file or a right open right now, and gives it back later, whoever has its
    // number then.
    if threads().map_err(failed("to say how many threads there are"))? != 1 {
        return Err(Unavailable::NotAlone);
    }
    unblock_faults().map_err(failed("to take signals"))?;
    // The C library reads the file of a time zone when it is first asked for the time of day. It does so
    // now, and never again for the same zone, unless the system tells it that the file has changed: under the
    // lock reading it again would end the process. It asks to be told only if it finds the system's services,
    // so for this moment it does not.
    // SAFETY: the strings end in zero, there is no other thread, and the caller promises that nobody has a
    // pointer into the environment.
    unsafe {
        if libc::setenv(c"TZ".as_ptr(), c"UTC".as_ptr(), 1) != 0 {
            return Err(failed("to set the time zone")(io::Error::last_os_error()));
        }
        let services = bootstrap_port;
        bootstrap_port = 0;
        tzset();
        bootstrap_port = services;
    }
    ports::give_back(crashes)?;
    // SAFETY: the caller promises that nobody else uses the other descriptors.
    unsafe { close_all_but(keep) }.map_err(failed("to list the open descriptors"))
}

fn threads() -> io::Result<i32> {
    // SAFETY: all zeros is a valid value, and the kernel writes at most its size.
    unsafe {
        let mut task: libc::proc_taskinfo = std::mem::zeroed();
        let size = size_of_val(&task) as c_int;
        let into = (&raw mut task).cast();
        if libc::proc_pidinfo(libc::getpid(), libc::PROC_PIDTASKINFO, 0, into, size) != size {
            return Err(io::Error::last_os_error());
        }
        Ok(task.pti_threadnum)
    }
}

/// A program inherits which signals are blocked and which are ignored, and a thread the first of the two.
/// macOS does not end a process for such a fault: the instruction runs again, for ever. V8 ends the process
/// by such an instruction when it finds itself broken.
fn unblock_faults() -> io::Result<()> {
    // SAFETY: the set and `now` are written before they are read. A handler that is there stays: Rust has
    // one for a full stack.
    let error = unsafe {
        let mut faults: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut faults);
        for signal in [
            libc::SIGILL,
            libc::SIGTRAP,
            libc::SIGFPE,
            libc::SIGBUS,
            libc::SIGSEGV,
        ] {
            libc::sigaddset(&mut faults, signal);
            let mut now: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(signal, std::ptr::null(), &mut now) != 0 {
                return Err(io::Error::last_os_error());
            }
            if now.sa_sigaction == libc::SIG_IGN {
                libc::signal(signal, libc::SIG_DFL);
            }
        }
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &faults, std::ptr::null_mut())
    };
    match error {
        0 => Ok(()),
        error => Err(io::Error::from_raw_os_error(error)),
    }
}

/// See [`crate::lock_down`].
pub(crate) unsafe fn lock_down(kept: &[RawFd]) -> Result<OwnMemory, Unavailable> {
    // SAFETY: has no requirement.
    if unsafe { libc::pthread_main_np() } != 1 {
        return Err(Unavailable::NotMainThread);
    }
    let environment = environment()?;
    forbid_core_dumps()?;
    // The C library connects to the system's log when it first has a complaint, and leaves the connection
    // open. An owned process could write to it. The library connects only once, so it does that here, before
    // the sockets are closed: a complaint of a thread or of `sandbox_init` after that makes no new one.
    // SAFETY: the first takes nothing. The caller promises that nobody uses another socket. The library goes
    // on using the number, but only to send, and the profile answers that with an error.
    unsafe {
        _simple_asl_get_fd();
        close_other_sockets(kept)
    }
    .map_err(failed("to list the open descriptors"))?;
    install_profile()?;

    // SAFETY: the caller promises that nobody else uses the environment.
    unsafe { erase(environment) };
    ports::none_left()?;
    check::run()?;
    OwnMemory::open().map_err(failed("to say how much memory the worker has"))
}

/// See [`crate::lock_starter`]. No rules: what this process starts would inherit them, and could not lock itself.
pub(crate) unsafe fn lock_starter() -> Result<(), Unavailable> {
    let environment = environment()?;
    forbid_core_dumps()?;
    // SAFETY: the caller promises that nobody else uses the environment.
    unsafe { erase(environment) };
    Ok(())
}

/// Nor by what this process starts.
fn forbid_core_dumps() -> Result<(), Unavailable> {
    let none = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `none` is alive.
    match unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) } {
        0 => Ok(()),
        _ => Err(failed("to forbid core dumps")(io::Error::last_os_error())),
    }
}

fn failed(what: &'static str) -> impl Fn(io::Error) -> Unavailable {
    move |error| Unavailable::Setting { what, error }
}

fn version() -> io::Result<String> {
    let mut text = [0_u8; 32];
    let mut len = text.len();
    // SAFETY: the name ends in zero, and `len` is the size of `text`.
    let result = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            text.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(String::from_utf8_lossy(&text[..len])
        .trim_end_matches('\0')
        .into())
}

fn is_too_old(version: &str) -> bool {
    let mut parts = version.split('.').map(|part| part.parse().unwrap_or(0));
    let mut next = || parts.next().unwrap_or(0);
    (next(), next()) < OLDEST
}

fn install_profile() -> Result<(), Unavailable> {
    const PROFILE: &str = concat!(include_str!("profile.sb"), "\0");
    let mut error = std::ptr::null_mut();
    // SAFETY: the profile ends in zero, and `error` is alive.
    if unsafe { sandbox_init(PROFILE.as_ptr().cast(), 0, &mut error) } == 0 {
        return Ok(());
    }
    let why = if error.is_null() {
        io::Error::last_os_error().to_string()
    } else {
        // SAFETY: the system gives a text that ends in zero. The process ends soon, so nobody gives it
        // back.
        unsafe { CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned()
    };
    Err(Unavailable::Profile(why))
}

/// # Safety
///
/// Nobody uses a socket that is not in `keep`.
unsafe fn close_other_sockets(keep: &[RawFd]) -> io::Result<()> {
    for one in open_descriptors()? {
        if one.proc_fdtype == libc::PROX_FDTYPE_SOCKET as u32 && !keep.contains(&one.proc_fd) {
            // SAFETY: by the contract of this function nobody uses it.
            unsafe { libc::close(one.proc_fd) };
        }
    }
    Ok(())
}

/// # Safety
///
/// There is no other thread, and nobody needs a descriptor that is not in `keep`.
unsafe fn close_all_but(keep: &[BorrowedFd<'_>]) -> io::Result<()> {
    let keep: Vec<RawFd> = keep.iter().map(AsRawFd::as_raw_fd).collect();
    for fd in open_descriptors()?
        .iter()
        .map(|one| one.proc_fd)
        .filter(|fd| !keep.contains(fd))
    {
        // SAFETY: by the contract of this function nobody needs it.
        unsafe { libc::close(fd) };
    }
    Ok(())
}

fn open_descriptors() -> io::Result<Vec<libc::proc_fdinfo>> {
    const ONE: usize = size_of::<libc::proc_fdinfo>();
    let mut open: Vec<libc::proc_fdinfo> = Vec::with_capacity(64);
    loop {
        // SAFETY: the kernel writes at most the given number of bytes, for which there is room.
        let bytes = unsafe {
            *libc::__error() = 0;
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDLISTFDS,
                0,
                open.as_mut_ptr().cast(),
                (open.capacity() * ONE) as c_int,
            )
        };
        // 0 stands for an error, and for no descriptor at all.
        let error = io::Error::last_os_error();
        if bytes <= 0 && error.raw_os_error() != Some(0) {
            return Err(error);
        }
        let len = bytes as usize / ONE;
        if len < open.capacity() {
            // SAFETY: the kernel has written this many.
            unsafe { open.set_len(len) };
            return Ok(open);
        }
        // There may be more.
        open.reserve(2 * open.capacity());
    }
}

/// Where the kernel put the variables when the program started: behind the arguments, in front of
/// what it tells the C library. The list of the C library would not do: a variable that was changed
/// since is still there in its first form.
///
/// The kernel has written three lists of addresses in a row, each with a zero behind it: arguments,
/// variables, and its own words, `apple`. The texts lie in the same order, but the first of `apple`, the
/// path of the program, comes before all of them.
fn environment() -> Result<(*mut u8, usize), Unavailable> {
    let unknown = || Unavailable::Setting {
        what: "to say where the environment is",
        error: io::ErrorKind::InvalidData.into(),
    };
    // SAFETY: the lists are as the kernel wrote them, on the stack of the main thread, where this runs.
    // Rust and the C library do not change the first. Removing a variable moves the later ones of the
    // second forward and leaves one zero more.
    unsafe {
        let (count, list) = (*_NSGetArgc() as usize, *_NSGetArgv());
        if count == 0 {
            return Err(unknown());
        }
        let last = *list.add(count - 1);
        let start = last.add(CStr::from_ptr(last).count_bytes() + 1);
        let mut place = list.add(count + 1);
        while !(*place).is_null() {
            place = place.add(1);
        }
        while (*place).is_null() {
            place = place.add(1);
        }
        if !CStr::from_ptr(*place)
            .to_bytes()
            .starts_with(b"executable_path=")
        {
            return Err(unknown());
        }
        let end = *place.add(1);
        if end.is_null() || end < start {
            return Err(unknown());
        }
        Ok((start.cast(), end.offset_from(start) as usize))
    }
}

/// Overwrites the environment, so that it is gone for code that reads memory and for other processes,
/// which the system lets read it. The time zone stays, or the C library would look for a file.
///
/// # Safety
///
/// `place` came from [`environment`], and nobody else uses the environment or a pointer into it.
unsafe fn erase((start, len): (*mut u8, usize)) {
    struct Only([*const c_char; 2]);
    // SAFETY: it is never written to.
    unsafe impl Sync for Only {}
    static ONLY: Only = Only([TIME_ZONE.as_ptr(), std::ptr::null()]);

    // SAFETY: the kernel wrote the variables there for this program, and by the contract of this
    // function nobody uses them.
    unsafe {
        environ = ONLY.0.as_ptr();
        std::slice::from_raw_parts_mut(start, len).fill(0);
    }
}

#[cfg(test)]
mod tests {
    use super::is_too_old;

    #[test]
    fn versions_before_15_8_are_refused() {
        for old in ["15.7.9", "15.0", "15", "14.8.1", "10.16", "", "x"] {
            assert!(is_too_old(old), "{old}");
        }
        for new in ["15.8", "15.8.3", "15.10", "26.0", "27", "100.1"] {
            assert!(!is_too_old(new), "{new}");
        }
    }
}
