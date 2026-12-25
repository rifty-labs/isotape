//! What a forbidden system call ends in: a line on stderr that names it, and the end of the
//! process by SIGSYS.
//!
//! The kernel has refused the call before anything here runs. So this file is about finding
//! mistakes, not about safety: a guest that owns the process may replace the handler or leave
//! it out, and gets nothing for it.
//!
//! Everything here runs inside a signal handler: no allocation, no lock, no panic.

use std::ffi::{CStr, c_char, c_int, c_long, c_void};
use std::io;

use super::{arch, names};
use crate::line::Line;

/// Files the C library, V8 and ICU look for and do well without. An answer other than "not
/// allowed" would only end the process for nothing. Anything else is reported, because a
/// library may go on with something worse: without `/dev/urandom` V8 takes its random numbers
/// from the clock and says nothing.
const DISPENSABLE: [&[u8]; 8] = [
    // How many processors there are, and how fast. V8 asks when two of its threads first want the same
    // mutex (`absl::Mutex`), and that is often after the lock. The C library before 2.34 tries all three.
    b"/sys/devices/system/cpu/",
    b"/proc/stat",
    b"/proc/cpuinfo",
    // Where the stack of the main thread ends.
    b"/proc/self/maps",
    // Whether `free` should give memory back at once.
    b"/proc/sys/vm/overcommit_memory",
    // The time zone. Without it, it is UTC.
    b"/etc",
    b"/etc/localtime",
    b"/usr/share/zoneinfo/",
];

/// The start of a SIGSYS's `siginfo_t`, which the `libc` crate does not describe.
#[repr(C)]
struct Refused {
    signal: c_int,
    errno: c_int,
    code: c_int,
    instruction: *const c_void,
    call: c_int,
    arch: u32,
}

impl Refused {
    /// One of ours. The others are a signal that someone sent, and a call in the way of another processor.
    fn is_a_call(&self) -> bool {
        self.code == SYS_SECCOMP && self.arch == arch::ARCH
    }
}

/// SIGSYS came from a filter, and not from someone who sent it.
const SYS_SECCOMP: c_int = 1;

pub(super) fn install() -> io::Result<()> {
    // SAFETY: a zeroed `sigaction` is a valid value; the fields that matter are set below.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = on_refused as *const () as usize;
    // On the thread's signal stack if it has one: the stack may be nearly full.
    action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
    // SAFETY: `on_refused` has the signature SA_SIGINFO asks for and only does what a signal
    // handler may do. `set` holds SIGSYS alone; it is written before it is read.
    unsafe {
        // No signal comes while it runs, which is a millisecond at most. Another handler could make a call that has to be
        // answered too, and that one would end the process. And the signal stack may have no room for two.
        libc::sigfillset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGSYS, &action, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
        // A signal mask survives the start of a program. If SIGSYS stayed blocked, the process
        // would end without a word.
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGSYS);
        match libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut()) {
            0 => Ok(()),
            error => Err(io::Error::from_raw_os_error(error)),
        }
    }
}

extern "C" fn on_refused(_: c_int, info: *mut libc::siginfo_t, context: *mut c_void) {
    // SAFETY: the kernel passes a `siginfo_t`, which is larger than `Refused` and starts like
    // it for this signal, and the `ucontext_t` it will restore; nothing else uses them now.
    let (refused, context) = unsafe {
        (
            &*info.cast::<Refused>(),
            &mut *context.cast::<libc::ucontext_t>(),
        )
    };
    if refused.is_a_call() {
        let arguments = arch::arguments(context);
        // SAFETY: both are from the call that this thread has made and that was refused.
        if let Some(result) = unsafe { answer(c_long::from(refused.call), arguments) } {
            return arch::answer(context, result);
        }
    }
    // SAFETY: both are what the kernel has passed to this handler.
    unsafe { name_and_die(refused, context) }
}

/// For the calls that honest libraries make and that need not end the process. None for all others.
///
/// # Safety
///
/// As for [`path_of`].
unsafe fn answer(call: c_long, arguments: [u64; 6]) -> Option<c_int> {
    // SAFETY: the caller promises the same.
    let path = unsafe { path_of(call, &arguments) };
    if path.is_some_and(is_dispensable) {
        return Some(-libc::EACCES);
    }
    // `fstat` in the C library, versions 2.33 to 2.36. Not a rule of the filter, because
    // that cannot see that the path is empty; with a path this call looks at any file.
    if call == libc::SYS_newfstatat
        && path == Some(b"")
        && arguments[3] == libc::AT_EMPTY_PATH as u64
    {
        // SAFETY: the kernel writes to where the refused call wanted the answer, and checks
        // the address.
        let fstat = || unsafe { libc::syscall(libc::SYS_fstat, arguments[0], arguments[2]) };
        return Some(result_of(fstat));
    }
    // The C library asks this way whether it writes to a terminal.
    if call == libc::SYS_ioctl && matches!(arguments[1], libc::TCGETS | TCGETS2) {
        return Some(-libc::ENOTTY);
    }
    if call == libc::SYS_futex {
        return futex_within_the_process(arguments);
    }
    None
}

/// The path that the call would have read.
///
/// # Safety
///
/// `arguments` are those of `call`, which this thread has made and which was refused, and it has not
/// gone on since.
unsafe fn path_of(call: c_long, arguments: &[u64; 6]) -> Option<&[u8]> {
    let path = arguments[arch::path_argument(call)?] as *const c_char;
    // SAFETY: the call that was refused would have read a path from there. If the pointer
    // is wrong, the process ends by SIGSEGV instead of SIGSYS.
    (!path.is_null()).then(|| unsafe { CStr::from_ptr(path) }.to_bytes())
}

/// Apart from `on_refused`, so that a call that is answered needs no room for the line, nor time to make it.
///
/// # Safety
///
/// Both are what the kernel has passed to the handler that runs on this thread.
#[cold]
#[inline(never)]
unsafe fn name_and_die(refused: &Refused, context: &libc::ucontext_t) -> ! {
    let mut line = Line::default();
    if refused.code != SYS_SECCOMP {
        line.text(b"another process sent it SIGSYS");
    } else if refused.arch != arch::ARCH {
        line.text(b"it made system call number ");
        line.number(refused.call as u64, 10);
        line.text(b" in the way of another processor (32-bit), which the sandbox forbids");
    } else {
        let call = c_long::from(refused.call);
        let arguments = arch::arguments(context);
        line.text(b"it made the system call ");
        line.text(
            names::name(call)
                .unwrap_or("without a known name")
                .as_bytes(),
        );
        line.text(b" (number ");
        line.number(refused.call as u64, 10);
        line.text(b"), which the sandbox forbids; ");
        // SAFETY: both are from the refused call, as the caller promises.
        if let Some(path) = unsafe { path_of(call, &arguments) } {
            line.text(b"path ");
            line.text(path);
            line.text(b"; ");
        }
        line.text(b"arguments");
        for argument in arguments {
            line.text(b" 0x");
            line.number(argument, 16);
        }
    }
    line.end();
    die()
}

/// Waiting and waking without the flag that says "within this process", which the filter wants. Two do so for whom that
/// makes no difference: the C++ library of V8, where threads wait for the first one to make what all of them use
/// (`__cxa_guard_acquire`), and `pthread_join`.
///
/// So this does the same with the flag. But the kernel wakes `pthread_join` without it, when the thread has ended, and
/// that does not come here. So nobody sleeps for long: whoever waits this way has to look again after each time, since
/// it may always be woken for nothing. A wait with a time limit is not among them, and is not done.
///
/// None if it is another one, or with a limit. That goes for a wait for some of the wakes only, and for a clock with a
/// plain wait or a wake: the kernel has an error for most of these, and no library that we know makes them.
fn futex_within_the_process(arguments: [u64; 6]) -> Option<c_int> {
    let [place, operation, number, limit, _, bits] = arguments;
    let moment = libc::timespec {
        tv_sec: 0,
        tv_nsec: 1_000_000,
    };
    let operation = operation as c_int;
    let is_for_any = operation & !libc::FUTEX_CLOCK_REALTIME == libc::FUTEX_WAIT_BITSET
        && bits as c_int == libc::FUTEX_BITSET_MATCH_ANY;
    let (operation, limit) = if operation == libc::FUTEX_WAKE {
        (libc::FUTEX_WAKE, std::ptr::null())
    } else if limit == 0 && (operation == libc::FUTEX_WAIT || is_for_any) {
        // Without a limit both wait for the same, and are woken by the same.
        (libc::FUTEX_WAIT, &raw const moment)
    } else {
        return None;
    };
    let operation = operation | libc::FUTEX_PRIVATE_FLAG;
    let result = result_of(|| {
        // SAFETY: the kernel checks `place`, and `moment` lives until the call is over.
        unsafe { libc::syscall(libc::SYS_futex, place, operation, number, limit) }
    });
    Some(if result == -libc::ETIMEDOUT {
        0
    } else {
        result
    })
}

/// What the kernel answers to a call: a value, or an error number below zero. Leaves `errno` as the thread had it, which
/// this handler has interrupted and which may still want to read it.
fn result_of(call: impl FnOnce() -> c_long) -> c_int {
    // SAFETY: the place is that of this thread and lives as long as it does. The C library writes there during the call, so
    // there is no reference to it.
    unsafe {
        let errno = libc::__errno_location();
        let before = errno.read();
        let result = match call() {
            -1 => -errno.read(),
            result => result as c_int,
        };
        errno.write(before);
        result
    }
}

const TCGETS2: u64 = 0x802c_542a;

fn is_dispensable(path: &[u8]) -> bool {
    DISPENSABLE.iter().any(|file| match file.last() {
        Some(b'/') => path.starts_with(file),
        _ => path == *file,
    })
}

/// Ends the process by SIGSYS, so that its parent sees why.
fn die() -> ! {
    // SAFETY: these calls take no pointers but to `set`, which is written before it is read.
    unsafe {
        libc::signal(libc::SIGSYS, libc::SIG_DFL);
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGSYS);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        // The filter forbids this too, and without a handler the kernel ends the process for it. Not by `raise` alone:
        // the filter of the process that starts workers, which a worker inherits, refuses that signal.
        libc::syscall(libc::SYS_getppid);
        // Before the filter is on, that call goes through.
        libc::raise(libc::SIGSYS);
        libc::_exit(128 + libc::SIGSYS)
    }
}
