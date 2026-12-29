//! Where V8 has the C++ halves of objects, such as those of `Temporal`: a range of its own beside that of the heaps, one for the process.
//!
//! V8 opens and closes it in pages, always whole ones of 128 KiB or a longer one for a single large object. While one is open its bytes count
//! for the program that had V8 open it, see `malloc`.

use std::sync::atomic::{AtomicUsize, Ordering};

use crate::malloc;

/// `kCagedHeapMaxReservationSize` in V8's `include/cppgc/internal/api-constants.h`.
const RANGE_BYTES: usize = 16 << 30;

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

pub(crate) fn is_inside(start: usize) -> bool {
    let from = START.load(Ordering::Relaxed) & !IS_DOUBLE;
    from != 0 && (from..from + RANGE_BYTES).contains(&start)
}

/// V8 is about to open a page there. Whether it is one of this range.
pub(crate) fn opens(start: usize, len: usize) -> bool {
    let is_inside = is_inside(start);
    if is_inside {
        malloc::page_opens(start, len);
    }
    is_inside
}

/// V8 has closed the page that it had opened there, if it is one of this range.
pub(crate) fn closed(start: usize, len: usize) {
    if is_inside(start) {
        malloc::page_closed(start, len);
    }
}

#[cfg(all(test, feature = "ptrcomp", target_os = "linux"))]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::isolate;
    use crate::malloc::Account;
    use crate::run::tests::{evaluate, is_alone, running, with_webassembly, with_webassembly_in};

    /// `kPageSize` in V8's `src/heap/cppgc-internal/globals.h`.
    const PAGE_BYTES: usize = 128 << 10;

    /// How many pages are open in the range.
    fn open() -> usize {
        let from = START.load(Ordering::Relaxed) & !IS_DOUBLE;
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        let inside = maps.lines().filter_map(|line| {
            let (range, rest) = line.split_once(' ').unwrap();
            let (start, end) = range.split_once('-').unwrap();
            let [start, end] = [start, end].map(|it| usize::from_str_radix(it, 16).unwrap());
            is_inside(start).then_some((end - start, rest.starts_with("rw")))
        });
        assert_ne!(from, 0);
        let open = inside.filter(|&(_, is_open)| is_open);
        open.map(|(len, _)| len / PAGE_BYTES).sum()
    }

    /// Each page in full, however little is left in it.
    #[test]
    fn what_is_open_of_the_range_counts() {
        if !is_alone("cpp_heap::tests::what_is_open_of_the_range_counts") {
            return;
        }
        with_webassembly(|scope, account| {
            evaluate(scope, "let all = new Array(400_000).fill(0), few = []; 0");
            scope.low_memory_notification();
            let open_before = open();
            evaluate(
                scope,
                "for (let i = 0; i < all.length; i++) all[i] = new Temporal.Duration(1); 0",
            );
            let full = open();
            // Those from before are nobody's: V8 has opened them while it made the isolate.
            let is_charged_for = |open: usize| {
                let least = (open - open_before) * PAGE_BYTES;
                (least..=open * PAGE_BYTES).contains(&account.in_pages())
            };
            assert!(open_before <= 2, "{open_before}");
            assert!(is_charged_for(full), "{} for {full}", account.in_pages());
            let more = full - open_before;
            assert!(more > 100, "{more} pages");

            evaluate(
                scope,
                "few = all.filter((_, i) => i % 3400 === 0); all = 0; 0",
            );
            for _ in 0..3 {
                scope.low_memory_notification();
            }
            let left = open();
            assert!(left > 50 && left < full, "{left} of {full}");
            assert!(is_charged_for(left), "{} for {left}", account.in_pages());
        });
    }

    /// They are gone only after its isolate.
    #[test]
    fn a_run_with_many_pages_keeps_its_place_until_they_are_closed() {
        if !is_alone("cpp_heap::tests::a_run_with_many_pages_keeps_its_place_until_they_are_closed")
        {
            return;
        }
        with_webassembly(|scope, _| {
            let watched = isolate::watched(scope);
            assert!(!watched.is_large());
            const LEN: usize = 16 << 20;
            // V8 begins at the other end.
            let page = (START.load(Ordering::Relaxed) & !IS_DOUBLE) + RANGE_BYTES - LEN;
            assert!(opens(page, LEN));
            assert!(watched.is_large());
            closed(page, LEN);
        });
    }

    /// It hears nothing while it collects, also not that it has to stop.
    #[test]
    fn a_program_that_collects_slowly_is_asked_again_only_after_much_more() {
        if !is_alone(
            "cpp_heap::tests::a_program_that_collects_slowly_is_asked_again_only_after_much_more",
        ) {
            return;
        }
        const MIB: usize = 1 << 20;
        /// The first collection closes this one.
        static GARBAGE: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn collected(
            _: v8::UnsafeRawIsolatePtr,
            _: v8::GCType,
            _: v8::GCCallbackFlags,
            _: *mut std::ffi::c_void,
        ) {
            let page = GARBAGE.swap(0, Ordering::Relaxed);
            if page != 0 {
                closed(page, 100 * MIB);
            }
        }
        let is_asked_again = |longest: Duration| {
            let (running, _hears) = running(1);
            let control = &running.control;
            control.garbage.took(longest);
            let mut is_asked = None;
            with_webassembly_in(&running, |scope, account| {
                let full = isolate::FULL_COLLECTION;
                scope.add_gc_epilogue_callback(collected, std::ptr::null_mut(), full);
                // V8 begins at the other end.
                let end = (START.load(Ordering::Relaxed) & !IS_DOUBLE) + RANGE_BYTES;
                let [kept, garbage, more] = [200, 300, 360].map(|mib| end - mib * MIB);
                assert!(opens(kept, 200 * MIB) && opens(garbage, 100 * MIB));
                GARBAGE.store(garbage, Ordering::Relaxed);
                assert!(account.wants());
                assert!(control.ask_to_collect(Instant::now()));
                isolate::collect_if_asked(scope);
                assert!(!account.wants() && !account.is_over());
                assert!(opens(more, 60 * MIB));
                is_asked = Some(account.wants());
                closed(more, 60 * MIB);
                closed(kept, 200 * MIB);
            });
            is_asked.unwrap()
        };
        assert!(is_asked_again(Duration::ZERO));
        assert!(!is_asked_again(Duration::from_secs(1)));
    }

    /// V8 closes the last ones on its way out, maybe after the program is gone. They are none of what its tenant has left for good.
    #[test]
    fn a_page_of_an_ended_program_is_left_by_nobody() {
        if !is_alone("cpp_heap::tests::a_page_of_an_ended_program_is_left_by_nobody") {
            return;
        }
        // V8 begins at the other end.
        let page = (START.load(Ordering::Relaxed) & !IS_DOUBLE) + RANGE_BYTES - PAGE_BYTES;
        let account = Arc::new(Account::of(7));
        let program = malloc::Owner::enter(account.clone());
        assert!(opens(page, PAGE_BYTES));
        assert_eq!(account.in_pages(), PAGE_BYTES);
        let left = malloc::held_and_left();
        drop(program);
        assert_eq!(malloc::who_left_the_most(), None);
        assert_eq!(malloc::held_and_left(), left);
        closed(page, PAGE_BYTES);
        assert_eq!(account.in_pages(), 0);
        assert_eq!(Arc::strong_count(&account), 1);
    }
}
