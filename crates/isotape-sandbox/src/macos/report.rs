//! What a forbidden act ends in: a line on stderr that names the system call, and the end of the
//! process by SIGSYS.
//!
//! macOS sends the signal to the process and not to the thread. So far the main thread always got it, whichever
//! thread did it, but macOS does not promise that. The one that did it goes on for a moment, with an error in its
//! hands. So the line can only name what the thread that got the signal was doing. The log of macOS has the right
//! name, but only an administrator may read it, which a service is often not. So the line gives the command that
//! asks for it.
//!
//! The sandbox has refused the act before anything here runs. So this file is about finding mistakes,
//! not about safety: a guest that owns the process may replace the handler, and gets nothing for it.
//!
//! Everything here runs inside a signal handler: no allocation, no lock, no panic.

use std::ffi::{c_int, c_void};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::names;
use crate::line::Line;

/// `check.rs` tries something forbidden to see that it is. One SIGSYS is for that and ends nothing, whichever thread gets
/// it and also if it is a little late: other threads run already, and macOS promises neither. [`has_come`] sets the bound.
static EXPECTED: AtomicBool = AtomicBool::new(false);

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

/// The next SIGSYS is for something that this process does to try the lock out. [`has_come`] has to follow.
pub(super) fn expect_one() {
    EXPECTED.store(true, Ordering::SeqCst);
}

/// Whether the expected SIGSYS is here, or comes within so many pauses of a millisecond. If not, it is expected no longer.
/// Without a clock: a question that the rules forbid would bring a signal of its own, and that would count.
pub(super) fn has_come(pauses: u32) -> bool {
    for _ in 0..pauses {
        if !EXPECTED.load(Ordering::SeqCst) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    !EXPECTED.swap(false, Ordering::SeqCst)
}

extern "C" fn on_refused(_: c_int, info: *mut libc::siginfo_t, context: *mut c_void) {
    if EXPECTED.swap(false, Ordering::SeqCst) {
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
        line.text(b") deny\"'. See macOS in docs/api.md; arguments");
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

/// For tests that expect a signal: there is one place for what is expected.
#[cfg(test)]
pub(super) static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    /// If the signal did end something, it would end this test and all others with it.
    #[test]
    fn the_signal_of_the_check_may_come_on_any_thread_and_late_but_has_to_come() {
        let _alone = ONE_AT_A_TIME.lock().unwrap();
        install().unwrap();
        let long = 60_000;
        for is_late in [false, true] {
            expect_one();
            let (go, wait) = std::sync::mpsc::channel();
            let other = std::thread::spawn(move || {
                wait.recv().unwrap();
                // SAFETY: the signal goes to this thread, and the process has the handler.
                assert_eq!(unsafe { libc::raise(libc::SIGSYS) }, 0);
            });
            if is_late {
                std::thread::scope(|threads| {
                    let waits = threads.spawn(|| has_come(long));
                    go.send(()).unwrap();
                    assert!(waits.join().unwrap());
                });
                other.join().unwrap();
            } else {
                go.send(()).unwrap();
                other.join().unwrap();
                assert!(has_come(0));
            }
        }
        expect_one();
        assert!(!has_come(1), "none came");
        assert!(
            !EXPECTED.load(Ordering::SeqCst),
            "the next one is for a mistake again"
        );
    }
}
