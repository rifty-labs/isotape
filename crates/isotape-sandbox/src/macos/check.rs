//! Tries the lock out, each time.
//!
//! Apple does not promise that a profile means the same in the next version of macOS. Too little would
//! be refused, or too much. The second is the harder one to see: without two routines of the kernel
//! (`profile.sb` names them) nothing fails, but a thread sleeps or repeats an instruction for ever. Then
//! this check does not come back either. So it runs before the worker says `hello`, and the service
//! waits for that only so long.

use std::arch::asm;
use std::ffi::{c_int, c_void};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mach2::kern_return::{KERN_SUCCESS, kern_return_t};
use mach2::port::MACH_PORT_RIGHT_SEND;
use mach2::traps::mach_task_self;

use super::ports::{mach_port_get_refs, mach_port_type};
use super::report::{expect_one, has_come};
use crate::Unavailable;

/// So many milliseconds the signal may take. It was there at once each time we looked.
const TOLD_WITHIN: u32 = 200;

/// "Denied by security policy", from the kernel's `osfmk/mach/kern_return.h`.
const KERN_DENIED: kern_return_t = 53;

pub(super) fn run() -> Result<(), Unavailable> {
    // One call of each list of the profile, and one that no rule names. So what refuses it is the rule for all that is
    // not in the list.
    is_told(
        a_file_is_refused,
        "no file can be opened, as it should be, but the signal SIGSYS that has to come with that did not come",
    )?;
    is_told(
        a_mach_call_is_refused,
        "a forbidden call to the kernel's Mach part is refused, but the signal SIGSYS that has to come with that did \
         not come",
    )?;
    is_told(
        a_routine_is_refused,
        "a forbidden routine of the kernel is refused, but the signal SIGSYS that has to come with that did not come",
    )?;
    // This one gets an error and no signal, see the profile.
    a_socket_is_refused()?;
    let works = std::thread::Builder::new()
        .spawn(|| {
            std::thread::sleep(Duration::from_millis(1));
            comes_back_from_a_fault()
        })
        .is_ok_and(|thread| thread.join().unwrap_or(false));
    if works {
        Ok(())
    } else {
        Err(Unavailable::Check(
            "a new thread could not sleep and handle a fault",
        ))
    }
}

/// That a call is refused, and that the process hears of it. `is_refused` makes the call; `silent` says that no signal came.
fn is_told(
    is_refused: impl FnOnce() -> Result<(), Unavailable>,
    silent: &'static str,
) -> Result<(), Unavailable> {
    expect_one();
    is_refused()?;
    // Without it an honest worker would go on after a call that is not in the profile, with an error that may change what
    // it does, and nobody would hear of it.
    if has_come(TOLD_WITHIN) {
        Ok(())
    } else {
        Err(Unavailable::Check(silent))
    }
}

fn a_file_is_refused() -> Result<(), Unavailable> {
    // SAFETY: the path ends in zero.
    let file = unsafe { libc::open(c"/".as_ptr(), libc::O_RDONLY) };
    is_refused(
        file,
        "a file could be opened",
        "opening a file fails, but not because it is forbidden",
    )
}

fn a_socket_is_refused() -> Result<(), Unavailable> {
    // SAFETY: takes no pointers.
    let socket = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    is_refused(
        socket,
        "a socket could be made",
        "making a socket fails, but not because it is forbidden",
    )
}

/// Asks what kind of right the process has to itself. If that is not refused it does no harm.
fn a_mach_call_is_refused() -> Result<(), Unavailable> {
    let mut kind = 0;
    // SAFETY: `kind` is alive.
    let answer = unsafe {
        let this = mach_task_self();
        mach_port_type(this, this, &mut kind)
    };
    is_denied(
        answer,
        "a forbidden call to the kernel's Mach part went through",
        "a forbidden call to the kernel's Mach part fails, but not because it is forbidden",
    )
}

/// Asks how many rights the process has to itself, by message. If that is not refused it does no harm.
fn a_routine_is_refused() -> Result<(), Unavailable> {
    let mut refs = 0;
    // SAFETY: `refs` is alive.
    let answer = unsafe {
        let this = mach_task_self();
        mach_port_get_refs(this, this, MACH_PORT_RIGHT_SEND, &mut refs)
    };
    is_denied(
        answer,
        "a forbidden routine of the kernel could be called",
        "calling a forbidden routine of the kernel fails, but not because it is forbidden",
    )
}

/// The same as [`is_refused`] for the Mach part of the kernel, which has numbers of its own.
fn is_denied(
    answer: kern_return_t,
    done: &'static str,
    other: &'static str,
) -> Result<(), Unavailable> {
    match answer {
        KERN_DENIED => Ok(()),
        KERN_SUCCESS => Err(Unavailable::Check(done)),
        _ => Err(Unavailable::Check(other)),
    }
}

/// By what the call returned. Whether SIGSYS came says nothing about that.
/// `descriptor` is what a call that makes one has just returned.
fn is_refused(
    descriptor: c_int,
    done: &'static str,
    other: &'static str,
) -> Result<(), Unavailable> {
    let error = io::Error::last_os_error();
    if descriptor != -1 {
        // SAFETY: it is new, so nobody else has it.
        unsafe { libc::close(descriptor) };
        return Err(Unavailable::Check(done));
    }
    match error.raw_os_error() {
        Some(libc::EPERM) => Ok(()),
        // Then the system went on to do it, and only this time it could not.
        _ => Err(Unavailable::Check(other)),
    }
}

static CAME: AtomicBool = AtomicBool::new(false);

/// Runs an instruction that is a fault. The kernel takes the same way as for a full stack, which the
/// core needs to survive one.
fn comes_back_from_a_fault() -> bool {
    extern "C" fn on_fault(_: c_int, _: *mut libc::siginfo_t, context: *mut c_void) {
        CAME.store(true, Ordering::Relaxed);
        // SAFETY: the kernel passes the registers it will restore, and nothing else uses them now. Go
        // on behind the instruction, which is 4 bytes long.
        unsafe {
            (*(*context.cast::<libc::ucontext_t>()).uc_mcontext)
                .__ss
                .__pc += 4
        };
    }
    // SAFETY: all zeros is a valid `sigaction`, both calls get valid ones, and the handler has the
    // signature SA_SIGINFO asks for. It continues behind the `brk`, which changes nothing else.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_fault as *const () as usize;
        action.sa_flags = libc::SA_SIGINFO;
        let mut before = std::mem::zeroed();
        if libc::sigaction(libc::SIGTRAP, &action, &mut before) != 0 {
            return false;
        }
        asm!("brk #1");
        libc::sigaction(libc::SIGTRAP, &before, std::ptr::null_mut());
    }
    CAME.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::super::report::{ONE_AT_A_TIME, install};
    use super::*;

    fn words(result: Result<(), Unavailable>) -> &'static str {
        match result {
            Ok(()) => "refused",
            Err(Unavailable::Check(what)) => what,
            Err(error) => panic!("{error}"),
        }
    }

    fn said(descriptor: c_int, error: c_int) -> &'static str {
        // SAFETY: the place is this thread's.
        unsafe { *libc::__error() = error };
        words(is_refused(descriptor, "done", "other"))
    }

    /// Nothing is refused here, because the tests have no lock.
    #[test]
    fn what_goes_through_is_found_in_each_list() {
        assert_eq!(words(a_file_is_refused()), "a file could be opened");
        assert_eq!(words(a_socket_is_refused()), "a socket could be made");
        let mach = words(a_mach_call_is_refused());
        assert_eq!(
            mach,
            "a forbidden call to the kernel's Mach part went through"
        );
        let routine = words(a_routine_is_refused());
        assert_eq!(routine, "a forbidden routine of the kernel could be called");
        assert_eq!(words(is_denied(KERN_DENIED, "done", "other")), "refused");
        assert_eq!(words(is_denied(4, "done", "other")), "other");
    }

    /// macOS cannot be told to refuse without the signal, so the test takes the place of the call.
    #[test]
    fn a_refusal_without_the_signal_is_not_enough() {
        let _alone = ONE_AT_A_TIME.lock().unwrap();
        install().unwrap();
        assert_eq!(words(is_told(|| Ok(()), "silent")), "silent");
        let raises = || {
            // SAFETY: the process has the handler, and the signal is expected.
            assert_eq!(unsafe { libc::raise(libc::SIGSYS) }, 0);
            Ok(())
        };
        assert_eq!(words(is_told(raises, "silent")), "refused");
    }

    #[test]
    fn what_the_call_returned_decides() {
        assert_eq!(said(-1, libc::EPERM), "refused");
        assert_eq!(said(-1, libc::ENOENT), "other");
        assert_eq!(said(-1, libc::EMFILE), "other");
        // SAFETY: the path ends in zero.
        let open = unsafe { libc::open(c"/".as_ptr(), libc::O_RDONLY) };
        // An old error does not count.
        assert_eq!(said(open, libc::EPERM), "done");
    }
}
