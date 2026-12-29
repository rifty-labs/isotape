//! gVisor (`runsc`) stands in for Linux: it answers system calls itself, and leaves some of what `/proc` says out.

use std::ffi::{CStr, c_char, c_int};
use std::mem::MaybeUninit;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// See [`crate::in_gvisor`].
pub(crate) fn in_gvisor() -> bool {
    let mut names = MaybeUninit::<libc::utsname>::zeroed();
    // SAFETY: the kernel writes the names of the system into the room it is given, which is as large as it has to be.
    if unsafe { libc::uname(names.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: all bytes are set, first to zero and then by the kernel, and each name ends with a zero.
    let release = unsafe { CStr::from_ptr((*names.as_ptr()).release.as_ptr()) };
    release.to_bytes().ends_with(b"-gvisor")
}

/// Where the environment lies, if it was found.
static START: AtomicUsize = AtomicUsize::new(0);
static LENGTH: AtomicUsize = AtomicUsize::new(0);
static IS_FOUND: AtomicBool = AtomicBool::new(false);

/// Where the kernel has laid the environment, by the list of variables that it gave to this program. For a system that does not say it
/// in `/proc`. The place alone is kept, no copy: that would have to be erased too.
pub(super) fn environment_at_first() -> Option<Range<usize>> {
    IS_FOUND.load(Ordering::Relaxed).then(|| {
        let start = START.load(Ordering::Relaxed);
        start..start + LENGTH.load(Ordering::Relaxed)
    })
}

/// Before `main`, and so before anybody could change a variable: then the list points to the new text, and the old one is still in memory.
///
/// # Safety
///
/// As for [`place_of`].
unsafe extern "C" fn find_environment(
    _: c_int,
    _: *const *const c_char,
    variables: *const *const c_char,
) {
    // SAFETY: the contract is the same.
    if let Some(place) = unsafe { place_of(variables) } {
        START.store(place.start, Ordering::Relaxed);
        LENGTH.store(place.len(), Ordering::Relaxed);
        IS_FOUND.store(true, Ordering::Relaxed);
    }
}

/// None if the texts do not lie one behind the other, as the kernel lays them: whoever has made that list, what is in the holes is not known.
///
/// # Safety
///
/// `variables` is a list of pointers to texts that end with a zero, with a null after the last.
unsafe fn place_of(variables: *const *const c_char) -> Option<Range<usize>> {
    let mut place: Option<Range<usize>> = None;
    let mut next = variables;
    loop {
        // SAFETY: the list has not ended yet, so there is one more pointer.
        let text = unsafe { *next };
        if text.is_null() {
            return Some(place.unwrap_or(0..0));
        }
        // SAFETY: it is a text of the list.
        let length = unsafe { CStr::from_ptr(text) }.to_bytes_with_nul().len();
        let start = text.addr();
        let place = place.get_or_insert(start..start);
        if place.end != start {
            return None;
        }
        place.end += length;
        // SAFETY: behind a text there is one more pointer, or the null.
        next = unsafe { next.add(1) };
    }
}

/// The C library calls what stands in this section before `main`, lowest number first, and those without a number last. That it gives them the
/// arguments and the variables is its own custom (glibc). Rust's standard library takes the arguments in the same way, with number 99.
#[cfg(target_env = "gnu")]
#[used]
// SAFETY: the section holds pointers to functions, and glibc calls them with these three arguments: the third is the list that the
// kernel made.
#[unsafe(link_section = ".init_array.00098")]
static BEFORE_MAIN: unsafe extern "C" fn(c_int, *const *const c_char, *const *const c_char) =
    find_environment;

#[cfg(test)]
mod tests {
    use std::ptr;

    use super::*;

    #[test]
    fn a_list_with_holes_is_not_the_kernel_s() {
        let texts = b"A=1\0B=\0hole\0C=3\0";
        let at = |place: usize| texts[place..].as_ptr().cast::<c_char>();
        let start = texts.as_ptr().addr();
        for (list, place) in [
            (&[at(0), at(4), ptr::null()][..], Some(start..start + 7)),
            (&[at(0), at(4), at(12), ptr::null()], None),
            (&[at(4), at(0), ptr::null()], None),
            (&[ptr::null()], Some(0..0)),
        ] {
            // SAFETY: each is a list of texts with a null at its end.
            assert_eq!(unsafe { place_of(list.as_ptr()) }, place);
        }
    }
}
