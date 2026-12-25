//! What C code in this process prints.

use std::sync::OnceLock;

use super::system;

/// What becomes of a thread of C code that printed something.
pub(crate) enum Printer {
    GoesOn,
    /// It goes on with this.
    IsLost(fn() -> !),
}

static READER: OnceLock<fn(&[u8]) -> Printer> = OnceLock::new();

/// Gives what C code in this process prints to its `stdout` and `stderr` to `printed` and to nobody
/// else. A long text may come in pieces, or only its beginning. Rust's own `print` and `eprint` go to the
/// descriptors and are not affected.
///
/// # Safety
///
/// No other thread prints through C while this runs.
pub(crate) unsafe fn take_c_output(printed: fn(&[u8]) -> Printer) {
    if READER.set(printed).is_ok() {
        // SAFETY: the caller promises the same.
        unsafe { system::replace_c_streams() };
    }
}

/// `text` was printed to `stream`.
///
/// # Safety
///
/// `stream` is open, and this thread has its lock because it is printing to it.
pub(super) unsafe fn take(stream: *mut libc::FILE, text: &[u8]) {
    unsafe extern "C" {
        fn funlockfile(stream: *mut libc::FILE);
    }
    if let Some(printed) = READER.get()
        && let Printer::IsLost(lose) = printed(text)
    {
        // The function that prints will never give the lock of the stream back. Without this no other
        // thread could say anything any more.
        // SAFETY: this thread has the lock, and nothing here uses the stream afterwards.
        unsafe { funlockfile(stream) };
        lose();
    }
}
