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

use crate::Unavailable;

pub(super) fn run() -> Result<(), Unavailable> {
    // Of the acts that are forbidden this one only gets an error. The others would end this process: `checker.rs` has tried
    // them out before.
    a_socket_is_refused()?;
    let works = std::thread::Builder::new()
        .spawn(|| {
            // As short as it can be: macOS lets a sleep of 1 ms take up to 5. The routine of the kernel is the same.
            std::thread::sleep(Duration::from_micros(1));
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

fn a_socket_is_refused() -> Result<(), Unavailable> {
    // SAFETY: takes no pointers.
    let socket = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    is_refused(
        socket,
        "a socket could be made",
        "making a socket fails, but not because it is forbidden",
    )
}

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
