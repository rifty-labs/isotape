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
//! then. What it begins with, its input too, counts as left. The difference is the most that can be garbage; the program may
//! need all of it. The part of the heap for new objects is not in it: that has 16 MiB at most, and the next small collection takes what is
//! dropped there for much less. A full one makes that part small, so a program that fills it again each time would be asked each time.
//! It is asked if that is at least [`WORTH`], and at least as much as was left. So before a program is asked
//! again it has taken that much itself, and what this costs it stays in proportion to what it takes. One with more than
//! [`LARGEST`] on its heap is not asked, nor one that had a [`SLOW`] full collection.
//!
//! **Each tenant by itself:** with one [`MARK`] for the process, a tenant that holds much and only waits would make every
//! neighbour collect for as long as that works.

use std::cmp::Reverse;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::allocator::Budget;
use crate::control::nanos;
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

/// Size is not all: how long a collection takes goes by what is on the heap too. After one that took longer a program
/// is not asked any more, also if a later one was quick: so what isotape asks can make it miss that second once. A program that is
/// asked collects at least twice. By the clock on the wall, as the grace after a stop: the program also waits for threads of V8.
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
    /// On the heap after the last collection, a small one too, or when the program began, or when it was last about to collect
    /// because it was asked.
    heap: AtomicUsize,
    /// The same without the part for new objects.
    old: AtomicUsize,
    /// What was left after the last full collection, or what it began with, or the least that was seen since. Without the part for new
    /// objects. V8 frees buffers on a thread of its own after a collection.
    left: AtomicUsize,
    /// How many nanoseconds its longest full collection took, see [`SLOW`].
    longest: AtomicU64,
    /// What it held when it last had news for the watchdog, or less if it has held less since. 0 before the first news.
    told: AtomicUsize,
}

/// What is on the heap of a program, in bytes.
#[derive(Clone, Copy)]
pub(crate) struct OnHeap {
    pub(crate) all: usize,
    /// How much of it is the part for new objects. Without large ones: V8 has no bound for those.
    pub(crate) young: usize,
}

impl Garbage {
    /// The program begins with `heap` bytes on its heap. How much that is is news later, when it first [tells](Self::tell):
    /// others of its tenant may have garbage.
    pub(crate) fn begin(&self, heap: OnHeap, buffers: &Arc<Budget>) {
        let _ = self.buffers.set(buffers.clone());
        self.is_left(heap);
        self.told.store(0, Ordering::Relaxed);
    }

    fn is_left(&self, heap: OnHeap) {
        self.grown(heap);
        self.left.store(self.lasts(), Ordering::Relaxed);
        self.told.store(self.holds(), Ordering::Relaxed);
    }

    fn in_buffers(&self) -> usize {
        self.buffers.get().map_or(0, |buffers| buffers.used())
    }

    /// So long V8 took for a full collection. On the thread of the program.
    pub(crate) fn took(&self, time: Duration) {
        self.longest.fetch_max(nanos(time), Ordering::Relaxed);
    }

    /// V8 has collected garbage, all of it if `is_full`, and `heap` bytes are on the heap now. On the thread of the program.
    pub(crate) fn collected(&self, heap: OnHeap, is_full: bool) {
        if is_full {
            self.is_left(heap);
            // Others may have some too.
            watchdog::news();
            return;
        }
        self.grown(heap);
        self.tell();
    }

    /// `heap` bytes are on the heap now, though V8 may have collected nothing.
    pub(crate) fn grown(&self, heap: OnHeap) {
        self.heap.store(heap.all, Ordering::Relaxed);
        self.old.store(heap.all - heap.young, Ordering::Relaxed);
    }

    /// Wakes the watchdog if the program holds much more than when it last did. Also for before it waits: it may hold
    /// buffers for which V8 has collected nothing yet. On its thread.
    pub(crate) fn tell(&self) {
        if self.has_news() {
            watchdog::news();
        }
    }

    fn has_news(&self) -> bool {
        let holds = self.holds();
        self.left.fetch_min(self.lasts(), Ordering::Relaxed);
        let told = self.told.load(Ordering::Relaxed);
        let has = holds >= told + STEP;
        if has || holds < told {
            self.told.store(holds, Ordering::Relaxed);
        }
        has
    }

    /// And forgets it.
    #[cfg(test)]
    pub(crate) fn take_longest(&self) -> Duration {
        Duration::from_nanos(self.longest.swap(0, Ordering::Relaxed))
    }

    fn holds(&self) -> usize {
        self.heap.load(Ordering::Relaxed) + self.in_buffers()
    }

    /// What of that small collections do not take.
    fn lasts(&self) -> usize {
        self.old.load(Ordering::Relaxed) + self.in_buffers()
    }

    /// The most of it that can be garbage. 0 if that is not worth a full collection, or one could take too long.
    pub(crate) fn worth(&self) -> usize {
        let lasts = self.lasts();
        let left = self.left.fetch_min(lasts, Ordering::Relaxed).min(lasts);
        let garbage = lasts - left;
        if garbage >= WORTH.max(left) && !self.may_take_long() {
            garbage
        } else {
            0
        }
    }

    /// Whether a full collection could take so long that the program must not be asked for one, whatever for.
    pub(crate) fn may_take_long(&self) -> bool {
        self.heap.load(Ordering::Relaxed) > LARGEST
            || self.longest.load(Ordering::Relaxed) > nanos(SLOW)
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
    let mut can_be_asked = Vec::new();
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
        if worth > 0 {
            can_be_asked.push((worth, run));
        }
    }
    can_be_asked.sort_by_key(|&(worth, _)| Reverse(worth));
    // Not one that has ended meanwhile.
    let is_asked = (can_be_asked.iter()).any(|(_, run)| run.control.ask_to_collect(now));
    is_asked.then(|| now + PATIENCE)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::control::Stop;
    use crate::outcome::GuestError;
    use crate::run::tests::running;

    /// Nothing of it is new.
    pub(crate) fn old(all: usize) -> OnHeap {
        OnHeap { all, young: 0 }
    }

    fn begun(heap: usize) -> (Garbage, Arc<Budget>) {
        let (garbage, buffers) = (Garbage::default(), Budget::new(usize::MAX));
        garbage.begin(old(heap), &buffers);
        (garbage, buffers)
    }

    fn holding(tenant: u32, mib: usize) -> Arc<Running> {
        let (run, _) = running(tenant);
        let garbage = &run.control.garbage;
        garbage.begin(old(0), &Budget::new(usize::MAX));
        garbage.collected(old(mib * MIB), false);
        run
    }

    #[test]
    fn a_program_is_asked_again_only_after_it_has_taken_as_much_as_was_left() {
        let (garbage, _) = begun(3 * MIB);
        garbage.collected(old(3 * MIB + WORTH - 1), false);
        assert_eq!(garbage.worth(), 0);
        garbage.collected(old(3 * MIB + WORTH), false);
        assert_eq!(garbage.worth(), WORTH);
        // It needed all of it.
        garbage.took(SLOW);
        garbage.collected(old(60 * MIB), true);
        assert_eq!(garbage.worth(), 0);
        garbage.collected(old(119 * MIB), false);
        assert_eq!(garbage.worth(), 0);
        garbage.collected(old(120 * MIB), false);
        assert_eq!(garbage.worth(), 60 * MIB);
    }

    /// It still counts for how much all of a tenant hold, and for how long a collection can take.
    #[test]
    fn new_objects_are_no_garbage_for_a_full_collection() {
        let (garbage, _) = begun(3 * MIB);
        let on_heap = |old, young| OnHeap {
            all: old + young,
            young,
        };
        garbage.collected(on_heap(3 * MIB + WORTH - 1, WORTH), false);
        assert_eq!(garbage.worth(), 0);
        assert_eq!(garbage.holds(), 3 * MIB + 2 * WORTH - 1);
        garbage.collected(on_heap(3 * MIB + WORTH, WORTH), false);
        assert_eq!(garbage.worth(), WORTH);
        // Nor do they count as left.
        garbage.collected(on_heap(3 * MIB, WORTH), true);
        garbage.collected(old(3 * MIB + WORTH), false);
        assert_eq!(garbage.worth(), WORTH);
        garbage.grown(on_heap(LARGEST - WORTH + 1, WORTH));
        assert_eq!(garbage.worth(), 0);
    }

    /// Buffers take V8 no time, however large they are.
    #[test]
    fn a_program_with_a_large_heap_is_not_asked() {
        let (garbage, buffers) = begun(MIB);
        assert!(buffers.charge(1000 * MIB));
        garbage.collected(old(LARGEST), false);
        assert_eq!(garbage.worth(), 1127 * MIB);
        garbage.collected(old(LARGEST + 1), false);
        assert_eq!(garbage.worth(), 0);
    }

    #[test]
    fn whoever_was_slow_is_not_asked_again() {
        let (garbage, buffers) = begun(MIB);
        garbage.took(SLOW + Duration::from_nanos(1));
        garbage.collected(old(MIB), true);
        assert!(buffers.charge(1000 * MIB));
        assert_eq!(garbage.worth(), 0);
        garbage.collected(old(2 * MIB), false);
        assert_eq!(garbage.worth(), 0);
        // Nor if V8 has collected of its own accord since, and quickly.
        buffers.release(1000 * MIB);
        garbage.took(SLOW);
        garbage.collected(old(MIB), true);
        assert!(buffers.charge(1000 * MIB));
        assert_eq!(garbage.worth(), 0);
    }

    /// V8 can collect garbage while the input is read, and nobody looks at the program before it begins.
    #[test]
    fn what_a_program_begins_with_is_no_garbage_and_is_news() {
        let (garbage, buffers) = (Garbage::default(), Budget::new(usize::MAX));
        garbage.collected(old(70 * MIB), false);
        garbage.begin(old(70 * MIB), &buffers);
        assert_eq!(garbage.worth(), 0);
        // Another one of its tenant may have some.
        assert!(garbage.has_news());
        assert!(!garbage.has_news());
    }

    /// What it gives back itself does not hide what it drops later.
    #[test]
    fn whoever_held_more_before_has_news() {
        let (garbage, buffers) = begun(0);
        assert!(buffers.charge(190 * MIB));
        assert!(garbage.has_news());
        assert!(!garbage.has_news());
        buffers.release(190 * MIB);
        assert!(!garbage.has_news());
        assert!(buffers.charge(170 * MIB));
        assert!(garbage.has_news());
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

    /// The watchdog asks without its lock, so a program can end after it has looked for whom to ask.
    #[test]
    fn whoever_has_ended_does_not_keep_the_others_waiting() {
        let runs = [100, 50, 20].map(|mib| holding(1, mib));
        assert!(runs[0].control.finish().is_ok());
        let now = Instant::now();
        assert_eq!(ask_one(&runs, now), Some(now + PATIENCE));
        let asked = runs.each_ref().map(|run| run.control.asked_at().is_some());
        assert_eq!(asked, [false, true, false]);
        assert!(runs[1].control.finish().is_ok());
        // Nor does one that an exception has just ended.
        assert!(runs[2].control.ask_to_collect(now));
        let thrown = GuestError::ours("Error", "left a job".into());
        runs[2].control.fail(thrown);
        assert_eq!(runs[2].control.asked_at(), None);
        assert!(!runs[2].control.ask_to_collect(now));
        assert_eq!(ask_one(&runs, now), None);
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
        garbage.collected(old(2 * MIB), true);
        assert_eq!(garbage.worth(), 0);
        // V8 frees them after the collection, on its own thread.
        buffers.release(50 * MIB);
        assert_eq!(garbage.worth(), 0);
        assert!(buffers.charge(16 * MIB));
        assert_eq!(garbage.worth(), 16 * MIB);
        // What the program gives back itself counts too, also if nobody asks for it at that time.
        garbage.collected(old(2 * MIB), true);
        buffers.release(20 * MIB);
        garbage.tell();
        assert!(buffers.charge(20 * MIB));
        assert_eq!(garbage.worth(), 20 * MIB);
    }
}
