//! The end of a thread's stack.

use std::cell::Cell;
use std::ffi::c_void;
use std::io;
use std::sync::OnceLock;

use super::system::{self, FAULTS};

/// How much of the low end of a stack [`guard_stack`] closes. The one page that a thread has by
/// default is not enough: a function of V8 with a large frame could step over it, into memory of
/// others.
const CLOSED_BYTES: usize = 256 * 1024;

/// Below the closed part, for the handler: at the end of a stack there is no room for it.
const HANDLER_BYTES: usize = 64 * 1024;

thread_local! {
    /// Where the closed part of this thread's stack begins. 0: it has none.
    static CLOSED: Cell<usize> = const { Cell::new(0) };
    /// See [`lost_at_zero`].
    static IS_LOST_AT_ZERO: Cell<bool> = const { Cell::new(false) };
}

struct Overflow {
    at_the_end: fn(),
    at_zero: fn(),
    /// What the process did about each of [`FAULTS`] before.
    before: [libc::sigaction; FAULTS.len()],
}

static OVERFLOW: OnceLock<Overflow> = OnceLock::new();

/// From now on a thread with a [guarded stack](guard_stack) that comes to its end calls `at_the_end`
/// and then sleeps for ever, whatever it had begun. Without this the process ends.
///
/// So does a thread that touches memory near address 0 inside [`lost_at_zero`], with `at_zero`.
///
/// Both run in a signal handler. The thread may have been inside `malloc` or hold any lock,
/// so they must not allocate and must not take one.
pub(crate) fn catch_overflows(at_the_end: fn(), at_zero: fn()) -> io::Result<()> {
    // SAFETY: all zeros is a valid `sigaction`, and both calls get valid ones.
    unsafe {
        let mut before: [libc::sigaction; FAULTS.len()] = std::mem::zeroed();
        for (signal, before) in FAULTS.into_iter().zip(&mut before) {
            if libc::sigaction(signal, std::ptr::null(), before) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let overflow = Overflow {
            at_the_end,
            at_zero,
            before,
        };
        if OVERFLOW.set(overflow).is_err() {
            return Ok(());
        }
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_fault as *const () as usize;
        action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
        libc::sigemptyset(&mut action.sa_mask);
        for signal in FAULTS {
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

extern "C" fn on_fault(signal: libc::c_int, info: *mut libc::siginfo_t, _: *mut c_void) {
    let Some(overflow) = OVERFLOW.get() else {
        return;
    };
    // SAFETY: the kernel passes a valid `info`, and each of `FAULTS` has an address in it.
    let (address, code) = unsafe { ((*info).si_addr() as usize, (*info).si_code) };
    let closed = CLOSED.get();
    let is_full = closed != 0 && (closed..closed + CLOSED_BYTES).contains(&address);
    // For an address that cannot exist, x86 gives 0 and another reason. That is no null pointer.
    let is_at_zero = address < NEAR_ZERO && code == SEGV_MAPERR;
    if !is_full && !(IS_LOST_AT_ZERO.get() && is_at_zero) {
        // Not ours. The same instruction runs again, and whoever was there before hears of it.
        for (fault, before) in FAULTS.iter().zip(&overflow.before) {
            if *fault == signal {
                // SAFETY: `before` is what `sigaction` gave us.
                unsafe { libc::sigaction(signal, before, std::ptr::null_mut()) };
            }
        }
        return;
    }
    if is_full {
        (overflow.at_the_end)();
    } else {
        (overflow.at_zero)();
    }
    loop {
        let long = libc::timespec {
            tv_sec: 1 << 30,
            tv_nsec: 0,
        };
        // SAFETY: `long` is valid, and nobody asks how much is left.
        unsafe { libc::nanosleep(&long, std::ptr::null_mut()) };
    }
}

/// Nothing is mapped there. The crate `libc` does not have it; Linux and macOS have the same number.
const SEGV_MAPERR: libc::c_int = 1;

/// No system lets a process use these addresses unless it asks for them, and nobody here does.
const NEAR_ZERO: usize = 4096;

/// Runs `body`. If this thread, which has a [guarded stack](guard_stack), touches memory near address 0 in
/// it, it is lost as at the end of its stack. Only for a `body` that runs no code of a program: there such a
/// fault is a bug in V8, and the process must end.
pub(crate) fn lost_at_zero<R>(body: impl FnOnce() -> R) -> R {
    IS_LOST_AT_ZERO.set(true);
    let result = body();
    IS_LOST_AT_ZERO.set(false);
    result
}

/// Makes this thread one that [`catch_overflows`] covers.
///
/// The thread must never end: the C library gives its stack to another one then, closed part and
/// all. And its stack must be much larger than what this takes from it.
pub(crate) fn guard_stack() -> io::Result<()> {
    let (low, size) = system::own_stack()?;
    assert!(size > 4 * (HANDLER_BYTES + CLOSED_BYTES), "a small stack");
    // SAFETY: only asks for a number.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    // The C library's own guard is a page, and some versions count it as part of the stack.
    let handler = low.wrapping_byte_add(page - low as usize % page);
    let closed = handler.wrapping_byte_add(HANDLER_BYTES);
    // SAFETY: this is the end of our own stack, much deeper than we are, so nothing is there, and
    // it stays there because the thread never ends.
    unsafe {
        if libc::mprotect(closed, CLOSED_BYTES, libc::PROT_NONE) != 0 {
            return Err(io::Error::last_os_error());
        }
        let stack = libc::stack_t {
            ss_sp: handler,
            ss_flags: 0,
            ss_size: HANDLER_BYTES,
        };
        if libc::sigaltstack(&stack, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
        // Whoever started this process may have blocked them. The kernel ends the process then.
        let mut signals = std::mem::zeroed();
        libc::sigemptyset(&mut signals);
        for signal in FAULTS {
            libc::sigaddset(&mut signals, signal);
        }
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &signals, std::ptr::null_mut());
    }
    CLOSED.set(closed as usize);
    Ok(())
}

/// How far this thread, which has a [guarded stack](guard_stack), is from its end.
#[cfg(test)]
pub(crate) fn stack_left() -> usize {
    let here = 0_u8;
    (&raw const here as usize).saturating_sub(CLOSED.get() + CLOSED_BYTES)
}
