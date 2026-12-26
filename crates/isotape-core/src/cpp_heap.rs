//! Where V8 has the C++ halves of objects, such as those of `Temporal`: a range of its own beside that of the heaps, one for the process.
//!
//! V8 opens and closes it in pages, always whole ones of 128 KiB or a longer one for a single large object. Between two that are open can be a closed
//! one, so each counts for two mappings while it is open.

use std::sync::atomic::{AtomicUsize, Ordering};

use crate::{heap, mappings};

/// `kCagedHeapMaxReservationSize` in V8's `include/cppgc/internal/api-constants.h`.
const RANGE_BYTES: usize = 16 << 30;
/// The page, and what is closed behind it.
const FOR_A_PAGE: usize = 2;

/// Where the range starts, or 0. With [`IS_DOUBLE`] if twice as much was reserved there. It stays if V8 gives back the upper half.
static START: AtomicUsize = AtomicUsize::new(0);
const IS_DOUBLE: usize = 1;

/// V8 has reserved these addresses. It does so for this range when it starts: twice as many as it needs, or if it does not get them, just so many.
pub(crate) fn reserved(start: usize, len: usize) {
    let is = match len {
        _ if start == 0 => return,
        RANGE_BYTES => start,
        _ if len == 2 * RANGE_BYTES => start | IS_DOUBLE,
        _ => return,
    };
    let _ = START.compare_exchange(0, is, Ordering::Relaxed, Ordering::Relaxed);
}

/// V8 is about to give back these addresses. At its start that can be the half that it does not need, or all if they lie wrong for it: then it
/// tries again.
pub(crate) fn freed(start: usize, len: usize) {
    if len == RANGE_BYTES {
        let becomes =
            |was, is| START.compare_exchange(was, is, Ordering::Relaxed, Ordering::Relaxed);
        let _ = becomes(start | IS_DOUBLE, start + RANGE_BYTES).or_else(|_| becomes(start, 0));
    }
}

/// Whether we know where the range is, or nobody asks.
pub(crate) fn is_known() -> bool {
    !cfg!(feature = "ptrcomp") || START.load(Ordering::Relaxed) != 0
}

fn is_inside(start: usize) -> bool {
    let from = START.load(Ordering::Relaxed) & !IS_DOUBLE;
    from != 0 && (from..from + RANGE_BYTES).contains(&start)
}

/// V8 is about to open a page there. Whether it is one of this range.
pub(crate) fn opens(start: usize) -> bool {
    let is_inside = is_inside(start);
    if is_inside {
        mappings::come_for(heap::slot(), FOR_A_PAGE);
    }
    is_inside
}

/// V8 has closed the page that it had opened there, if it is one of this range.
pub(crate) fn closed(start: usize) {
    if is_inside(start) {
        mappings::go_for(heap::slot(), FOR_A_PAGE);
    }
}

#[cfg(all(test, feature = "ptrcomp", target_os = "linux"))]
mod tests {
    use super::*;
    use crate::run::tests::{evaluate, is_alone, with_webassembly};

    const PAGE_BYTES: usize = 128 * 1024;

    /// How many mappings lie in the range, and how many pages are open there.
    fn there() -> (usize, usize) {
        let from = START.load(Ordering::Relaxed) & !IS_DOUBLE;
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        let inside = maps.lines().filter_map(|line| {
            let (range, rest) = line.split_once(' ').unwrap();
            let (start, end) = range.split_once('-').unwrap();
            let [start, end] = [start, end].map(|it| usize::from_str_radix(it, 16).unwrap());
            is_inside(start).then_some((end - start, rest.starts_with("rw")))
        });
        assert_ne!(from, 0);
        inside.fold((0, 0), |(all, open), (len, is_open)| {
            (all + 1, open + if is_open { len / PAGE_BYTES } else { 0 })
        })
    }

    /// With holes between them each page that is open has a mapping, and so has what is closed behind it.
    #[test]
    fn what_is_open_of_the_range_counts() {
        if !is_alone("cpp_heap::tests::what_is_open_of_the_range_counts") {
            return;
        }
        with_webassembly(|scope, _| {
            evaluate(scope, "let all = new Array(400_000).fill(0), few = []; 0");
            scope.low_memory_notification();
            let (_, open_before) = there();
            let before = mappings::count();
            evaluate(
                scope,
                "for (let i = 0; i < all.length; i++) all[i] = new Temporal.Duration(1); 0",
            );
            let (_, full) = there();
            let counted = mappings::count() - before;
            let more = full - open_before;
            assert!(more > 100, "{more} pages");
            assert!(
                counted >= (FOR_A_PAGE * more) as isize,
                "{counted} for {more}"
            );

            evaluate(
                scope,
                "few = all.filter((_, i) => i % 3400 === 0); all = 0; 0",
            );
            for _ in 0..3 {
                scope.low_memory_notification();
            }
            let (inside, left) = there();
            assert!(left > 50 && left < full, "{left} of {full}");
            assert!(inside > left, "{inside} for {left}");
            assert!(inside <= FOR_A_PAGE * left + 2, "{inside} for {left}");
            let gone = counted - (mappings::count() - before);
            assert!(
                gone >= (FOR_A_PAGE * (full - left)) as isize,
                "{gone} for {}",
                full - left
            );
        });
    }
}
