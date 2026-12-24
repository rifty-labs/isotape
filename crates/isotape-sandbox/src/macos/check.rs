//! Tries the lock out, each time.
//!
//! Apple does not promise that a profile means the same in the next version of macOS. Too little would
//! be refused, or too much. The second is the harder one to see: without two routines of the kernel
//! (`profile.sb` names them) nothing fails, but a thread sleeps or repeats an instruction for ever. Then
//! this check does not come back either. So it runs before the worker says `hello`, and the service
//! waits for that only so long.

use std::arch::asm;
use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::report::is_refused;
use crate::Unavailable;

pub(super) fn run() -> Result<(), Unavailable> {
    // SAFETY: the path ends in zero. A descriptor would only stay open until the process ends, and it
    // ends if there is one.
    if !is_refused(|| unsafe {
        libc::open(c"/".as_ptr(), libc::O_RDONLY);
    }) {
        return Err(Unavailable::Check("a file could be opened"));
    }
    // This one gets an error and no signal, see the profile.
    // SAFETY: takes no pointers. If there is a socket, the process ends.
    let socket = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    let error = std::io::Error::last_os_error();
    if socket != -1 || error.raw_os_error() != Some(libc::EPERM) {
        return Err(Unavailable::Check("a socket could be made"));
    }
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
