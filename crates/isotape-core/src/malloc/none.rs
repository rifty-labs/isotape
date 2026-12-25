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
pub(super) fn cache_per_thread() -> bool {
    true
}

pub(super) fn empty_cache() {}

/// No block is looked at, so nobody asks.
pub(super) fn run_around(room: usize) -> super::Run {
    super::Run {
        bytes: crate::holes::RUN,
        size: room,
    }
}

pub(super) const KEPT_BY_A_THREAD: usize = 0;
pub(super) const HELPERS_KEEP: usize = 0;
