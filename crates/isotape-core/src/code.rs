//! The machine code of JavaScript: one range of addresses for all programs of the process, next to that of the heaps.
//!
//! V8 loses a program that finds no room there, and with it the process: a regular expression cannot do without its
//! code. V8 asks for the pages under a lock of its own and we cannot refuse one for the same reason, so nobody waits
//! here and nothing is refused. Instead, some programs are stopped before the range is full.
//!
//! **What holds:** the [`guaranteed`] parts of all programs that can run at the same time fit below [`MARK`], whatever
//! their limits are. So if the range is filled past the mark, somebody has more than that, and whoever has not is never
//! stopped for it. Checked when isotape is compiled, below.
//!
//! | | |
//! |---|---|
//! | V8 opens a piece for a program | [`opened`] counts it, before V8 can use it. |
//! | V8 closes one | It does not say so. The count is right again after a collection of that program's garbage ([`Code::count`]), and when its isolate is gone. Until then it is too high, never too low. |
//! | The range is filled past [`MARK`] | [`look`], on the thread of the watchdog: the tenant with the most beyond what is guaranteed, and of its programs the one with the most, is asked to collect its garbage. If that does not help it is stopped, and then the next. |
//! | Its collection could take long | It is not asked: see [`Garbage::may_take_long`]. All others with more than their part are, one after the other, and if that does not help it is stopped. |
//! | A program that was stopped does not come back | After [`PATIENCE`], or [`PATIENCE_WITHOUT_ROOM`], it counts among those that stay, and the next has to go instead. So it is when its thread is lost, until the process ends. |
//!
//! [`RESERVE`] is what programs can still open while one of them is asked and stopped, and what V8 opens for none: its
//! own functions, which it copies there once. Of the range V8 itself leaves up to 16 MiB empty if there is a multiple of 4 GiB
//! in it, and on arm64 the few at its end that its jumps do not reach.
//!
//! **It is addresses that run out, not bytes.** V8 gives a function its own steps of [`PIECE`] if it is longer than half
//! of one, and leaves the rest of the last step empty. V8 tells us the bytes of all such functions of a program
//! together, not how many there are. So that part of the count is the most it can be.
//!
//! **Not closed:** as in the range of the heaps, holes. A function of several steps needs them in one piece. And a program
//! that never stops keeps all it has, which can be far more than its part: next to that, the parts of the others may not fit.
//! On macOS the count can stay too high after a collection, see [`forget_closed`]: at most double, and only for steps that
//! nobody has opened since.

use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::choose::{self, Holds};
#[cfg(doc)]
use crate::garbage::Garbage;
use crate::heap::{PIECE, SHARED_HEAP_BYTES, SLOTS};
use crate::limits::HEAP_CUSHION;
use crate::run::Running;
use crate::{Limits, engine, watchdog};

const MIB: usize = 1024 * 1024;

/// What V8 reserves: `kMaximalCodeRangeSize` in its `src/common/globals.h`. A jump on ARM reaches less far.
const RANGE_BYTES: usize = if cfg!(target_arch = "aarch64") {
    256 * MIB
} else {
    512 * MIB
};

const RESERVE: usize = RANGE_BYTES / 8;

/// More than this is too much.
const MARK: usize = RANGE_BYTES - RESERVE;

/// A program is guaranteed this part of what it may take of the heaps.
const PART: usize = if cfg!(target_arch = "aarch64") { 16 } else { 8 };

/// What a program with this limit can always have.
const fn guaranteed(heap_bytes: usize) -> usize {
    (heap_bytes + HEAP_CUSHION) / PART / PIECE * PIECE
}

const _: () = assert!(
    !cfg!(feature = "ptrcomp")
        // All programs, however the heaps are shared out among them.
        || SHARED_HEAP_BYTES / PART <= MARK
            // The largest one alone, and as many of the smallest as can run.
            && guaranteed(Limits::MAX_HEAP_BYTES) <= MARK
            && SHARED_HEAP_BYTES / (Limits::MIN_HEAP_BYTES + HEAP_CUSHION)
                * guaranteed(Limits::MIN_HEAP_BYTES)
                <= MARK
            // V8 has a page for small functions in each isolate, and moves them to new ones when it collects.
            && guaranteed(Limits::MIN_HEAP_BYTES) >= 8 * PIECE
            && SLOTS < FOLLOWS as usize
);

/// Up to here a program that was asked to collect its garbage has time for that. One that is in the middle of a long
/// call of V8's own code does not hear us.
const WAIT_BELOW: usize = MARK + RESERVE / 4;

/// Once there is that much room again below the mark, programs may be asked again. Else one that takes and drops a little at the mark
/// would have the same neighbour collect over and over.
const ASK_AGAIN_BELOW: usize = MARK - RESERVE / 4;

/// How long the code of a program that was told to stop counts as gone though it is not.
const PATIENCE: Duration = Duration::from_millis(50);

/// The same above [`WAIT_BELOW`]. A program is mostly gone in less. Six processors can fill 50 MiB in [`PATIENCE`], which is
/// more than there is left.
const PATIENCE_WITHOUT_ROOM: Duration = Duration::from_millis(10);

/// What a program has of the range. Its thread writes, the watchdog reads.
#[derive(Default)]
pub(crate) struct Code {
    open: AtomicUsize,
    guaranteed: AtomicUsize,
    asked: AtomicU8,
    /// Its part of [`LOST`].
    lost: AtomicUsize,
}

/// Not since there was room.
const NOT_ASKED: u8 = 0;
/// It was asked to collect its garbage.
const ASKED: u8 = 1;
/// It has done so.
const HAS_COLLECTED: u8 = 2;

/// What all programs have, in bytes of addresses.
static OPEN: AtomicUsize = AtomicUsize::new(0);

/// What programs have of that whose threads are lost. The watchdog no longer knows them, and nothing can be done about it
/// before the process ends.
static LOST: AtomicUsize = AtomicUsize::new(0);

/// Where the range starts. 0 until V8 has reserved it.
static START: AtomicUsize = AtomicUsize::new(0);

/// For each step of the range the slot plus one of the program it was opened for last, or 0. With [`FOLLOWS`] if it is
/// not the first step of its piece.
static OWNERS: [AtomicU8; RANGE_BYTES / PIECE] = [const { AtomicU8::new(0) }; RANGE_BYTES / PIECE];

const FOLLOWS: u8 = 1 << 7;

/// By slot, how many steps have its mark. One that V8 has closed keeps it until it is opened again.
static MARKED: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];

/// Whether a program was asked since there was room.
static HAS_ASKED: AtomicBool = AtomicBool::new(false);

/// V8 has reserved `len` addresses for the machine code of JavaScript.
pub(crate) fn reserved(start: usize, len: usize) {
    if !cfg!(feature = "ptrcomp") {
        return;
    }
    if len != RANGE_BYTES {
        engine::die(
            "this build of V8 has more or less room for machine code than isotape shares out; build isotape with the \
             version of the crate `v8` that it asks for",
        );
    }
    // The system may put the range anywhere, and V8 begins with the first whole step.
    START.store(start.next_multiple_of(PIECE), Ordering::Release);
}

/// The steps that these addresses begin in, or `None` if they are not in the range.
fn steps(start: usize, len: usize) -> Option<std::ops::Range<usize>> {
    let range = START.load(Ordering::Acquire);
    let from = start
        .checked_sub(range)
        .filter(|from| range != 0 && *from < RANGE_BYTES)?;
    Some(from / PIECE..(from + len).div_ceil(PIECE).min(OWNERS.len()))
}

/// V8 takes `len` bytes from `start`, for `program` if there is one on this thread. Whether they are in the range.
///
/// Called under V8's locks. The one of the range is among them, so no other thread is here.
pub(crate) fn opened(program: Option<(&Code, usize)>, start: usize, len: usize) -> bool {
    let Some(steps) = steps(start, len) else {
        return false;
    };
    let bytes = steps.len() * PIECE;
    let mark = program.map_or(0, |(_, slot)| slot as u8 + 1);
    for (i, owner) in OWNERS[steps].iter().enumerate() {
        let follows = if i > 0 && mark != 0 { FOLLOWS } else { 0 };
        unmark(owner.swap(mark | follows, Ordering::Relaxed));
    }
    let Some((code, slot)) = program else {
        return true;
    };
    MARKED[slot].fetch_add((bytes / PIECE) as u64, Ordering::Relaxed);
    code.open.fetch_add(bytes, Ordering::Relaxed);
    add(bytes);
    true
}

fn add(bytes: usize) {
    let before = OPEN.fetch_add(bytes, Ordering::Relaxed);
    let all = before + bytes;
    // The watchdog comes back by itself as long as there is too much, which can be too late once there is little left.
    if before <= MARK && all > MARK || all > WAIT_BELOW {
        watchdog::wake();
    }
}

fn unmark(mark: u8) {
    if let Some(slot) = usize::from(mark & !FOLLOWS).checked_sub(1) {
        MARKED[slot].fetch_sub(1, Ordering::Relaxed);
    }
}

/// Bytes of addresses that programs have in the range.
pub(crate) fn open() -> usize {
    OPEN.load(Ordering::Relaxed)
}

/// How long the range is, once V8 has reserved it.
pub(crate) fn reserved_bytes() -> usize {
    if START.load(Ordering::Relaxed) == 0 {
        0
    } else {
        RANGE_BYTES
    }
}

impl Code {
    /// The program of this run has `heap_bytes` as its limit.
    pub(crate) fn begin(&self, heap_bytes: usize) {
        self.guaranteed
            .store(guaranteed(heap_bytes), Ordering::Relaxed);
    }

    /// V8 says that the program has `small` bytes in pages for many functions, and `large` in functions with steps of
    /// their own. On the thread of the program, not while V8 opens pages for it.
    pub(crate) fn count(&self, slot: usize, small: usize, large: usize) {
        let has_been_asked = self.asked.load(Ordering::Relaxed) == ASKED;
        if has_been_asked && large > 0 {
            forget_closed(slot);
        }
        // No more of them than their bytes allow, nor than we have seen.
        let most = (large / (PIECE / 2)).min(MARKED[slot].load(Ordering::Relaxed) as usize);
        let steps = small.div_ceil(PIECE) + most.max(large.div_ceil(PIECE));
        self.set(steps * PIECE);
    }

    fn set(&self, open: usize) {
        let before = self.open.swap(open, Ordering::Relaxed);
        if open >= before {
            add(open - before);
        } else {
            let less = before - open;
            let all = OPEN.fetch_sub(less, Ordering::Relaxed);
            // The watchdog has to see that there was room. Else who was asked before that is not asked the next time, but
            // stopped at once.
            if all > ASK_AGAIN_BELOW && all - less <= ASK_AGAIN_BELOW {
                watchdog::wake();
            }
        }
    }

    /// The program is to collect its garbage for this. [`Control::ask_to_collect`](crate::control::Control::ask_to_collect)
    /// tells it, after this.
    pub(crate) fn ask(&self) {
        self.asked.store(ASKED, Ordering::Relaxed);
        HAS_ASKED.store(true, Ordering::Relaxed);
    }

    /// For tests: as when there was room.
    #[cfg(test)]
    pub(crate) fn forget_asking(&self) {
        self.asked.store(NOT_ASKED, Ordering::Relaxed);
    }

    /// Whether the program was asked to collect its garbage for this, and has not yet.
    pub(crate) fn is_asked(&self) -> bool {
        self.asked.load(Ordering::Relaxed) == ASKED
    }

    /// The program was asked, but a collection could take too long, as it knows only now. So it is as if it had not been.
    pub(crate) fn cannot_collect(&self) {
        let _ = self
            .asked
            .compare_exchange(ASKED, NOT_ASKED, Ordering::Relaxed, Ordering::Relaxed);
        watchdog::wake();
    }

    /// The program was asked, and has collected its garbage.
    pub(crate) fn has_collected(&self) {
        let _ =
            self.asked
                .compare_exchange(ASKED, HAS_COLLECTED, Ordering::Relaxed, Ordering::Relaxed);
        watchdog::wake();
    }

    /// Its thread is lost, and most likely never gives back what it has. Can be called more than once.
    pub(crate) fn lose(&self) {
        let open = self.open.load(Ordering::Relaxed);
        // In this order: `end` takes off only what is there.
        LOST.fetch_add(open, Ordering::Relaxed);
        let is_first = self
            .lost
            .compare_exchange(0, open, Ordering::Relaxed, Ordering::Relaxed);
        if is_first.is_err() {
            LOST.fetch_sub(open, Ordering::Relaxed);
        }
    }

    /// Its isolate is gone, and its pages with it.
    pub(crate) fn end(&self, slot: usize) {
        self.set(0);
        LOST.fetch_sub(self.lost.swap(0, Ordering::Relaxed), Ordering::Relaxed);
        if MARKED[slot].load(Ordering::Relaxed) == 0 {
            return;
        }
        for owner in &OWNERS {
            let mark = owner.load(Ordering::Relaxed);
            if usize::from(mark & !FOLLOWS) == slot + 1 {
                take_off(owner, mark);
            }
        }
    }

    fn beyond(&self) -> usize {
        self.open
            .load(Ordering::Relaxed)
            .saturating_sub(self.guaranteed.load(Ordering::Relaxed))
    }
}

/// Whoever takes a mark away takes it off the count: another thread may be opening the step.
fn take_off(owner: &AtomicU8, mark: u8) {
    let taken = owner.compare_exchange(mark, 0, Ordering::Relaxed, Ordering::Relaxed);
    if taken.is_ok() {
        unmark(mark);
    }
}

/// Finds the steps V8 has closed since they were opened for the program on this thread. The system fills those with
/// zeros on Linux, and V8 never leaves the first two words of a piece at zero: there are its flags and its number. macOS may
/// leave them as they were for a while. Then the count stays the most it can be.
fn forget_closed(slot: usize) {
    let start = START.load(Ordering::Relaxed);
    let mut is_closed = false;
    for (step, owner) in OWNERS.iter().enumerate() {
        let mark = owner.load(Ordering::Relaxed);
        if usize::from(mark & !FOLLOWS) != slot + 1 {
            continue;
        }
        if mark & FOLLOWS == 0 {
            let words = ptr::with_exposed_provenance_mut::<u64>(start + step * PIECE);
            is_closed = (0..2).all(|i| {
                // SAFETY: V8 reserves the range once, readable, and never gives it back; a step has more than two words,
                // and starts at a multiple of 8. Others may write there meanwhile, so the reads are atomic. What they
                // find decides about a count only.
                unsafe { AtomicU64::from_ptr(words.add(i)) }.load(Ordering::Relaxed) == 0
            });
        }
        if is_closed {
            take_off(owner, mark);
        }
    }
}

/// What [`look`] found.
#[derive(Default)]
pub(crate) struct Look {
    /// Whether to look again soon.
    pub(crate) is_too_much: bool,
    /// To be told by [`Control::ask_to_collect`](crate::control::Control::ask_to_collect), once the watchdog has let go of
    /// its lock.
    pub(crate) asks: Option<Arc<Running>>,
}

/// If the range is nearly full, picks a program that is to collect its garbage, or stops one.
pub(crate) fn look(runs: &[Arc<Running>], now: Instant) -> Look {
    let open = open();
    if open <= ASK_AGAIN_BELOW && HAS_ASKED.swap(false, Ordering::Relaxed) {
        for run in runs {
            let asked = &run.control.memory.javascript.asked;
            asked.store(NOT_ASKED, Ordering::Relaxed);
        }
    }
    if open <= MARK {
        return Look::default();
    }
    let again = Look {
        is_too_much: true,
        asks: None,
    };
    let patience = if open <= WAIT_BELOW {
        PATIENCE
    } else {
        PATIENCE_WITHOUT_ROOM
    };
    let codes = || runs.iter().map(|run| (run, &run.control.memory.javascript));
    loop {
        let run_on: usize = codes()
            .filter(|(run, _)| !run.control.leaves_soon(now, patience))
            .map(|(_, code)| code.open.load(Ordering::Relaxed))
            .sum();
        let stays = run_on + LOST.load(Ordering::Relaxed);
        if stays <= MARK {
            return again;
        }
        // Nor one that an exception has ended: it hears no order any more.
        let running: Vec<_> = codes()
            .filter(|(run, _)| !run.control.memory.is_over() && !run.control.is_stopped())
            .collect();
        let holds: Vec<Holds> = running
            .iter()
            .map(|(run, code)| Holds {
                tenant: run.control.memory.tenant(),
                counts: code.beyond(),
                gains: code.open.load(Ordering::Relaxed),
            })
            .collect();
        // All that have more than their part.
        let in_turn = choose::largest(&holds, usize::MAX);
        let Some(&first) = in_turn.first() else {
            return again;
        };
        let (first, code) = running[first];
        let asked = |code: &Code| code.asked.load(Ordering::Relaxed);
        if open <= WAIT_BELOW {
            // Whoever was asked before has its time first.
            if running.iter().any(|(_, code)| asked(code) == ASKED) {
                return again;
            }
            // Told to stop while it collects, a program with a large heap could be lost, and among strangers the process with
            // it. So somebody else is asked.
            let can_be_asked = |(run, code): &(&Arc<Running>, &Code)| {
                asked(code) == NOT_ASKED && !run.control.garbage.may_take_long()
            };
            let next = in_turn.iter().map(|&at| running[at]).find(can_be_asked);
            if asked(code) != HAS_COLLECTED
                && let Some((run, code)) = next
            {
                code.ask();
                return Look {
                    asks: Some(run.clone()),
                    ..again
                };
            }
        }
        first.control.memory.stop_for_all();
    }
}

#[cfg(all(test, feature = "ptrcomp"))]
mod tests {
    use super::*;
    use crate::allocator::Budget;
    use crate::control::Stop;
    use crate::outcome::GuestError;
    use crate::run::tests::{is_alone, running};

    /// Where V8 would have put the range. Not at a whole step: the first one that is whole is the next.
    const START: usize = (1 << 40) - 4096;

    fn at(step: usize) -> usize {
        (1 << 40) + step * PIECE
    }

    /// A program of `tenant` with `heap` MiB on its heap that has opened `mib` of a range that is made up, from `from` on.
    fn with_code(tenant: u32, heap: usize, from: usize, mib: usize) -> Arc<Running> {
        let (run, _) = running(tenant);
        let control = &run.control;
        control.garbage.begin(0, &Budget::new(usize::MAX));
        control.garbage.grown(heap * MIB);
        control.memory.javascript.begin(128 * MIB);
        let code = Some((&control.memory.javascript, tenant as usize));
        assert!(opened(code, at(from * MIB / PIECE), mib * MIB));
        run
    }

    fn code_of(run: &Arc<Running>) -> &Code {
        &run.control.memory.javascript
    }

    /// What the watchdog does. Which of `runs` is asked, if one is.
    fn asks(runs: &[Arc<Running>]) -> Option<usize> {
        let found = look(runs, Instant::now()).asks?;
        assert!(found.control.ask_to_collect(Instant::now()));
        runs.iter().position(|run| Arc::ptr_eq(run, &found))
    }

    fn are_over<const N: usize>(runs: &[Arc<Running>; N]) -> [bool; N] {
        runs.each_ref().map(|run| run.control.memory.is_over())
    }

    fn open_of(code: &Code) -> usize {
        code.open.load(Ordering::Relaxed) / PIECE
    }

    /// The range is made up: V8 is not there, and nothing is opened.
    #[test]
    fn it_counts_addresses_and_never_too_few() {
        if !is_alone("code::tests::it_counts_addresses_and_never_too_few") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let (first, second) = (Code::default(), Code::default());
        assert!(!opened(Some((&first, 0)), at(0) - PIECE, PIECE));
        assert!(!opened(Some((&first, 0)), at(0) + RANGE_BYTES, PIECE));
        assert_eq!(open(), 0);

        // A page for small functions, eight large ones in a step each, and one in three.
        assert!(opened(Some((&first, 0)), at(0), PIECE));
        for step in 1..9 {
            assert!(opened(Some((&first, 0)), at(step), 180 << 10));
        }
        assert!(opened(Some((&first, 0)), at(9), 2 * PIECE + 1));
        assert_eq!((open_of(&first), open()), (12, 12 * PIECE));

        // All are still there. Their bytes alone would be 9 steps.
        first.count(0, PIECE, 8 * (180 << 10) + 2 * PIECE + 4096);
        assert!((12..=13).contains(&open_of(&first)), "{}", open_of(&first));
        // Two large ones are left. Their bytes allow for no more than that.
        first.count(0, PIECE, 2 * (180 << 10));
        assert_eq!(open_of(&first), 3);
        first.count(0, PIECE, 0);
        assert_eq!(open_of(&first), 1);

        // V8 has closed these, and opens them for another.
        for step in 1..9 {
            assert!(opened(Some((&second, 1)), at(step), PIECE));
        }
        assert_eq!(MARKED[0].load(Ordering::Relaxed), 4);
        assert_eq!(MARKED[1].load(Ordering::Relaxed), 8);
        assert_eq!(open(), 9 * PIECE);
        first.end(0);
        assert_eq!(MARKED[0].load(Ordering::Relaxed), 0);
        assert_eq!(open(), 8 * PIECE);
        second.end(1);
        assert_eq!(open(), 0);
        assert!(OWNERS.iter().all(|it| it.load(Ordering::Relaxed) == 0));
    }

    /// A program that is told to stop while it collects hears it only afterwards. With a large heap its thread could be lost
    /// for that, because of what its neighbours have.
    #[test]
    fn whoever_could_collect_for_long_is_not_asked_and_the_others_are() {
        if !is_alone("code::tests::whoever_could_collect_for_long_is_not_asked_and_the_others_are")
        {
            return;
        }
        reserved(START, RANGE_BYTES);
        let part = MARK / MIB / 4;
        let runs = [
            with_code(1, 300, 0, part + 2),
            with_code(2, 20, part + 2, part + 1),
            with_code(3, 20, 2 * part + 3, part),
            with_code(4, 20, 3 * part + 3, part),
        ];
        assert_eq!(asks(&runs), Some(1));
        // It has its time first.
        assert_eq!(asks(&runs), None);
        code_of(&runs[1]).has_collected();
        assert_eq!(asks(&runs), Some(2));
        // It finds out by itself that its heap is large.
        runs[2].control.garbage.grown(300 * MIB);
        code_of(&runs[2]).cannot_collect();
        assert_eq!(asks(&runs), Some(3));
        code_of(&runs[3]).has_collected();
        assert_eq!(are_over(&runs), [false; 4]);
        // Nobody is left to ask.
        assert_eq!(asks(&runs), None);
        assert_eq!(are_over(&runs), [true, false, false, false]);
    }

    /// Until its thread is back it has its code, but it hears nothing any more.
    #[test]
    fn whoever_has_ended_by_an_exception_is_not_waited_for() {
        if !is_alone("code::tests::whoever_has_ended_by_an_exception_is_not_waited_for") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let half = MARK / MIB / 2;
        let runs = [
            with_code(1, 1, 0, half + 2),
            with_code(2, 1, half + 2, half),
        ];
        let thrown = GuestError::ours("Error", "left a job".into());
        runs[0].control.fail(thrown);
        assert_eq!(asks(&runs), Some(1));
    }

    /// The others go on filling the range as long as one that was stopped counts as gone.
    #[test]
    fn whoever_stops_late_is_waited_for_only_while_there_is_room() {
        if !is_alone("code::tests::whoever_stops_late_is_waited_for_only_while_there_is_room") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let half = MARK / MIB / 2;
        let runs = [with_code(1, 1, 0, half), with_code(2, 1, half, half)];
        let [late, other] = &runs;
        let now = Instant::now();
        late.control.stop(Stop::Cancelled);
        let is_stopped_after = |time| {
            look(&runs, now + time);
            other.control.memory.is_over()
        };
        let code = Some((code_of(other), 2));
        assert!(opened(
            code,
            at(2 * half * MIB / PIECE),
            WAIT_BELOW - open()
        ));
        assert!(!is_stopped_after(2 * PATIENCE_WITHOUT_ROOM));
        assert!(opened(code, at(WAIT_BELOW / PIECE), PIECE));
        assert!(!is_stopped_after(PATIENCE_WITHOUT_ROOM / 2));
        assert!(is_stopped_after(2 * PATIENCE_WITHOUT_ROOM));
    }

    /// Whoever has collected is stopped if the range fills again, but not if there was room meanwhile. Nobody may have looked then.
    #[test]
    fn the_watchdog_hears_that_there_is_room_again() {
        if !is_alone("code::tests::the_watchdog_hears_that_there_is_room_again") {
            return;
        }
        watchdog::start().unwrap();
        reserved(START, RANGE_BYTES);
        let code = Code::default();
        assert!(opened(Some((&code, 0)), at(0), MARK));
        let mut looks = watchdog::looks();
        // Until it sleeps.
        loop {
            std::thread::sleep(Duration::from_millis(50));
            let now = watchdog::looks();
            if std::mem::replace(&mut looks, now) == now {
                break;
            }
        }
        code.set(ASK_AGAIN_BELOW);
        // It takes no time at all. If it does not come the test is to end, too.
        let has_looked = (0..1000).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            watchdog::looks() != looks
        });
        assert!(has_looked);
    }

    #[test]
    fn the_usual_limit_guarantees_what_the_docs_say() {
        let mib = if cfg!(target_arch = "aarch64") {
            11
        } else {
            22
        };
        assert_eq!(guaranteed(Limits::default().heap_bytes), mib * MIB);
    }
}
