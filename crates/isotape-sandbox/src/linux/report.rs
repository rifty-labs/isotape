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

/// Files the C library, V8 and ICU look for and do well without. An answer other than "not
/// allowed" would only end the process for nothing. Anything else is reported, because a
/// library may go on with something worse: without `/dev/urandom` V8 takes its random numbers
/// from the clock and says nothing.
const DISPENSABLE: [&[u8]; 7] = [
    // How many processors there are, and how fast.
    b"/sys/devices/system/cpu/",
    b"/proc/stat",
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

/// SIGSYS came from a filter, and not from someone who sent it.
const SYS_SECCOMP: c_int = 1;

pub(super) fn install() -> io::Result<()> {
    // SAFETY: a zeroed `sigaction` is a valid value; the fields that matter are set below.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = on_refused as *const () as usize;
    // On the thread's signal stack if it has one: the stack may be nearly full.
    action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
    // SAFETY: `on_refused` has the signature SA_SIGINFO asks for and only does what a signal
    // handler may do. The set holds SIGSYS alone; it is written before it is read.
    unsafe {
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
    let call = c_long::from(refused.call);
    let mut line = Line::default();
    if refused.code != SYS_SECCOMP {
        line.text(b"another process sent it SIGSYS");
    } else if refused.arch != arch::ARCH {
        line.text(b"it made system call number ");
        line.number(refused.call as u64, 10);
        line.text(b" in the way of another processor (32-bit), which the sandbox forbids");
    } else {
        let arguments = arch::arguments(context);
        let path = arch::path_argument(call).map(|index| arguments[index] as *const c_char);
        // SAFETY: the call that was refused would have read a path from there. If the pointer
        // is wrong, the process ends by SIGSEGV instead of SIGSYS.
        let path = path
            .filter(|path| !path.is_null())
            .map(|path| unsafe { CStr::from_ptr(path) }.to_bytes());
        if path.is_some_and(is_dispensable) {
            return arch::answer(context, -libc::EACCES);
        }
        // `fstat` in the C library, versions 2.33 to 2.36. Not a rule of the filter, because
        // that cannot see that the path is empty; with a path this call looks at any file.
        if call == libc::SYS_newfstatat
            && path == Some(b"")
            && arguments[3] == libc::AT_EMPTY_PATH as u64
        {
            // SAFETY: the kernel writes to where the refused call wanted the answer, and checks
            // the address.
            let result = unsafe { libc::syscall(libc::SYS_fstat, arguments[0], arguments[2]) };
            let result = match result {
                0 => 0,
                // SAFETY: has no requirement.
                _ => -unsafe { *libc::__errno_location() },
            };
            return arch::answer(context, result);
        }
        // The C library asks this way whether it writes to a terminal.
        if call == libc::SYS_ioctl && matches!(arguments[1], libc::TCGETS | TCGETS2) {
            return arch::answer(context, -libc::ENOTTY);
        }
        line.text(b"it made the system call ");
        line.text(
            names::name(call)
                .unwrap_or("without a known name")
                .as_bytes(),
        );
        line.text(b" (number ");
        line.number(refused.call as u64, 10);
        line.text(b"), which the sandbox forbids; ");
        if let Some(path) = path {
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
        libc::raise(libc::SIGSYS);
        libc::_exit(128 + libc::SIGSYS)
    }
}

/// A line of text that needs no allocator.
struct Line {
    bytes: [u8; 512],
    len: usize,
}

impl Default for Line {
    fn default() -> Self {
        let mut line = Self {
            bytes: [0; 512],
            len: 0,
        };
        line.text(b"isotape: the worker process ends: ");
        line
    }
}

impl Line {
    /// Drops what does not fit. One byte is left for the end of the line.
    fn text(&mut self, text: &[u8]) {
        for byte in text {
            if self.len < self.bytes.len() - 1 {
                self.bytes[self.len] = if byte.is_ascii_control() { b'?' } else { *byte };
                self.len += 1;
            }
        }
    }

    fn number(&mut self, mut number: u64, base: u64) {
        let mut digits = [0; 20];
        let mut start = digits.len();
        loop {
            start -= 1;
            digits[start] = b"0123456789abcdef"[(number % base) as usize];
            number /= base;
            if number == 0 {
                break;
            }
        }
        self.text(&digits[start..]);
    }

    fn end(mut self) {
        self.bytes[self.len] = b'\n';
        let mut stderr = libc::pollfd {
            fd: libc::STDERR_FILENO,
            events: libc::POLLOUT,
            revents: 0,
        };
        // Nobody may be reading. A pipe that can be written to has room for a line this short,
        // so the write does not wait.
        // SAFETY: both calls get pointers to live memory and its length.
        unsafe {
            if libc::poll(&mut stderr, 1, 0) == 1 {
                libc::write(stderr.fd, self.bytes.as_ptr().cast(), self.len + 1);
            }
        }
    }
}
