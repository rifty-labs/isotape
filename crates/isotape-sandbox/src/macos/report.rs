//! What a forbidden act ends in: a line on stderr that names the system call, and the end of the
//! process by SIGSYS.
//!
//! macOS sends the signal to the process and not to the thread. The main thread gets it, whichever thread
//! did it, and the other one goes on for a moment, with an error in its hands. So the line can only name
//! what the main thread was doing. The log of macOS has the right name, but only an administrator may read
//! it, which a service is often not. So the line gives the command that asks for it.
//!
//! The sandbox has refused the act before anything here runs. So this file is about finding mistakes,
//! not about safety: a guest that owns the process may replace the handler, and gets nothing for it.
//!
//! Everything here runs inside a signal handler: no allocation, no lock, no panic.

use std::ffi::{c_int, c_void};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

use super::names;
use crate::line::Line;

/// The main thread tries something forbidden to see that it is, `check.rs`.
static TRYING: AtomicBool = AtomicBool::new(false);
static REFUSED: AtomicBool = AtomicBool::new(false);

pub(super) fn install() -> io::Result<()> {
    // SAFETY: a zeroed `sigaction` is a valid value; the fields that matter are set below.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = on_refused as *const () as usize;
    // On the thread's signal stack if it has one: the stack may be nearly full.
    action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
    // SAFETY: `on_refused` has the signature SA_SIGINFO asks for and only does what a signal handler
    // may do. The set holds SIGSYS alone; it is written before it is read.
    unsafe {
        if libc::sigaction(libc::SIGSYS, &action, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
        unblock()
    }
}

/// Runs something the sandbox has to refuse, on the main thread. Whether it did.
pub(super) fn is_refused(act: impl FnOnce()) -> bool {
    REFUSED.store(false, Ordering::Relaxed);
    TRYING.store(true, Ordering::Relaxed);
    act();
    TRYING.store(false, Ordering::Relaxed);
    REFUSED.load(Ordering::Relaxed)
}

extern "C" fn on_refused(_: c_int, info: *mut libc::siginfo_t, context: *mut c_void) {
    // SAFETY: asks for a number.
    if TRYING.load(Ordering::Relaxed) && unsafe { libc::pthread_main_np() } == 1 {
        REFUSED.store(true, Ordering::Relaxed);
        return;
    }
    // SAFETY: the kernel passes both, and nothing else uses them now. `getpid` has no requirement.
    let (sender, this, registers) = unsafe {
        let context = &*context.cast::<libc::ucontext_t>();
        (
            (*info).si_pid,
            libc::getpid(),
            (*context.uc_mcontext).__ss.__x,
        )
    };
    let mut line = Line::default();
    // From the kernel it comes in the name of this process.
    if sender != this && sender != 0 {
        line.text(b"process ");
        line.number(sender as u64, 10);
        line.text(b" sent it SIGSYS");
    } else {
        line.text(b"it did something the sandbox forbids, in ");
        // A system call has its number here. A negative one is for the Mach part of the kernel.
        let call = registers[16] as i64;
        if call < 0 {
            line.text(b"a call to the kernel's Mach part");
        } else {
            line.text(b"the system call ");
            line.text(
                names::name(call as u64)
                    .unwrap_or("without a known name")
                    .as_bytes(),
            );
        }
        line.text(b" (number ");
        line.number(call.unsigned_abs(), 10);
        // What comes last may be cut off: the service shows the first 300 characters.
        line.text(b") or on another thread. macOS logged which: ");
        line.text(b"sudo log show --last 1h --predicate 'eventMessage CONTAINS \"(");
        line.number(this as u64, 10);
        line.text(b") deny\"'. Report its \"target\", see macOS in docs/api.md; arguments");
        // The first one is overwritten by the answer.
        for argument in &registers[1..6] {
            line.text(b" 0x");
            line.number(*argument, 16);
        }
    }
    line.end();
    die()
}

/// Ends the process by SIGSYS, so that its parent sees why.
fn die() -> ! {
    // SAFETY: none of these has a requirement.
    unsafe {
        libc::signal(libc::SIGSYS, libc::SIG_DFL);
        let _ = unblock();
        libc::raise(libc::SIGSYS);
        libc::_exit(128 + libc::SIGSYS)
    }
}

/// A signal mask survives the start of a program. If SIGSYS stayed blocked, a refusal would go
/// unnoticed.
///
/// # Safety
///
/// None; `unsafe` only because the calls are.
unsafe fn unblock() -> io::Result<()> {
    // SAFETY: the set is written before it is read.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGSYS);
        match libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut()) {
            0 => Ok(()),
            error => Err(io::Error::from_raw_os_error(error)),
        }
    }
}
