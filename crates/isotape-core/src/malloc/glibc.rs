//! For V8 without pointer compression, whose archive takes `malloc` from the C library. A program
//! may bring its own `malloc`, which then serves the C library too: "Replacing malloc" in the
//! manual of glibc. Ours counts and passes on to glibc's, which has second names for that.
//!
//! All functions that hand out blocks are here. One that is missing would not be wrong, only not
//! counted: every block is glibc's.

use std::ffi::{c_int, c_void};
use std::ptr;

use super::{admit, allocated, freed};

unsafe extern "C" {
    fn __libc_malloc(size: usize) -> *mut c_void;
    fn __libc_calloc(count: usize, size: usize) -> *mut c_void;
    fn __libc_realloc(block: *mut c_void, size: usize) -> *mut c_void;
    fn __libc_memalign(alignment: usize, size: usize) -> *mut c_void;
    fn __libc_free(block: *mut c_void);
}

/// The linker takes our functions because this file is in use. Whether it did, the caller checks.
pub(super) fn install() -> bool {
    true
}

/// How much room the block has: what was asked for, rounded up. The same until it is freed.
pub(super) fn size(block: *mut c_void) -> usize {
    // SAFETY: the callers pass blocks that `malloc` has returned and that are not freed yet.
    unsafe { libc::malloc_usable_size(block) }
}

/// Passes a request on and counts what comes of it.
fn counted(size: usize, get: impl FnOnce() -> *mut c_void) -> *mut c_void {
    admit(size);
    let block = get();
    allocated(block);
    block
}

// SAFETY, for all of them: they do what the C standard and POSIX say, because glibc does it.

#[unsafe(no_mangle)]
unsafe extern "C" fn malloc(size: usize) -> *mut c_void {
    // SAFETY: takes any size.
    counted(size, || unsafe { __libc_malloc(size) })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn calloc(count: usize, size: usize) -> *mut c_void {
    // SAFETY: takes any sizes.
    counted(count.saturating_mul(size), || unsafe {
        __libc_calloc(count, size)
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn realloc(block: *mut c_void, len: usize) -> *mut c_void {
    // The old block and the new one may be there at the same time.
    admit(len);
    // Out of the table before another thread can get the address.
    freed(block);
    // SAFETY: what the caller promises `realloc`.
    let moved = unsafe { __libc_realloc(block, len) };
    if !moved.is_null() {
        allocated(moved);
    } else if len > 0 {
        // Nothing has changed.
        allocated(block);
    }
    moved
}

#[unsafe(no_mangle)]
unsafe extern "C" fn free(block: *mut c_void) {
    freed(block);
    // SAFETY: what the caller promises `free`.
    unsafe { __libc_free(block) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn memalign(alignment: usize, size: usize) -> *mut c_void {
    // SAFETY: takes any size, and refuses an alignment it cannot give.
    counted(size, || unsafe { __libc_memalign(alignment, size) })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn aligned_alloc(alignment: usize, size: usize) -> *mut c_void {
    // SAFETY: as `memalign`.
    unsafe { memalign(alignment, size) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn posix_memalign(
    place: *mut *mut c_void,
    alignment: usize,
    size: usize,
) -> c_int {
    if !alignment.is_power_of_two() || !alignment.is_multiple_of(size_of::<*mut c_void>()) {
        return libc::EINVAL;
    }
    // SAFETY: as `memalign`.
    let block = unsafe { memalign(alignment, size) };
    if block.is_null() {
        return libc::ENOMEM;
    }
    // SAFETY: the caller gives a place for the answer.
    unsafe { ptr::write(place, block) };
    0
}
