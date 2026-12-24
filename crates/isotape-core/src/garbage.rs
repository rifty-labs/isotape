//! Asks programs to collect their garbage when those of their tenant hold much together.
//!
//! V8 begins a full collection only when a program is near a limit of its own: see `--no-incremental-marking` in
//! [`V8_FLAGS`](crate::V8_FLAGS). What survived a small collection and was dropped later stays until then. That is no fault of the
//! program, and it does not matter while there is little of it.
//!
//! | | |
//! |---|---|
//! | A program grows | At the end of each of its collections, small ones too, and before it waits, it says what it holds: [`Garbage::collected`], [`Garbage::tell`]. When that is [`STEP`] more, it wakes the watchdog. |
//! | The programs of a tenant hold more than [`MARK`] | The watchdog asks one of them, the one that can have the most garbage: [`ask`]. |
//! | It collects | Between two of its steps or while it waits, never inside V8's calls to our allocator or to what it calls around a collection. Then the watchdog looks again. |
//! | It sits in one long call of V8's own code | It does not hear us. After [`PATIENCE`] the next one of the tenant is asked. |
//!
//! **Who can have garbage:** whoever holds more than was left after its last full collection, or later if it was less
//! then. The difference is the most that can be garbage; the program may need all of it. It is asked if that is at least
//! [`WORTH`], and at least as much as was left. So before a program is asked again it has taken that much itself, and
//! what this costs it stays in proportion to what it takes. One with more than [`LARGEST`] on its heap is not asked,
//! nor one whose last full collection was [`SLOW`].
//!
//! **Each tenant by itself:** with one [`MARK`] for the process, a tenant that holds much and only waits would make every
//! neighbour collect for as long as that works.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::allocator::Budget;
use crate::run::Running;
use crate::watchdog;

const MIB: usize = 1024 * 1024;

/// What the programs of a tenant may hold together, heaps and buffers, before one is asked.
const MARK: usize = 64 * MIB;

/// A full collection looks at everything that is left, so it has to be worth it.
const WORTH: usize = 16 * MIB;

/// The largest heap whose program is asked. A program that is told to stop hears it only after the collections, and among
/// strangers it is lost, with the process, if that takes [`STOP_GRACE`](crate::control::STOP_GRACE). An example, from the slowest
/// of GitHub's runners: a heap of 126 MiB that is one long chain took up to 334 ms, one of 252 MiB 685, and with 476 some were
/// lost.
const LARGEST: usize = 128 * MIB;

/// Size is not all: how long a collection takes goes by what is on the heap too. Whoever's last one took longer is not
/// asked again, and isotape has it collect at least twice. By the clock on the wall, as the grace after a stop: the program also
/// waits for threads of V8. So one that comes too late for that can do so once.
const SLOW: Duration = Duration::from_millis(200);

/// How much a program grows before the watchdog looks again.
const STEP: usize = 8 * MIB;

/// How long the others of the tenant wait for one that was asked.
const PATIENCE: Duration = Duration::from_secs(1);

/// What a program holds, and what of that can be garbage. Its thread writes. The watchdog reads, and lowers what
/// was left. If both do so at once, one collection too many can come of it. The numbers guard nothing else, so relaxed
/// ordering is enough for all of them.
#[derive(Default)]
pub(crate) struct Garbage {
    /// It counts its `ArrayBuffer`s here.
    buffers: OnceLock<Arc<Budget>>,
    /// On the heap after the last collection, a small one too.
    heap: AtomicUsize,
    /// What was left after the last full collection, or the least that was seen since. V8 frees buffers on a thread of its
    /// own after a collection.
    left: AtomicUsize,
    /// Its last full collection was [`SLOW`].
    is_slow: AtomicBool,
    /// What it held when it woke the watchdog, or less if it has held less and `has_told` is not set.
    told: AtomicUsize,
    /// It has woken the watchdog since its last collection, a small one too. A program that takes buffers and gives them back
    /// itself would wake it each time, and nobody would pay for that.
    has_told: AtomicBool,
}

impl Garbage {
    /// The program begins with `heap` bytes on its heap.
    pub(crate) fn begin(&self, heap: usize, buffers: &Arc<Budget>) {
        let _ = self.buffers.set(buffers.clone());
        self.is_left(heap);
    }

    fn is_left(&self, heap: usize) {
        self.heap.store(heap, Ordering::Relaxed);
        let holds = self.holds();
        self.left.store(holds, Ordering::Relaxed);
        self.told.store(holds, Ordering::Relaxed);
    }

    fn in_buffers(&self) -> usize {
        self.buffers.get().map_or(0, |buffers| buffers.used())
    }

    /// V8 has collected garbage, and `heap` bytes are on the heap now. `full` is how long it took, if it was a full
    /// collection. On the thread of the program.
    pub(crate) fn collected(&self, heap: usize, full: Option<Duration>) {
        self.has_told.store(false, Ordering::Relaxed);
        if let Some(took) = full {
            self.is_slow.store(took > SLOW, Ordering::Relaxed);
            self.is_left(heap);
            // Others may have some too.
            watchdog::wake();
            return;
        }
        self.heap.store(heap, Ordering::Relaxed);
        self.tell();
    }

    /// `heap` bytes can be on the heap now, though V8 has collected nothing.
    pub(crate) fn grown(&self, heap: usize) {
        self.heap.store(heap, Ordering::Relaxed);
    }

    /// Wakes the watchdog if the program holds much more than when it last did. Also for before it waits: it may hold
    /// buffers for which V8 has collected nothing yet. On its thread.
    pub(crate) fn tell(&self) {
        if self.has_news() {
            watchdog::wake();
        }
    }

    fn has_news(&self) -> bool {
        let holds = self.holds();
        self.left.fetch_min(holds, Ordering::Relaxed);
        let told = self.told.load(Ordering::Relaxed);
        let has = holds >= told + STEP;
        if has {
            self.has_told.store(true, Ordering::Relaxed);
        }
        if has || holds < told && !self.has_told.load(Ordering::Relaxed) {
            self.told.store(holds, Ordering::Relaxed);
        }
        has
    }

    fn holds(&self) -> usize {
        self.heap.load(Ordering::Relaxed) + self.in_buffers()
    }

    /// The most of it that can be garbage. 0 if that is not worth a full collection, or one could take too long.
    pub(crate) fn worth(&self) -> usize {
        let holds = self.holds();
        let left = self.left.fetch_min(holds, Ordering::Relaxed).min(holds);
        let garbage = holds - left;
        let is_long =
            self.heap.load(Ordering::Relaxed) > LARGEST || self.is_slow.load(Ordering::Relaxed);
        if garbage >= WORTH.max(left) && !is_long {
            garbage
        } else {
            0
        }
    }
}

/// Whether `runs` hold so much that some of it should go if it is garbage. If those of all tenants together do not, those
/// of none do.
pub(crate) fn is_too_much(runs: &[Arc<Running>]) -> bool {
    let holds = |run: &Arc<Running>| run.control.garbage.holds();
    runs.iter().map(holds).sum::<usize>() > MARK
}

/// Of each tenant whose programs hold too much, asks the one that can have the most garbage to collect it. Returns at
/// once, with when to look again. With no lock of V8 held.
pub(crate) fn ask(mut runs: Vec<Arc<Running>>, now: Instant) -> Option<Instant> {
    runs.sort_by_key(|run| run.tenant());
    runs.chunk_by(|one, next| one.tenant() == next.tenant())
        .filter(|runs| is_too_much(runs))
        .filter_map(|runs| ask_one(runs, now))
        .min()
}

/// Until when nobody else of the tenant is asked. `None` if what the programs hold is not worth a collection.
fn ask_one(runs: &[Arc<Running>], now: Instant) -> Option<Instant> {
    let mut most = None;
    for run in runs {
        if run.control.is_stopped() {
            continue;
        }
        if let Some(at) = run.control.asked_at() {
            if now < at + PATIENCE {
                return Some(at + PATIENCE);
            }
            continue;
        }
        let worth = run.control.garbage.worth();
        if worth > 0 && most.is_none_or(|(before, _)| worth > before) {
            most = Some((worth, run));
        }
    }
    let (_, run) = most?;
    run.control.ask_to_collect(now);
    Some(now + PATIENCE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::Stop;
    use crate::run::tests::running;

    const QUICK: Option<Duration> = Some(SLOW);

    fn begun(heap: usize) -> (Garbage, Arc<Budget>) {
        let (garbage, buffers) = (Garbage::default(), Budget::new(usize::MAX));
        garbage.begin(heap, &buffers);
        (garbage, buffers)
    }

    fn holding(tenant: u32, mib: usize) -> Arc<Running> {
        let (run, _) = running(tenant);
        let garbage = &run.control.garbage;
        garbage.begin(0, &Budget::new(usize::MAX));
        garbage.collected(mib * MIB, None);
        run
    }

    #[test]
    fn a_program_is_asked_again_only_after_it_has_taken_as_much_as_was_left() {
        let (garbage, _) = begun(3 * MIB);
        garbage.collected(3 * MIB + WORTH - 1, None);
        assert_eq!(garbage.worth(), 0);
        garbage.collected(3 * MIB + WORTH, None);
        assert_eq!(garbage.worth(), WORTH);
        // It needed all of it.
        garbage.collected(60 * MIB, QUICK);
        assert_eq!(garbage.worth(), 0);
        garbage.collected(119 * MIB, None);
        assert_eq!(garbage.worth(), 0);
        garbage.collected(120 * MIB, None);
        assert_eq!(garbage.worth(), 60 * MIB);
    }

    /// Buffers take V8 no time, however large they are.
    #[test]
    fn a_program_with_a_large_heap_is_not_asked() {
        let (garbage, buffers) = begun(MIB);
        assert!(buffers.charge(1000 * MIB));
        garbage.collected(LARGEST, None);
        assert_eq!(garbage.worth(), 1127 * MIB);
        garbage.collected(LARGEST + 1, None);
        assert_eq!(garbage.worth(), 0);
    }

    #[test]
    fn whoever_was_slow_is_not_asked_again() {
        let (garbage, buffers) = begun(MIB);
        garbage.collected(MIB, Some(SLOW + Duration::from_nanos(1)));
        assert!(buffers.charge(1000 * MIB));
        assert_eq!(garbage.worth(), 0);
        garbage.collected(2 * MIB, None);
        assert_eq!(garbage.worth(), 0);
        // V8 has done so of its own accord.
        buffers.release(1000 * MIB);
        garbage.collected(MIB, QUICK);
        assert!(buffers.charge(1000 * MIB));
        assert_eq!(garbage.worth(), 1000 * MIB);
    }

    #[test]
    fn whoever_takes_and_gives_back_tells_that_once_until_it_collects() {
        let (garbage, buffers) = begun(0);
        let swing = || {
            assert!(buffers.charge(STEP));
            let has_news = garbage.has_news();
            buffers.release(STEP);
            has_news || garbage.has_news()
        };
        assert_eq!([swing(), swing(), swing()], [true, false, false]);
        assert!(buffers.charge(2 * STEP));
        assert!(garbage.has_news());
        buffers.release(2 * STEP);
        garbage.collected(0, None);
        assert_eq!([swing(), swing()], [true, false]);
        // V8 frees buffers late after a full collection. What comes instead of them is news.
        assert!(buffers.charge(4 * STEP));
        garbage.collected(0, QUICK);
        buffers.release(4 * STEP);
        assert!(!garbage.has_news());
        assert_eq!([swing(), swing()], [true, false]);
    }

    /// A program in one long call of V8's own code hears nothing before its end.
    #[test]
    fn whoever_does_not_hear_is_passed_over() {
        let runs = [100, 50, 20].map(|mib| holding(1, mib));
        let asked = || runs.each_ref().map(|run| run.control.asked_at().is_some());
        let now = Instant::now();
        assert_eq!(ask_one(&runs, now), Some(now + PATIENCE));
        assert_eq!(asked(), [true, false, false]);
        assert_eq!(ask_one(&runs, now + PATIENCE / 2), Some(now + PATIENCE));
        assert_eq!(asked(), [true, false, false]);
        let later = now + PATIENCE;
        assert_eq!(ask_one(&runs, later), Some(later + PATIENCE));
        assert_eq!(asked(), [true, true, false]);
        // Whoever has to stop needs no collection.
        runs[2].control.stop(Stop::Cancelled);
        assert_eq!(ask_one(&runs, later + PATIENCE), None);
        assert_eq!(asked(), [true, true, false]);
        // Nor does one that was asked before it had to.
        runs[1].control.stop(Stop::Cancelled);
        assert_eq!(asked(), [true, false, false]);
    }

    /// Neither what a tenant holds nor how long it does not hear is a matter of its neighbours.
    #[test]
    fn each_tenant_is_looked_at_by_itself() {
        let runs = [(1, 100), (2, 60), (1, 90), (3, 70)].map(|(tenant, mib)| holding(tenant, mib));
        let asked = || runs.each_ref().map(|run| run.control.asked_at().is_some());
        let now = Instant::now();
        assert_eq!(ask(runs.to_vec(), now), Some(now + PATIENCE));
        assert_eq!(asked(), [true, false, false, true]);
    }

    #[test]
    fn buffers_count_and_those_that_v8_frees_late_are_not_left() {
        let (garbage, buffers) = begun(2 * MIB);
        assert!(buffers.charge(60 * MIB));
        assert_eq!(garbage.worth(), 60 * MIB);
        garbage.collected(2 * MIB, QUICK);
        assert_eq!(garbage.worth(), 0);
        // V8 frees them after the collection, on its own thread.
        buffers.release(50 * MIB);
        assert_eq!(garbage.worth(), 0);
        assert!(buffers.charge(16 * MIB));
        assert_eq!(garbage.worth(), 16 * MIB);
        // What the program gives back itself counts too, also if nobody asks for it at that time.
        garbage.collected(2 * MIB, QUICK);
        buffers.release(20 * MIB);
        garbage.tell();
        assert!(buffers.charge(20 * MIB));
        assert_eq!(garbage.worth(), 20 * MIB);
    }
}
