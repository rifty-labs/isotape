//! V8 without pointer compression takes `malloc` from the system, and there is no way yet to stand
//! before that. <https://github.com/rifty-labs/isotape/issues/30>

use std::ffi::c_void;

pub(super) fn install() -> bool {
    false
}

pub(super) fn size(_: *mut c_void) -> usize {
    0
}

pub(super) fn takes(size: usize) -> usize {
    size
}

/// The system's own business: glibc and macOS have such caches.
pub(super) fn cache_per_thread() -> bool {
    true
}

pub(super) fn empty_cache() {}

pub(crate) const KEPT_BY_A_THREAD: usize = 0;
pub(crate) const HELPERS_KEEP: usize = 0;

/// Nobody knows how the system arranges its blocks. It does not end the process when it has no more.
pub(crate) const POOL: usize = usize::MAX;
/// Any but 0: a part is counted in pieces.
pub(crate) const PIECE: usize = 1;
pub(crate) const LARGEST_BLOCK: usize = isize::MAX as usize;

pub(super) fn finds_pool() -> bool {
    true
}

pub(crate) fn pool_used() -> usize {
    0
}

pub(crate) fn pool_used_after_a_look() -> usize {
    0
}

pub(crate) fn pool_kept() -> usize {
    0
}

pub(super) fn zeroed_or_null(len: usize) -> *mut c_void {
    // SAFETY: plain use of the function of C.
    unsafe { libc::calloc(len, 1) }
}

pub(super) fn unwritten_or_null(len: usize) -> *mut c_void {
    // SAFETY: as above.
    unsafe { libc::malloc(len) }
}
