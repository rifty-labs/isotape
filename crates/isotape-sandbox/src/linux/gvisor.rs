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

/// Before `main`, and so before the program can change a variable. A library that is loaded with it could have: see [`place_of`].
///
/// # Safety
///
/// As for [`place_of`].
unsafe extern "C" fn find_environment(
    count: c_int,
    arguments: *const *const c_char,
    variables: *const *const c_char,
) {
    // SAFETY: the contract is the same.
    if let Some(place) = unsafe { place_of(count, arguments, variables) } {
        START.store(place.start, Ordering::Relaxed);
        LENGTH.store(place.len(), Ordering::Relaxed);
        IS_FOUND.store(true, Ordering::Relaxed);
    }
}

/// None if somebody has changed a variable by the functions of the C library: then nobody knows where the rest is. The kernel lays the list right
/// behind that of the arguments, the texts right behind theirs and without holes, and behind the list a number that is not 0. Those functions
/// move the list, or put a text from elsewhere into it, or take one away and move the others up, and then a second null stands at the end.
///
/// What is written straight into the memory can go unnoticed. With a null in the middle of the list or a zero in the last text the place is too
/// short. It is too long if the zero at the end of the last text is gone, and lies elsewhere if the last argument and all texts were moved
/// together. What ran before in this process can never be known fully.
///
/// # Safety
///
/// `arguments` are the `count` arguments of this program, as the kernel has laid them. `variables` may be anything.
unsafe fn place_of(
    count: c_int,
    arguments: *const *const c_char,
    variables: *const *const c_char,
) -> Option<Range<usize>> {
    let last = usize::try_from(count).ok()?.checked_sub(1)?;
    // SAFETY: there are `count` pointers, and a null behind them.
    let mut next = unsafe { arguments.add(last + 2) };
    if variables != next {
        return None;
    }
    // SAFETY: it is one of the arguments.
    let text = unsafe { *arguments.add(last) };
    // SAFETY: each argument is a text with a zero at its end.
    let start = text.addr() + unsafe { CStr::from_ptr(text) }.to_bytes_with_nul().len();
    let mut end = start;
    loop {
        // SAFETY: this is the list that the kernel made, and it has not ended yet.
        let text = unsafe { *next };
        // SAFETY: behind each pointer of the list there is one more, or the null, and behind the null what the kernel says of the system.
        next = unsafe { next.add(1) };
        if text.is_null() {
            break;
        }
        if text.addr() != end {
            return None;
        }
        // SAFETY: it lies where the kernel has laid a text, and that ends with a zero.
        end += unsafe { CStr::from_ptr(text) }.to_bytes_with_nul().len();
    }
    // SAFETY: as above.
    let is_whole = !unsafe { *next }.is_null();
    is_whole.then_some(start..end)
}

/// The C library calls what stands in this section before `main`, lowest number first, and those without a number last. That it gives them the
/// arguments and the variables is its own custom (glibc). Rust's standard library takes the arguments in the same way, with number 99.
#[cfg(target_env = "gnu")]
#[used]
// SAFETY: the section holds pointers to functions, and glibc calls them with these three arguments: the first two are those of the kernel, the
// third is what `environ` is at that moment.
#[unsafe(link_section = ".init_array.00098")]
static BEFORE_MAIN: unsafe extern "C" fn(c_int, *const *const c_char, *const *const c_char) =
    find_environment;

#[cfg(test)]
mod tests {
    use std::ptr;

    use super::*;

    #[test]
    fn only_the_whole_list_of_the_kernel_counts() {
        let texts = b"program\0-x\0A=1\0B=\0C=3\0";
        let at = |place: usize| texts[place..].as_ptr().cast::<c_char>();
        let [program, x, a, b, c] = [0, 8, 11, 15, 18].map(at);
        let elsewhere = c"A=2".as_ptr();
        let null = ptr::null();
        // What the kernel says of the system begins with a number.
        let number = ptr::without_provenance(33);
        let place = |list: &[*const c_char], count: c_int, variables: usize| {
            let list = list.as_ptr();
            // SAFETY: each has two arguments and a null, then texts, a null and one more. `count` is no more than two.
            unsafe { place_of(count, list, list.wrapping_add(variables)) }
        };
        let start = texts.as_ptr().addr() + 11;
        let whole = [program, x, null, a, b, c, null, number];
        assert_eq!(place(&whole, 2, 3), Some(start..start + 11));
        let none = [program, x, null, null, number];
        assert_eq!(place(&none, 2, 3), Some(start..start));
        for (what, list) in [
            (
                "without the first",
                &[program, x, null, b, c, null, null][..],
            ),
            ("without one between", &[program, x, null, a, c, null, null]),
            ("without the last", &[program, x, null, a, b, null, null]),
            (
                "a hole, and one more behind",
                &[program, x, null, a, c, null, number],
            ),
            ("without any", &[program, x, null, null, null]),
            (
                "another first",
                &[program, x, null, elsewhere, b, c, null, number],
            ),
            (
                "another last",
                &[program, x, null, a, b, elsewhere, null, number],
            ),
            (
                "another one alone",
                &[program, x, null, elsewhere, null, number],
            ),
        ] {
            assert_eq!(place(list, 2, 3), None, "{what}");
        }
        assert_eq!(place(&whole, 0, 3), None, "no argument");
        assert_eq!(place(&whole, -1, 3), None, "no number of arguments");
        // With the same texts, as if the list had grown and shrunk again.
        let moved = [a, b, c, null, number];
        // SAFETY: the arguments are as above, and the other list is one too.
        let place_by_moved = unsafe { place_of(2, whole.as_ptr(), moved.as_ptr()) };
        assert_eq!(place_by_moved, None, "a list at another place");
        // SAFETY: the arguments are as above.
        let cleared = unsafe { place_of(2, whole.as_ptr(), ptr::null()) };
        assert_eq!(cleared, None, "no list at all");
    }
}
