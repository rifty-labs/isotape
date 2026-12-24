//! V8 without pointer compression takes `malloc` from the system, and there is no way yet to stand
//! before that. <https://github.com/rifty-labs/isotape/issues/30>

use std::ffi::c_void;

pub(super) fn install() -> bool {
    false
}

pub(super) fn size(_: *mut c_void) -> usize {
    0
}

/// The system's own business: glibc and macOS have such caches.
pub(super) fn has_thread_caches() -> bool {
    true
}
