//! A process that locks itself as a worker does, and then does one thing the rules forbid.
//!
//! The kernel ends a worker that does such a thing. Whether this macOS does it as well cannot be tried in the worker, which
//! would be gone. So `checker.rs` starts one of these for each list of the profile, and looks how it ends.

use std::arch::asm;
use std::ffi::c_int;
use std::fs::File;
use std::mem::ManuallyDrop;
use std::ops::Deref;
use std::os::fd::{BorrowedFd, FromRawFd};
use std::time::Duration;

use mach2::task::task_get_special_port;
use mach2::task_special_ports::TASK_BOOTSTRAP_PORT;
use mach2::traps::mach_task_self;

use super::{Crashes, Rules, close_inherited, failed, lock_down_by};

/// So many seconds a trial may take, which are about 20 ms. After that it ends by itself.
pub(super) const SECONDS: u32 = 10;

/// What a trial says on descriptor 1. First one of these two, behind the first the reason:
pub(super) const NOT_LOCKED: u8 = b'0';
pub(super) const LOCKED: u8 = b'1';
/// And one of these if it is still there after the forbidden act.
pub(super) const REFUSED: u8 = b'2';
pub(super) const WENT_THROUGH: u8 = b'3';
pub(super) const FAILED: u8 = b'4';

/// A forbidden act, one for each list of the profile. The profile does not name them, so what forbids them is the rule for
/// all that is not in the list. All are questions of a process about itself, and do no harm where nothing forbids them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    /// A system call.
    Call,
    /// A call to the kernel's Mach part.
    MachCall,
    /// A routine of the kernel, which is called by message.
    Routine,
}

impl Act {
    pub const ALL: [Self; 3] = [Self::Call, Self::MachCall, Self::Routine];

    /// For the arguments of a program.
    pub fn name(self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::MachCall => "mach-call",
            Self::Routine => "routine",
        }
    }

    /// The one with this [`name`](Self::name).
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|act| act.name() == name)
    }

    /// For people.
    pub(super) fn what(self) -> &'static str {
        match self {
            Self::Call => "a forbidden system call",
            Self::MachCall => "a forbidden call to the kernel's Mach part",
            Self::Routine => "a forbidden routine of the kernel",
        }
    }

    fn make(self) -> u8 {
        /// "Denied by security policy", from the kernel's `osfmk/mach/kern_return.h`.
        const KERN_DENIED: c_int = 53;

        // The first two do not go by the C library: a later one could ask in another way, and then one list would be tried
        // twice and another not at all. The third is a question that has had no other way in any version.
        let (answer, denied) = match self {
            Self::Call => {
                // The number of the process that has started this one.
                const GETPPID: i64 = 39;
                let (answer, failed) = trap(GETPPID, [0; 3]);
                (if failed { answer as c_int } else { 0 }, libc::EPERM)
            }
            Self::MachCall => {
                // `_kernelrpc_mach_port_type_trap`: which kind of right the process has to itself.
                const PORT_TYPE: i64 = -76;
                let mut kind = 0_u32;
                // SAFETY: has no requirement.
                let this = u64::from(unsafe { mach_task_self() });
                let (answer, _) = trap(PORT_TYPE, [this, this, &raw mut kind as u64]);
                (answer as c_int, KERN_DENIED)
            }
            Self::Routine => {
                let mut launchd = 0;
                // SAFETY: `launchd` is alive. The process has given up this right, so it gets none.
                let answer = unsafe {
                    task_get_special_port(mach_task_self(), TASK_BOOTSTRAP_PORT, &mut launchd)
                };
                (answer, KERN_DENIED)
            }
        };
        match answer {
            0 => WENT_THROUGH,
            answer if answer == denied => REFUSED,
            _ => FAILED,
        }
    }
}

/// Asks the kernel something, by its number. The answer, and whether it is the number of an error.
fn trap(number: i64, args: [u64; 3]) -> (u64, bool) {
    let (answer, failed): (u64, u64);
    // SAFETY: `make` passes the numbers of two questions, one without arguments and one with a place for the answer that is
    // alive. The kernel changes no other registers than these, and says by the carry flag whether it failed.
    unsafe {
        asm!(
            "svc #0x80",
            "cset {failed}, cs",
            failed = lateout(reg) failed,
            inlateout("x16") number => _,
            inlateout("x0") args[0] => answer,
            inlateout("x1") args[1] => _,
            in("x2") args[2],
            lateout("x17") _,
            options(nostack),
        );
    }
    (answer, failed == 1)
}

/// The whole life of such a process, for [`check`](super::check): locks it as a worker is locked, does `act`, and ends. Call it
/// first of all, on the main thread, and only in a process that [`check`](super::check) has started.
///
/// In one thing it differs from a worker. macOS writes a report when it ends a process for something forbidden, unless somebody
/// takes care of that, and the checker does. So a trial leaves the checker the right to hear of its end, which a worker gives
/// up as all others.
///
/// # Safety
///
/// Nothing in this process uses a descriptor, or a pointer into the environment.
pub unsafe fn try_out(act: Act) -> ! {
    end_within(SECONDS);
    // SAFETY: all three stay open to the end.
    let keep = [0, 1, 2].map(|number| unsafe { BorrowedFd::borrow_raw(number) });
    // SAFETY: the caller promises it.
    let locked = unsafe {
        close_inherited(&keep, Crashes::ToldToChecker).and_then(|()| {
            // Nobody has read from it before, or will.
            let rules = Rules::receive(ManuallyDrop::new(File::from_raw_fd(0)).deref())
                .map_err(failed("to receive the rules"))?;
            lock_down_by(&[0, 1, 2], &rules)
        })
    };
    if let Err(why) = locked {
        say(&[&[NOT_LOCKED], why.to_string().as_bytes()].concat());
        exit()
    }
    do_and_tell(act)
}

/// The part of [`try_out`] after the lock. Apart from it for tests, which put on other rules.
#[doc(hidden)]
pub fn do_and_tell(act: Act) -> ! {
    say(&[LOCKED]);
    let answer = act.make();
    // The end has always come with the answer. If it only took a moment, that would be good enough.
    std::thread::sleep(Duration::from_millis(200));
    say(&[answer]);
    exit()
}

/// Ends the process by SIGALRM after so many seconds, whatever it does then, and whatever it inherited.
#[doc(hidden)]
pub fn end_within(seconds: u32) {
    // SAFETY: the set is written before it is read, and the rest takes numbers.
    unsafe {
        let mut alarm: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut alarm);
        libc::sigaddset(&mut alarm, libc::SIGALRM);
        libc::signal(libc::SIGALRM, libc::SIG_DFL);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &alarm, std::ptr::null_mut());
        libc::alarm(seconds);
    }
}

/// If that fails, the checker sees that something is missing.
fn say(text: &[u8]) {
    // SAFETY: the text is alive during the call.
    unsafe { libc::write(1, text.as_ptr().cast(), text.len()) };
}

fn exit() -> ! {
    // SAFETY: has no requirement.
    unsafe { libc::_exit(0) }
}
