//! Asks programs to collect their garbage when those of the process hold much together.
//!
//! V8 begins a full collection only when a program is near a limit of its own: see `--no-incremental-marking` in
//! [`V8_FLAGS`](crate::V8_FLAGS). What survived a small collection and was dropped later stays until then. That is no fault of the
//! program, and it does not matter while there is little of it.
//!
//! | | |
//! |---|---|
//! | A program grows | At the end of each of its collections, small ones too, it says what it holds: [`Garbage::collected`]. When that is [`STEP`] more, it wakes the watchdog. |
//! | All programs hold more than [`MARK`] | The watchdog asks one program, the one that can have the most garbage: [`ask_one`]. |
//! | It collects | Between two of its steps or while it waits, never while V8 asks us for memory or calls us. Then the watchdog looks again. |
//! | It sits in one long call of V8's own code | It does not hear us. After [`PATIENCE`] the next one is asked. |
//!
//! **Who can have garbage:** whoever holds more than was left after its last full collection. The difference is the most
//! that can be garbage; the program may need all of it. It is asked if that is at least [`WORTH`], and at least as much
//! as was left. So before a program is asked again it has taken that much itself. **Nobody can make a neighbour collect
//! again and again** by keeping the process full, and what this costs a program stays in proportion to what it takes.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::allocator::Budget;
use crate::run::Running;
use crate::watchdog;

const MIB: usize = 1024 * 1024;

/// What all programs of the process may hold together, heaps and buffers, before one is asked.
const MARK: usize = 64 * MIB;

/// A full collection looks at everything that is left, so it has to be worth it.
const WORTH: usize = 16 * MIB;

/// How much a program grows before the watchdog looks again.
const STEP: usize = 8 * MIB;

/// How long the others wait for one that was asked.
const PATIENCE: Duration = Duration::from_secs(1);

/// What a program holds, and what of that can be garbage. Its thread writes, the watchdog reads. The numbers guard
/// nothing, so relaxed ordering is enough for all of them.
#[derive(Default)]
pub(crate) struct Garbage {
    /// It counts its `ArrayBuffer`s here.
    buffers: OnceLock<Arc<Budget>>,
    /// On the heap after the last collection, a small one too.
    heap: AtomicUsize,
    /// The least of each since the last full collection. V8 frees buffers on a thread of its own after that.
    left_on_heap: AtomicUsize,
    left_in_buffers: AtomicUsize,
    /// What it held when it woke the watchdog.
    told: AtomicUsize,
}

impl Garbage {
    /// The program begins with `heap` bytes on its heap.
    pub(crate) fn begin(&self, heap: usize, buffers: &Arc<Budget>) {
        let _ = self.buffers.set(buffers.clone());
        self.is_left(heap);
    }

    fn is_left(&self, heap: usize) {
        let buffers = self.in_buffers();
        self.heap.store(heap, Ordering::Relaxed);
        self.left_on_heap.store(heap, Ordering::Relaxed);
        self.left_in_buffers.store(buffers, Ordering::Relaxed);
        self.told.store(heap + buffers, Ordering::Relaxed);
    }

    fn in_buffers(&self) -> usize {
        self.buffers.get().map_or(0, |buffers| buffers.used())
    }

    /// V8 has collected garbage, and `heap` bytes are on the heap now. On the thread of the program.
    pub(crate) fn collected(&self, heap: usize, is_full: bool) {
        if is_full {
            self.is_left(heap);
            // Others may have some too.
            watchdog::wake();
            return;
        }
        self.heap.store(heap, Ordering::Relaxed);
        let holds = self.holds();
        let told = self.told.load(Ordering::Relaxed);
        if holds >= told + STEP {
            self.told.store(holds, Ordering::Relaxed);
            watchdog::wake();
        } else if holds < told {
            self.told.store(holds, Ordering::Relaxed);
        }
    }

    fn holds(&self) -> usize {
        self.heap.load(Ordering::Relaxed) + self.in_buffers()
    }

    /// The most of it that can be garbage. 0 if that is not worth a full collection.
    pub(crate) fn worth(&self) -> usize {
        let more = |left: &AtomicUsize, now: usize| {
            let left = left.fetch_min(now, Ordering::Relaxed).min(now);
            (left, now - left)
        };
        let on_heap = more(&self.left_on_heap, self.heap.load(Ordering::Relaxed));
        let in_buffers = more(&self.left_in_buffers, self.in_buffers());
        let (left, garbage) = (on_heap.0 + in_buffers.0, on_heap.1 + in_buffers.1);
        if garbage >= WORTH.max(left) {
            garbage
        } else {
            0
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Asked {
    /// One was asked, or one that was asked before is still at it. Until then nobody else is.
    One(Instant),
    /// What the programs hold is not worth a collection.
    Nobody,
}

/// Whether the programs hold so much that some of it should go if it is garbage.
pub(crate) fn is_too_much(runs: &[Arc<Running>]) -> bool {
    let holds = |run: &Arc<Running>| run.control.garbage.holds();
    runs.iter().map(holds).sum::<usize>() > MARK
}

/// Asks the program that can have the most garbage to collect it. Returns at once. With no lock of V8 held.
pub(crate) fn ask_one(runs: &[Arc<Running>], now: Instant) -> Asked {
    let mut most = None;
    for run in runs {
        if run.control.is_stopped() {
            continue;
        }
        if let Some(at) = run.control.asked_at() {
            if now < at + PATIENCE {
                return Asked::One(at + PATIENCE);
            }
            continue;
        }
        let worth = run.control.garbage.worth();
        if worth > 0 && most.is_none_or(|(before, _)| worth > before) {
            most = Some((worth, run));
        }
    }
    match most {
        Some((_, run)) => {
            run.control.ask_to_collect(now);
            Asked::One(now + PATIENCE)
        }
        None => Asked::Nobody,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::Stop;
    use crate::run::tests::running;

    fn begun(heap: usize) -> (Garbage, Arc<Budget>) {
        let (garbage, buffers) = (Garbage::default(), Budget::new(usize::MAX));
        garbage.begin(heap, &buffers);
        (garbage, buffers)
    }

    #[test]
    fn a_program_is_asked_again_only_after_it_has_taken_as_much_as_was_left() {
        let (garbage, _) = begun(3 * MIB);
        garbage.collected(3 * MIB + WORTH - 1, false);
        assert_eq!(garbage.worth(), 0);
        garbage.collected(3 * MIB + WORTH, false);
        assert_eq!(garbage.worth(), WORTH);
        // It needed all of it.
        garbage.collected(100 * MIB, true);
        assert_eq!(garbage.worth(), 0);
        garbage.collected(199 * MIB, false);
        assert_eq!(garbage.worth(), 0);
        garbage.collected(200 * MIB, false);
        assert_eq!(garbage.worth(), 100 * MIB);
    }

    /// A program in one long call of V8's own code hears nothing before its end.
    #[test]
    fn whoever_does_not_hear_is_passed_over() {
        let runs = [100, 50, 20].map(|mib| {
            let (run, _) = running();
            let garbage = &run.control.garbage;
            garbage.begin(0, &Budget::new(usize::MAX));
            garbage.collected(mib * MIB, false);
            run
        });
        let asked = || runs.each_ref().map(|run| run.control.asked_at().is_some());
        let now = Instant::now();
        assert_eq!(ask_one(&runs, now), Asked::One(now + PATIENCE));
        assert_eq!(asked(), [true, false, false]);
        assert_eq!(
            ask_one(&runs, now + PATIENCE / 2),
            Asked::One(now + PATIENCE)
        );
        assert_eq!(asked(), [true, false, false]);
        let later = now + PATIENCE;
        assert_eq!(ask_one(&runs, later), Asked::One(later + PATIENCE));
        assert_eq!(asked(), [true, true, false]);
        // Whoever has to stop needs no collection.
        runs[2].control.stop(Stop::Cancelled);
        assert_eq!(ask_one(&runs, later + PATIENCE), Asked::Nobody);
        assert_eq!(asked(), [true, true, false]);
    }

    #[test]
    fn buffers_count_and_those_that_v8_frees_late_are_not_left() {
        let (garbage, buffers) = begun(2 * MIB);
        assert!(buffers.charge(60 * MIB));
        assert_eq!(garbage.worth(), 60 * MIB);
        garbage.collected(2 * MIB, true);
        assert_eq!(garbage.worth(), 0);
        // V8 frees them after the collection, on its own thread.
        buffers.release(50 * MIB);
        assert_eq!(garbage.worth(), 0);
        assert!(buffers.charge(16 * MIB));
        assert_eq!(garbage.worth(), 16 * MIB);
    }
}
