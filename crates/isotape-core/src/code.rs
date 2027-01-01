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
//! | V8 closes one | It does not say so. The count is right again after a collection of that program's garbage ([`Code::count`]), and when its isolate is gone. Until then it is too high, never too low. Only while V8 collects, what its own threads open for functions they move is missing. |
//! | The range is filled past [`MARK`] | [`look`], on the thread of the watchdog: the tenant with the most beyond what is guaranteed, and of its programs the one with the most, is asked to collect its garbage. If that does not help it is stopped, and then the next. |
//! | Its collection could take long | It is not asked: see [`Garbage::may_take_long`]. All others with more than their part are, one after the other, and if that does not help it is stopped. |
//! | It sits in one long call of V8's own code | It does not hear us. After [`TO_COLLECT`] it counts as one that was not asked for that reason. |
//! | Meanwhile a program finds no room, and has waited for long | [`HURRY`]: nobody is asked any more, and the first is stopped. |
//! | A program that was stopped does not come back | After [`PATIENCE`], or [`PATIENCE_WITHOUT_ROOM`], it counts among those that stay, and the next has to go instead. So it is when its thread is lost, until the process ends, and if its isolate takes long to go. What such programs have still counts for their tenant: [`OUT_OF_REACH`]. |
//! | V8 finds no room for a piece | It collects all garbage twice, for a regular expression then a last time, and gives the program up if it then finds none again. Before that the program waits for those that were told to stop, but not for long: see [`wait_for_room`]. |
//!
//! [`RESERVE`] is what programs can still open while one of them is asked and stopped, and what V8 opens for none: its
//! own functions, which it copies there once. Of the range V8 itself leaves up to 16 MiB empty if there is a multiple of 4 GiB
//! in it, and on arm64 the few at its end that its jumps do not reach.
//!
//! One regular expression can need more than 80 MiB in one piece, which is more than the reserve, and most need far less. V8 hears
//! nothing while it compiles one. So a few programs that do so at the same moment, or a single one, can fill the reserve, also after they
//! were told to stop.
//!
//! **It is addresses that run out, not bytes.** V8 gives a function its own steps of [`PIECE`] if it is longer than half
//! of one, and leaves the rest of the last step empty. V8 tells us the bytes of all such functions of a program
//! together, not how many there are. So we look at the steps themselves, see [`large_steps`]. Most programs have none.
//!
//! **Not closed:** as in the range of the heaps, holes. A function of several steps needs them in one piece. And a program
//! that never stops keeps all it has, which can be far more than its part: next to that, the parts of the others may not fit.
//! On macOS the count can stay too high after a collection, see [`large_steps`]: at most double, and only for steps that
//! nobody has opened since.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use std::{ptr, thread};

use crate::choose::{self, Holds};
use crate::control::STOP_GRACE;
#[cfg(doc)]
use crate::garbage::Garbage;
use crate::heap::{PIECE, SHARED_HEAP_BYTES, SLOTS};
use crate::limits::HEAP_CUSHION;
use crate::run::Running;
use crate::{Limits, counts, engine, watchdog};

const MIB: usize = 1024 * 1024;

/// What V8 reserves: `kMaximalCodeRangeSize` in its `src/common/globals.h`. A jump on ARM reaches less far.
pub(crate) const RANGE_BYTES: usize = if cfg!(target_arch = "aarch64") {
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

/// How long a program that was asked has to collect its garbage. Most need a tenth of that, and whoever once took long is not
/// asked. One that waits for room must still be there when the next one has made some.
const TO_COLLECT: Duration = LONGEST_WAIT.checked_div(2).unwrap();

/// How long the code of a program that was told to stop, or that has come to its end, counts as gone though it is not.
const PATIENCE: Duration = Duration::from_millis(50);

/// The same above [`WAIT_BELOW`]. A program is mostly gone in less. Six processors can fill 50 MiB in [`PATIENCE`], which is
/// more than there is left.
const PATIENCE_WITHOUT_ROOM: Duration = Duration::from_millis(10);

/// How long a program waits for room, for one piece. Once it was told to stop it gets no new time for the next one. Less than [`STOP_GRACE`]: it may have been told to stop itself, and is lost after that.
pub(crate) const LONGEST_WAIT: Duration = STOP_GRACE.checked_div(2).unwrap();

/// Up to here nobody waits for others. There is room for what all want at the same moment, and most that collect garbage a last time need
/// none here at all.
const ENOUGH_FOR_ALL: usize = RANGE_BYTES / 2;

/// What a program has of the range. Its thread writes, the watchdog reads.
#[derive(Default)]
pub(crate) struct Code {
    open: AtomicUsize,
    guaranteed: AtomicUsize,
    asked: AtomicU8,
    is_lost: AtomicBool,
    /// Its place in [`OUT_OF_REACH`].
    slot: AtomicUsize,
    tenant: AtomicU32,
}

/// Not since there was room.
const NOT_ASKED: u8 = 0;
/// It was asked to collect its garbage.
const ASKED: u8 = 1;
/// It has done so.
const HAS_COLLECTED: u8 = 2;
/// It was asked, and its collection could take too long.
const CANNOT_COLLECT: u8 = 3;

/// What all programs have, in bytes of addresses, and above that a number: see [`ROOM`].
static OPEN: AtomicUsize = AtomicUsize::new(0);

/// By slot, the programs that no order can stop any more, though the range still has their machine code: it goes when their isolate goes. A
/// run without machine code never writes here.
static OUT_OF_REACH: [OutOfReach; SLOTS] = [const { OutOfReach::new() }; SLOTS];

struct OutOfReach {
    /// The steps that it has, and above [`STEPS`] since when its isolate is about to go, in microseconds after [`BEGAN`], or 0 if it is not.
    /// In one number, so nobody sees the one without the other. 0 if there is no such program.
    what: AtomicU64,
    /// The steps that it has beyond its part, and above [`TENANT`] the tenant they still count for. In one number: the next program in this
    /// slot can be of another tenant.
    counts: AtomicU64,
    /// When the program in this slot was told to stop for the others, as [`after_began`], or 0. It may not have come to its end yet.
    told: AtomicU64,
}

const TENANT: u32 = 32;

const STEPS: u32 = (RANGE_BYTES / PIECE).ilog2() + 1;

static BEGAN: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Where the first whole step of the range starts. 0 until V8 has reserved it.
static START: AtomicUsize = AtomicUsize::new(0);

/// Where the last whole step ends. V8 opens nothing after that.
static END: AtomicUsize = AtomicUsize::new(0);

/// For each step of the range the slot plus one of the program it was opened for last, or 0. With [`FOLLOWS`] if it is
/// not the first step of its piece.
static OWNERS: [AtomicU8; RANGE_BYTES / PIECE] = [const { AtomicU8::new(0) }; RANGE_BYTES / PIECE];

const FOLLOWS: u8 = 1 << 7;

/// V8 has this among the flags at the beginning of a piece if there is one long function in it: `LARGE_PAGE` in its
/// `src/heap/memory-chunk.h`.
const LARGE_PAGE: u64 = 1 << 7;

/// By slot, how many steps have its mark. One that V8 has closed keeps it until it is opened again.
static MARKED: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];

/// Which program takes room now, of those that V8 has found none for: its slot plus one, and above [`SLOT_BITS`] since when, see
/// [`after_began`]. Or 0. The next one that waits has to see first how much that is.
static TAKES: AtomicU64 = AtomicU64::new(0);
const SLOT_BITS: u32 = 8;

/// One bit for each slot whose program waits for room and [has no time](has_no_time) for others to be asked to collect their garbage. So
/// one is stopped at once. The program has it until the watchdog has seen it, and no longer than until it goes on, [has its piece](has_taken) or needs none.
static HURRY: AtomicU64 = AtomicU64::new(0);

const _: () = assert!(SLOTS <= u64::BITS as usize);

/// [`OPEN`] has this once more for each time that there was room again: that can be over before the watchdog looks, or while it
/// does. In one number, so nobody sees the room gone without having seen that it was there.
const ROOM: usize = 1 << 40;

/// How often there had been room at the last [`look`].
static SEEN: AtomicUsize = AtomicUsize::new(0);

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
    // The system may put the range anywhere, and V8 uses only whole steps.
    END.store((start + len) / PIECE * PIECE, Ordering::Relaxed);
    START.store(start.next_multiple_of(PIECE), Ordering::Release);
}

/// The steps that these addresses begin in, or `None` if they are not in the range.
fn steps(start: usize, len: usize) -> Option<std::ops::Range<usize>> {
    let range = START.load(Ordering::Acquire);
    let from = start
        .checked_sub(range)
        .filter(|_| range != 0 && start < END.load(Ordering::Relaxed))?;
    let all = (END.load(Ordering::Relaxed) - range) / PIECE;
    Some(from / PIECE..(from + len).div_ceil(PIECE).min(all))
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
    let (taken, behind) = OWNERS[steps.start..].split_at(steps.len());
    for (i, owner) in taken.iter().enumerate() {
        let follows = if i > 0 && mark != 0 { FOLLOWS } else { 0 };
        unmark(owner.swap(mark | follows, Ordering::Relaxed));
    }
    // What is left of a longer piece that was here. Without its first step it would be taken for a part of this one.
    for owner in behind {
        let mark = owner.load(Ordering::Relaxed);
        if mark & FOLLOWS == 0 {
            break;
        }
        take_off(owner, mark);
    }
    let Some((code, slot)) = program else {
        return true;
    };
    MARKED[slot].fetch_add((bytes / PIECE) as u64, Ordering::Relaxed);
    code.open.fetch_add(bytes, Ordering::SeqCst);
    if code.is_lost.load(Ordering::SeqCst) {
        code.stays();
    }
    add(bytes);
    true
}

/// V8 has collected garbage for something it finds no room for. After the last of these collections it tries once more, and gives up the
/// program if there is still none, whose thread is lost then. V8 does not say which one is the last, and others can take the room
/// meanwhile. So the program comes here after each, and has [`LONGEST_WAIT`] for all together: `left` is what is left of it.
///
/// If the range is nearly full, those that were told to stop are about to leave it, and this waits until they have. Also if there is
/// room once the first of them is gone: V8 needs it in one piece, does not say how long that is, and may find it only when the next one
/// has left too. There can always be a next one, so [`PATIENCE`] after it has let room pass for the first time a program takes the next
/// that it finds, if nobody else has the turn then. It lets none pass once it has its turn or no time left.
///
/// One program goes on at a time, also if there is still room: several that need much could find it at the same moment, and it is enough
/// for one. The next one goes on once that one [has its piece](has_taken) or needs it no more, or has had [`LONGEST_WAIT`] for that.
/// Whoever has no time left before goes on without a turn.
///
/// For the thread of the program, which holds no lock here that another one needs to stop. Returns whether it is its turn.
pub(crate) fn wait_for_room(slot: usize, left: &Cell<Duration>) -> bool {
    wait_with(slot, left, PATIENCE)
}

/// `patience`: for how long after the first time it lets room pass while others are about to go.
fn wait_with(slot: usize, left: &Cell<Duration>, patience: Duration) -> bool {
    let mut let_pass_first = None;
    let mut may_go_on = || {
        if is_enough_for_all() {
            return true;
        }
        #[cfg(all(test, feature = "ptrcomp"))]
        tests::takes_its_turn();
        let had_its_turn = whose(TAKES.load(Ordering::Relaxed)) == Some(slot);
        // In this order: whoever had the turn before has opened its piece in between.
        if !takes_its_turn(slot) {
            return false;
        }
        let mut has_room = open() <= MARK;
        if has_room && !had_its_turn && !left.get().is_zero() {
            let now = Instant::now();
            // Not for this one, which can have been told to stop too.
            let others_go = about_to_go(now) & !(1 << slot) != 0;
            has_room = !others_go || now - *let_pass_first.get_or_insert(now) >= patience;
        }
        if !has_room {
            // The others wait for the room too, not for this one.
            ends_its_turn(slot);
        }
        has_room
    };
    if may_go_on() {
        // It may have waited in vain before, and its collection has made the room since.
        is_not_in_a_hurry(slot);
        return true;
    }
    counts::waits_for_code();
    #[cfg(all(test, feature = "ptrcomp"))]
    tests::waits();
    let until = Instant::now() + left.get();
    let mut short_since = None;
    loop {
        let now = Instant::now();
        left.set(until.saturating_duration_since(now));
        if let Some(short_for) = short_for(&mut short_since, now)
            && has_no_time(left.get(), short_for)
        {
            HURRY.fetch_or(1 << slot, Ordering::Relaxed);
        }
        let may_go_on = may_go_on();
        if may_go_on || now >= until {
            // V8 tries once more in any case. Without room it is still in a hurry. With room it goes on beside the one that has the turn.
            if may_go_on || open() <= MARK {
                is_not_in_a_hurry(slot);
            }
            return may_go_on;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

/// Whether the program in this slot has the turn now. It gets it if nobody has it, or if another one has had it for [`LONGEST_WAIT`]: that
/// one may need none, or be lost.
fn takes_its_turn(slot: usize) -> bool {
    let takes = TAKES.load(Ordering::Relaxed);
    if whose(takes) == Some(slot) {
        return true;
    }
    let now = after_began(Instant::now());
    if takes != 0 && now.saturating_sub(takes >> SLOT_BITS) < LONGEST_WAIT.as_micros() as u64 {
        return false;
    }
    let mine = now << SLOT_BITS | (slot as u64 + 1);
    TAKES
        .compare_exchange(takes, mine, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
}

fn whose(takes: u64) -> Option<usize> {
    (takes as usize & ((1 << SLOT_BITS) - 1)).checked_sub(1)
}

/// For how long there has been too much without a break, or `None` if there is not.
fn short_for(since: &mut Option<Instant>, now: Instant) -> Option<Duration> {
    if open() <= MARK {
        *since = None;
        return None;
    }
    Some(now - *since.get_or_insert(now))
}

/// Whether a program that waits, with `left` of its time, can no longer wait until others have collected their garbage. That is after half
/// of its time. It may have spent that on its turn, while there was room. Then those that are asked now have a moment for it: most
/// need less.
fn has_no_time(left: Duration, short_for: Duration) -> bool {
    left <= LONGEST_WAIT / 2 && short_for >= PATIENCE.min(left)
}

/// The program in this slot has its piece, or needs none any more.
pub(crate) fn has_taken(slot: usize) {
    is_not_in_a_hurry(slot);
    ends_its_turn(slot);
}

fn is_not_in_a_hurry(slot: usize) {
    if HURRY.load(Ordering::Relaxed) & 1 << slot != 0 {
        HURRY.fetch_and(!(1 << slot), Ordering::Relaxed);
    }
}

/// If the program in this slot was the one that took room, it is no more.
fn ends_its_turn(slot: usize) {
    let takes = TAKES.load(Ordering::Relaxed);
    if whose(takes) == Some(slot) {
        let _ = TAKES.compare_exchange(takes, 0, Ordering::Release, Ordering::Relaxed);
    }
}

fn add(bytes: usize) {
    // After the program's own: whoever finds this here finds that too, see `look`.
    let before = OPEN.fetch_add(bytes, Ordering::Release) % ROOM;
    if is_news(before, before + bytes) {
        watchdog::wake();
    }
}

fn give_back(bytes: usize) {
    let less = |all: usize| {
        // Below that more often would do no harm, but the watchdog would go through all programs each time.
        let has_room_again = all % ROOM > ASK_AGAIN_BELOW && all % ROOM - bytes <= ASK_AGAIN_BELOW;
        let rooms = if has_room_again { ROOM } else { 0 };
        Some((all - bytes).wrapping_add(rooms))
    };
    let _ = OPEN.try_update(Ordering::Release, Ordering::Relaxed, less);
}

/// Whether the watchdog has to look at once if programs have `all` now and had `before`. It comes back by itself as long as
/// there is too much, which can be too late once there is little left.
fn is_news(before: usize, all: usize) -> bool {
    before <= MARK && all > MARK || all > WAIT_BELOW
}

fn unmark(mark: u8) {
    if let Some(slot) = usize::from(mark & !FOLLOWS).checked_sub(1) {
        MARKED[slot].fetch_sub(1, Ordering::Release);
    }
}

/// Whether nobody would wait for room now.
pub(crate) fn is_enough_for_all() -> bool {
    open() <= ENOUGH_FOR_ALL
}

/// Whether V8 may find no room for the next piece.
pub(crate) fn is_short() -> bool {
    open() > MARK
}

/// Bytes of addresses that programs have in the range.
pub(crate) fn open() -> usize {
    OPEN.load(Ordering::Acquire) % ROOM
}

fn rooms() -> usize {
    OPEN.load(Ordering::Acquire) / ROOM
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
    /// The program of this run has this slot, is of this tenant, and has `heap_bytes` as its limit.
    pub(crate) fn begin(&self, slot: usize, tenant: u32, heap_bytes: usize) {
        self.slot.store(slot, Ordering::Relaxed);
        self.tenant.store(tenant, Ordering::Relaxed);
        self.guaranteed
            .store(guaranteed(heap_bytes), Ordering::Relaxed);
    }

    /// V8 says that the program has `small` bytes in pages for many functions, and `large` in functions with steps of
    /// their own. On the thread of the program, not while V8 opens pages for it.
    pub(crate) fn count(&self, slot: usize, small: usize, large: usize) {
        if !cfg!(feature = "ptrcomp") {
            // Each isolate has a range of its own.
            return;
        }
        let mut steps = small.div_ceil(PIECE);
        if large > 0 {
            // No more of them than their bytes allow, nor than we have seen.
            let most = (large / (PIECE / 2)).min(large_steps(slot));
            steps += most.max(large.div_ceil(PIECE));
        }
        self.set(steps * PIECE);
        // Its thread may only have been late, or its isolate still has something to do.
        OUT_OF_REACH[slot].has(steps, self.beyond_its_part(steps * PIECE));
    }

    /// See [`OutOfReach::counts`].
    fn beyond_its_part(&self, open: usize) -> u64 {
        let beyond = open.saturating_sub(self.guaranteed.load(Ordering::Relaxed));
        u64::from(self.tenant.load(Ordering::Relaxed)) << TENANT | (beyond / PIECE) as u64
    }

    /// The steps the program has in the range, in bytes: also those V8 has opened since it was asked.
    pub(crate) fn taken(&self) -> usize {
        self.open.load(Ordering::Relaxed)
    }

    /// Only the thread of the program changes it.
    fn set(&self, open: usize) {
        let before = self.open.load(Ordering::Relaxed);
        if open > before {
            self.open.store(open, Ordering::SeqCst);
            add(open - before);
        } else if open < before {
            // In this order: see `look`.
            give_back(before - open);
            self.open.store(open, Ordering::SeqCst);
        }
    }

    /// The program is to collect its garbage for this. [`Control::ask_to_collect`](crate::control::Control::ask_to_collect)
    /// tells it, after this.
    pub(crate) fn ask(&self) {
        self.asked.store(ASKED, Ordering::Relaxed);
    }

    /// For tests: as when there was room.
    #[cfg(test)]
    pub(crate) fn forget_asking(&self) {
        self.asked.store(NOT_ASKED, Ordering::Relaxed);
    }

    /// For tests: as if it had all that there may be.
    #[cfg(test)]
    pub(crate) fn fill_to_the_mark_for_tests(&self) {
        self.set(MARK);
    }

    /// For tests: as if it had more than that.
    #[cfg(test)]
    pub(crate) fn fill_for_tests(&self) {
        self.set(MARK + PIECE);
    }

    /// Whether the program was asked to collect its garbage for this, and has not yet.
    pub(crate) fn is_asked(&self) -> bool {
        self.asked.load(Ordering::Relaxed) == ASKED
    }

    /// The program was asked, but a collection could take too long, as it knows only now. It is not asked again before there was
    /// room, also if its heap gets smaller: it could go on like that, and nobody else would be asked or stopped.
    pub(crate) fn cannot_collect(&self) {
        let _ = self.asked.compare_exchange(
            ASKED,
            CANNOT_COLLECT,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }

    /// The program was asked, and has collected its garbage. Whoever sees that sees also what it has now: [`look`] would
    /// stop it for what it had.
    pub(crate) fn has_collected(&self) {
        let _ =
            self.asked
                .compare_exchange(ASKED, HAS_COLLECTED, Ordering::Release, Ordering::Relaxed);
    }

    /// Its thread is lost, and most likely never gives back what it has. It can even open more. Can be called more than once.
    pub(crate) fn lose(&self) {
        self.is_lost.store(true, Ordering::SeqCst);
        self.stays();
    }

    /// The program has come to its end, and its isolate goes next. Not if its thread is lost: then another one says the end.
    pub(crate) fn goes(&self) {
        if !self.is_lost.load(Ordering::Relaxed) {
            self.is_out_of_reach(|| after_began(Instant::now()));
        }
    }

    /// The program has come to its end, and its isolate does not go yet.
    pub(crate) fn stays(&self) {
        self.is_out_of_reach(|| 0);
    }

    /// Whoever says that a program is lost does so on another thread. So what it has can change, or be gone, between the two. That is
    /// seen here, or the thread of the program sees what is written here: hence the one order for all of these.
    fn is_out_of_reach(&self, goes_since: impl FnOnce() -> u64) {
        let mut open = self.open.load(Ordering::SeqCst);
        if open == 0 {
            // It may have no slot, not yet or not any more.
            return;
        }
        let place = &OUT_OF_REACH[self.slot.load(Ordering::Relaxed)];
        let since = goes_since() << STEPS;
        loop {
            place
                .counts
                .store(self.beyond_its_part(open), Ordering::Relaxed);
            // Nothing at all if it is gone: `since` is 0 whenever another thread can say this.
            let what = since | (open / PIECE) as u64;
            place.what.store(what, Ordering::SeqCst);
            let now = self.open.load(Ordering::SeqCst);
            if now == open {
                return;
            }
            open = now;
        }
    }

    /// Its isolate is gone, and its pages with it.
    pub(crate) fn end(&self, slot: usize) {
        // In this order: see `look`.
        self.set(0);
        let place = &OUT_OF_REACH[slot];
        if !place.is_empty() {
            place.what.store(0, Ordering::SeqCst);
        }
        if place.told.load(Ordering::Relaxed) != 0 {
            place.told.store(0, Ordering::Release);
        }
        has_taken(slot);
        // Whoever has this slot next sees that the last mark is gone, as we do.
        if MARKED[slot].load(Ordering::Acquire) == 0 {
            return;
        }
        for owner in &OWNERS {
            let mark = owner.load(Ordering::Relaxed);
            if usize::from(mark & !FOLLOWS) == slot + 1 {
                take_off(owner, mark);
            }
        }
    }
}

/// Whether `since` is no longer ago than `patience`. Not if it is 0.
fn is_within(since: u64, now: Instant, patience: Duration) -> bool {
    since != 0 && after_began(now) < since + patience.as_micros() as u64
}

/// One bit for each slot whose isolate [is about to go](OutOfReach::is_about_to_go).
fn about_to_go(now: Instant) -> u64 {
    let bit = |(slot, place): (usize, &OutOfReach)| u64::from(place.is_about_to_go(now)) << slot;
    OUT_OF_REACH.iter().enumerate().map(bit).sum()
}

/// In microseconds, and never 0.
fn after_began(at: Instant) -> u64 {
    at.saturating_duration_since(*BEGAN).as_micros() as u64 + 1
}

impl OutOfReach {
    const fn new() -> Self {
        Self {
            what: AtomicU64::new(0),
            counts: AtomicU64::new(0),
            told: AtomicU64::new(0),
        }
    }

    /// Whether the isolate here is mostly gone in a moment: its program has come to its end, or was told to stop, no longer than
    /// [`PATIENCE`] ago.
    fn is_about_to_go(&self, now: Instant) -> bool {
        let told = self.told.load(Ordering::Acquire);
        self.look(now, PATIENCE).is_ok() || is_within(told, now, PATIENCE)
    }

    fn is_empty(&self) -> bool {
        self.what.load(Ordering::SeqCst) == 0
    }

    /// If there is such a program here, it has `steps` now. `counts`: see there.
    fn has(&self, steps: usize, counts: u64) {
        if self.is_empty() {
            return;
        }
        self.counts.store(counts, Ordering::Relaxed);
        let has = |what| what >> STEPS << STEPS | steps as u64;
        self.what.update(Ordering::Release, Ordering::Relaxed, has);
    }

    /// What it has that is about to go, in bytes of addresses, or else what counts for its tenant. How long an isolate takes to go is up to
    /// the guest: it can leave a million small buffers. So one that has not gone within `patience` counts as if it stays.
    fn look(&self, now: Instant, patience: Duration) -> Result<usize, Holds> {
        let what = self.what.load(Ordering::Acquire);
        let since = what >> STEPS;
        if is_within(since, now, patience) {
            return Ok(what as usize % (1 << STEPS) * PIECE);
        }
        let counts = if what == 0 {
            0
        } else {
            self.counts.load(Ordering::Relaxed)
        };
        Err(Holds::out_of_reach(
            (counts >> TENANT) as u32,
            counts as u32 as usize * PIECE,
        ))
    }
}

/// Whoever takes a mark away takes it off the count: another thread may be opening the step.
fn take_off(owner: &AtomicU8, mark: u8) {
    let taken = owner.compare_exchange(mark, 0, Ordering::Relaxed, Ordering::Relaxed);
    if taken.is_ok() {
        unmark(mark);
    }
}

/// How many steps the program on this thread has in pieces for one long function. Takes the mark off those that V8 has closed.
///
/// The system fills closed ones with zeros on Linux, and V8 never leaves the first two words of a piece at zero: there are its
/// flags and its number. macOS may leave them as they were for a while. Then the count stays the most it can be.
fn large_steps(slot: usize) -> usize {
    let start = START.load(Ordering::Acquire);
    let (mut is_closed, mut is_large, mut found) = (false, false, 0);
    for (step, owner) in OWNERS.iter().enumerate() {
        let mark = owner.load(Ordering::Relaxed);
        if usize::from(mark & !FOLLOWS) != slot + 1 {
            // If the rest of a longer piece still follows, that was closed.
            is_closed = true;
            continue;
        }
        if mark & FOLLOWS == 0 {
            let words = ptr::with_exposed_provenance_mut::<u64>(start + step * PIECE);
            let [flags, number] = [0, 1].map(|i| {
                // SAFETY: a step with a mark was opened, so it is readable. It stays so when V8 closes it: V8 gives the memory
                // back (`PageFreeingMode::kDiscard` in its `src/heap/code-range.cc`), but neither the addresses nor the right to
                // read them. A step has more than two words, and starts at a multiple of 8. If V8 has closed it and opens it
                // again for another program, that one may write there meanwhile. V8 does so without atomics, so by the letter of the
                // language that is a race. On the machines we build for a whole word is read or written at once. So each read
                // finds the old word or the new one, and what it finds decides about a count only.
                unsafe { AtomicU64::from_ptr(words.add(i)) }.load(Ordering::Relaxed)
            });
            is_closed = flags == 0 && number == 0;
            is_large = flags & LARGE_PAGE != 0;
        }
        if is_closed {
            take_off(owner, mark);
        } else if is_large {
            found += 1;
        }
    }
    found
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
    let is_in_a_hurry = HURRY.swap(0, Ordering::Relaxed) != 0;
    let had_room = rooms();
    if SEEN.swap(had_room, Ordering::Relaxed) != had_room {
        for run in runs {
            let asked = &run.control.memory.javascript.asked;
            asked.store(NOT_ASKED, Ordering::Relaxed);
        }
    }
    if open() <= MARK {
        return Look::default();
    }
    // Before all that is read of what they have. One that is ready with its collection only after this is looked at again.
    let asked: Vec<u8> = runs
        .iter()
        .map(|run| run.control.memory.javascript.asked.load(Ordering::Acquire))
        .collect();
    let open = open();
    let again = Look {
        is_too_much: true,
        asks: None,
    };
    let patience = if open <= WAIT_BELOW {
        PATIENCE
    } else {
        PATIENCE_WITHOUT_ROOM
    };
    // Those that have more than their part, the first to go first. Nobody if there is enough without those that go anyway.
    let in_turn = |is_backwards: bool| {
        let (mut running, mut holds, mut stay) = (Vec::new(), Vec::new(), Vec::new());
        let mut goes = 0;
        // Before and after: what one opens that is about to go is not in what has been read of it.
        let before = self::open();
        for at in 0..runs.len() {
            let at = if is_backwards {
                runs.len() - 1 - at
            } else {
                at
            };
            let (run, asked) = (&runs[at], &asked[at]);
            let code = &run.control.memory.javascript;
            if !OUT_OF_REACH[code.slot.load(Ordering::Relaxed)].is_empty() {
                continue;
            }
            let has = code.open.load(Ordering::Acquire);
            #[cfg(all(test, feature = "ptrcomp"))]
            tests::has_read(code);
            if run.control.leaves_soon(now, patience) {
                goes += has;
                continue;
            }
            let tenant = run.control.memory.tenant();
            let counts = has.saturating_sub(code.guaranteed.load(Ordering::Relaxed));
            if run.control.is_stopped() {
                // It stops late, or an exception has ended it and it hears no order any more.
                stay.push(Holds::out_of_reach(tenant, counts));
            } else {
                holds.push(Holds {
                    tenant,
                    counts,
                    gains: has,
                    is_in_reach: true,
                });
                running.push((run, code, *asked));
            }
        }
        // In this order: what is gone meanwhile is taken off twice, and not left in.
        for place in &OUT_OF_REACH {
            match place.look(now, patience) {
                Ok(going) => goes += going,
                Err(stays) => stay.push(stays),
            }
        }
        if self::open().min(before).saturating_sub(goes) <= MARK {
            return Vec::new();
        }
        if is_backwards {
            // Among those that have the same, the place decides.
            running.reverse();
            holds.reverse();
        }
        // They are never chosen, so all that are have their place in `running`.
        holds.append(&mut stay);
        let in_turn = choose::largest(&holds, usize::MAX);
        in_turn.into_iter().map(|at| running[at]).collect()
    };
    loop {
        let before = in_turn(false);
        #[cfg(all(test, feature = "ptrcomp"))]
        tests::has_measured();
        // The programs are read one after the other, and go on meanwhile. So one that has less than another could seem to have the
        // most, or one could be stopped for what is gone. Whoever goes first both times has to. The numbers may change: others
        // open something all the time. The second time they are read backwards. So each other one is read once before the first one and
        // once after it, and has really less at one of the two if it only grows or only shrinks meanwhile. And if there was much room, who
        // has been asked is asked again before anybody is stopped.
        let in_turn = in_turn(true);
        let [before, first] = [&before, &in_turn].map(|them| them.first().copied());
        let Some((first, _, first_asked)) = first else {
            return again;
        };
        if before.is_none_or(|(run, ..)| !Arc::ptr_eq(run, first)) || rooms() != had_room {
            return again;
        }
        if open <= WAIT_BELOW && !is_in_a_hurry {
            // Whoever was asked before has its time first.
            let has_time = |run: &Running| {
                let at = run.control.asked_at();
                // If that is not known, it was collecting for another reason when it was asked, and now does so for this.
                at.is_none_or(|at| now < at + TO_COLLECT)
            };
            if (in_turn.iter()).any(|(run, _, asked)| *asked == ASKED && has_time(run)) {
                return again;
            }
            // Told to stop while it collects, a program with a large heap could be lost, and among strangers the process with
            // it. So somebody else is asked.
            let next = in_turn.iter().find(|(run, _, asked)| {
                *asked == NOT_ASKED && !run.control.garbage.may_take_long()
            });
            if first_asked != HAS_COLLECTED
                && let Some((run, code, _)) = next
            {
                code.ask();
                return Look {
                    asks: Some(Arc::clone(run)),
                    ..again
                };
            }
        }
        let slot = first.control.memory.javascript.slot.load(Ordering::Relaxed);
        OUT_OF_REACH[slot]
            .told
            .store(after_began(now), Ordering::Relaxed);
        first.control.memory.stop_for_all();
    }
}

#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::allocator::Budget;
    use crate::control::Stop;
    use crate::heap::Hold;
    use crate::lost::Lost;
    use crate::outcome::GuestError;
    use crate::run::tests::{is_alone, running};

    type EachRead = Box<dyn FnMut(&Code)>;

    thread_local! {
        /// What happens the next time that [`look`] on this thread knows what the programs have, and not yet whom to take.
        static ONCE_MEASURED: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
        /// What happens each time that [`look`] on this thread has read what a program has.
        static EACH_TIME_IT_READS: RefCell<Option<EachRead>> = const { RefCell::new(None) };
        /// How often this thread has waited for room.
        pub(crate) static WAITS: Cell<u32> = const { Cell::new(0) };
        /// What happens the next time that this thread is about to look whether it has its turn.
        static ONCE_IT_TAKES_ITS_TURN: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
        /// What happens the next time that this thread begins to wait for room.
        pub(crate) static ONCE_IT_WAITS: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
    }

    pub(super) fn waits() {
        WAITS.set(WAITS.get() + 1);
        if let Some(happens) = ONCE_IT_WAITS.take() {
            happens();
        }
    }

    pub(super) fn takes_its_turn() {
        if let Some(happens) = ONCE_IT_TAKES_ITS_TURN.take() {
            happens();
        }
    }

    pub(super) fn has_read(code: &Code) {
        EACH_TIME_IT_READS.with_borrow_mut(|happens| {
            if let Some(happens) = happens {
                happens(code);
            }
        });
    }

    pub(super) fn has_measured() {
        if let Some(happens) = ONCE_MEASURED.take() {
            happens();
        }
    }

    /// Where V8 would have put the range. Not at a whole step: the first one that is whole is the next.
    const START: usize = (1 << 40) - 4096;

    /// The range is made up, and one that is not there has so much of it that little more fits below the mark. Where the rest begins.
    pub(crate) fn nearly_full() -> usize {
        reserved(START, RANGE_BYTES);
        Code::default().set(MARK - 8 * PIECE);
        at(0)
    }

    /// How many steps are about to go.
    pub(crate) fn going() -> usize {
        let look = |place: &OutOfReach| place.look(Instant::now(), Duration::from_secs(60));
        OUT_OF_REACH
            .iter()
            .filter_map(|place| look(place).ok())
            .sum::<usize>()
            / PIECE
    }

    /// The slot of the program that takes room now.
    pub(crate) fn takes() -> Option<usize> {
        whose(TAKES.load(Ordering::Relaxed))
    }

    /// As if the program that has the turn had just got it, however slowly this test goes on.
    fn it_has_just_begun() {
        TAKES.fetch_or(1 << 63, Ordering::Relaxed);
    }

    fn at(step: usize) -> usize {
        (1 << 40) + step * PIECE
    }

    /// A program of `tenant` with `heap` MiB on its heap that has opened `mib` of a range that is made up, from `from` on.
    fn with_code(tenant: u32, heap: usize, from: usize, mib: usize) -> Arc<Running> {
        let (run, hears) = running(tenant);
        // Whoever gives it up tells somebody.
        std::mem::forget(hears);
        let control = &run.control;
        control.garbage.begin(0, &Budget::new(usize::MAX));
        control.garbage.grown(heap * MIB);
        // Not one of the first: those the tests give out themselves.
        static SLOT: AtomicUsize = AtomicUsize::new(SLOTS / 2);
        let slot = SLOT.fetch_add(1, Ordering::Relaxed);
        control.memory.javascript.begin(slot, tenant, 128 * MIB);
        let code = Some((&control.memory.javascript, slot));
        assert!(opened(code, at(from * MIB / PIECE), mib * MIB));
        run
    }

    fn code_of(run: &Arc<Running>) -> &Code {
        &run.control.memory.javascript
    }

    /// What the watchdog does. Which of `runs` is asked, if one is.
    fn asks(runs: &[Arc<Running>]) -> Option<usize> {
        asks_at(runs, Instant::now())
    }

    fn asks_at(runs: &[Arc<Running>], now: Instant) -> Option<usize> {
        let found = look(runs, now).asks?;
        assert!(found.control.ask_to_collect(now));
        runs.iter().position(|run| Arc::ptr_eq(run, &found))
    }

    /// All were asked before.
    fn have_collected(runs: &[Arc<Running>]) {
        for run in runs {
            code_of(run).ask();
            code_of(run).has_collected();
        }
    }

    fn are_over<const N: usize>(runs: &[Arc<Running>; N]) -> [bool; N] {
        runs.each_ref().map(|run| run.control.memory.is_over())
    }

    fn open_of(code: &Code) -> usize {
        code.open.load(Ordering::Relaxed) / PIECE
    }

    /// What V8 writes at the beginning of a piece, or the zeros that are there when it has closed one.
    fn write(range: &[AtomicU64], step: usize, words: [u64; 2]) {
        for (i, word) in words.into_iter().enumerate() {
            range[step * PIECE / 8 + i].store(word, Ordering::Relaxed);
        }
    }

    /// V8 is not there: the range is our own.
    #[test]
    fn it_counts_addresses_and_never_too_few() {
        if !is_alone("code::tests::it_counts_addresses_and_never_too_few") {
            return;
        }
        let range: Vec<AtomicU64> = std::iter::repeat_with(AtomicU64::default)
            .take(20 * PIECE / 8)
            .collect();
        let start = range.as_ptr().expose_provenance();
        reserved(start, RANGE_BYTES);
        let whole = start.next_multiple_of(PIECE);
        let range = &range[(whole - start) / 8..];
        let at = |step| whole + step * PIECE;
        let (first, second) = (Code::default(), Code::default());
        assert!(!opened(Some((&first, 0)), at(0) - PIECE, PIECE));
        assert!(!opened(Some((&first, 0)), at(0) + RANGE_BYTES, PIECE));
        // V8 opens nothing in the last step, which is not whole: a part of it is not in the range, and may be somebody else's.
        let last = RANGE_BYTES / PIECE - usize::from(whole != start);
        assert!(!opened(Some((&first, 0)), at(last), PIECE));
        assert_eq!(open(), 0);

        // A page for small functions, eight large ones in a step each, and one in three.
        assert!(opened(Some((&first, 0)), at(0), PIECE));
        write(range, 0, [1, 1]);
        for step in 1..9 {
            assert!(opened(Some((&first, 0)), at(step), 180 << 10));
            write(range, step, [LARGE_PAGE, 1]);
        }
        assert!(opened(Some((&first, 0)), at(9), 2 * PIECE + 1));
        write(range, 9, [LARGE_PAGE | 1, 1]);
        assert_eq!((open_of(&first), open()), (12, 12 * PIECE));

        // All are still there. Their bytes alone would be 9 steps, or up to 17.
        let large = 8 * (180 << 10) + 2 * PIECE + 4096;
        first.count(0, PIECE, large);
        assert_eq!(open_of(&first), 12);
        // Two large ones are left. Their bytes allow for no more than that.
        first.count(0, PIECE, 2 * (180 << 10));
        assert_eq!(open_of(&first), 3);
        // V8 has closed all but three. By their bytes there could be four.
        for step in 4..10 {
            write(range, step, [0, 0]);
        }
        first.count(0, PIECE, 3 * (180 << 10));
        assert_eq!(open_of(&first), 4);
        assert_eq!(MARKED[0].load(Ordering::Relaxed), 4);
        first.count(0, PIECE, 0);
        assert_eq!(open_of(&first), 1);

        // V8 opens closed ones for another.
        for step in 1..9 {
            assert!(opened(Some((&second, 1)), at(step), PIECE));
        }
        assert_eq!(MARKED[0].load(Ordering::Relaxed), 1);
        assert_eq!(MARKED[1].load(Ordering::Relaxed), 8);
        assert_eq!(open(), 9 * PIECE);
        first.end(0);
        assert_eq!(MARKED[0].load(Ordering::Relaxed), 0);
        assert_eq!(open(), 8 * PIECE);
        second.end(1);
        assert_eq!(open(), 0);
        assert!(OWNERS.iter().all(|it| it.load(Ordering::Relaxed) == 0));

        // Without a mark it counts what V8 says.
        let third = Code::default();
        third.count(2, 0, 2 * PIECE + 1);
        assert_eq!(open_of(&third), 3);
        third.end(2);

        // A short piece where a long one was. The rest of that is nobody's.
        assert!(opened(Some((&first, 0)), at(0), 3 * PIECE));
        first.count(0, 0, 0);
        assert!(opened(Some((&first, 0)), at(0), 180 << 10));
        write(range, 0, [LARGE_PAGE, 1]);
        assert_eq!(MARKED[0].load(Ordering::Relaxed), 1);
        first.end(0);

        // Another thread is opening the first step of a long piece that was closed, and has not yet come to the rest.
        assert!(opened(Some((&first, 0)), at(0), PIECE));
        write(range, 0, [LARGE_PAGE, 1]);
        assert!(opened(Some((&first, 0)), at(1), 3 * PIECE));
        OWNERS[1].store(2, Ordering::Relaxed);
        MARKED[0].fetch_sub(1, Ordering::Relaxed);
        assert_eq!(large_steps(0), 1);
        assert_eq!(MARKED[0].load(Ordering::Relaxed), 1);
        OWNERS[1].store(0, Ordering::Relaxed);
        first.end(0);
        assert_eq!(rooms(), 0, "the room was never short");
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

    /// A small collection can make its heap smaller each time, so it could be asked for ever.
    #[test]
    fn whoever_could_not_collect_is_not_asked_again_and_the_others_are() {
        if !is_alone("code::tests::whoever_could_not_collect_is_not_asked_again_and_the_others_are")
        {
            return;
        }
        reserved(START, RANGE_BYTES);
        let half = MARK / MIB / 2;
        let runs = [
            with_code(1, 20, 0, half + 2),
            with_code(2, 20, half + 2, half),
        ];
        assert_eq!(asks(&runs), Some(0));
        code_of(&runs[0]).cannot_collect();
        assert_eq!(asks(&runs), Some(1));
        code_of(&runs[1]).cannot_collect();
        assert_eq!(asks(&runs), None);
        assert_eq!(are_over(&runs), [true, false]);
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

    /// Its isolate goes at once, and with it what it has.
    #[test]
    fn nobody_is_stopped_for_a_program_that_has_come_to_its_end() {
        if !is_alone("code::tests::nobody_is_stopped_for_a_program_that_has_come_to_its_end") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let half = MARK / MIB / 2;
        let runs = [
            with_code(1, 1, 0, half + 2),
            with_code(2, 1, half + 2, half),
        ];
        code_of(&runs[1]).ask();
        code_of(&runs[1]).has_collected();
        assert!(runs[0].control.finish().is_ok());
        assert_eq!(asks(&runs), None);
        assert_eq!(are_over(&runs), [false, false]);
    }

    /// Nor does what it has count against its tenant.
    #[test]
    fn whoever_has_come_to_its_end_does_not_make_its_tenant_the_largest() {
        if !is_alone(
            "code::tests::whoever_has_come_to_its_end_does_not_make_its_tenant_the_largest",
        ) {
            return;
        }
        reserved(START, RANGE_BYTES);
        let quarter = MARK / MIB / 4;
        let runs = [
            with_code(1, 1, 0, quarter + 1),
            with_code(2, 1, quarter + 1, quarter + 3),
            with_code(3, 1, 2 * quarter + 4, quarter),
            with_code(4, 1, 3 * quarter + 4, quarter),
            with_code(1, 1, 4 * quarter + 4, guaranteed(128 * MIB) / MIB + 4),
        ];
        have_collected(&runs);
        assert!(runs[4].control.finish().is_ok());
        look(&runs, Instant::now());
        assert_eq!(are_over(&runs), [false, true, false, false, false]);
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
        let before = Instant::now();
        late.control.stop(Stop::Cancelled);
        let after = Instant::now();
        let is_stopped_at = |time| {
            look(&runs, time);
            other.control.memory.is_over()
        };
        let code = Some((code_of(other), 2));
        assert!(opened(
            code,
            at(2 * half * MIB / PIECE),
            WAIT_BELOW - open()
        ));
        assert!(!is_stopped_at(before + 2 * PATIENCE_WITHOUT_ROOM));
        assert!(opened(code, at(WAIT_BELOW / PIECE), PIECE));
        assert!(!is_stopped_at(before + PATIENCE_WITHOUT_ROOM / 2));
        assert!(is_stopped_at(after + PATIENCE_WITHOUT_ROOM));
    }

    /// Its own times stand meanwhile, up to five seconds. But the range is as full as before.
    #[test]
    fn whoever_stands_still_after_its_stop_is_not_waited_for_any_longer() {
        if !is_alone(
            "code::tests::whoever_stands_still_after_its_stop_is_not_waited_for_any_longer",
        ) {
            return;
        }
        reserved(START, RANGE_BYTES);
        let half = MARK / MIB / 2;
        let runs = [
            with_code(1, 1, 0, half + 4),
            with_code(2, 1, half + 4, half),
        ];
        have_collected(&runs);
        let stopped = &runs[0].control;
        stopped.stop(Stop::Cancelled);
        stopped.stand_still(|| {
            look(&runs, Instant::now() + PATIENCE);
        });
        assert!(are_over(&runs)[1]);
    }

    /// How long an isolate takes to go is up to the guest: it can leave a million small buffers. Its run has ended, so it is not among
    /// those that the watchdog looks at.
    #[test]
    fn whoever_goes_slowly_is_waited_for_only_while_there_is_room() {
        if !is_alone("code::tests::whoever_goes_slowly_is_waited_for_only_while_there_is_room") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let half = MARK / MIB / 2;
        let gone = with_code(1, 1, 0, half);
        let runs = [with_code(2, 1, half, half), with_code(3, 1, 2 * half, 4)];
        have_collected(&runs);
        let before = Instant::now();
        code_of(&gone).goes();
        let after = Instant::now();
        look(&runs, before + 2 * PATIENCE_WITHOUT_ROOM);
        assert_eq!(are_over(&runs), [false, false]);
        look(&runs, after + PATIENCE);
        assert_eq!(are_over(&runs), [true, false]);

        for run in &runs {
            code_of(run).set(0);
        }
        let more = RESERVE / MIB / 4 + 4;
        let runs = [with_code(4, 1, half, half + more)];
        have_collected(&runs);
        assert!(open() > WAIT_BELOW);
        look(&runs, before + PATIENCE_WITHOUT_ROOM / 2);
        assert_eq!(are_over(&runs), [false]);
        look(&runs, after + PATIENCE_WITHOUT_ROOM);
        assert_eq!(are_over(&runs), [true]);
    }

    fn counts_of_what_stays(slot: usize) -> usize {
        match OUT_OF_REACH[slot].look(Instant::now(), PATIENCE) {
            Ok(_) => panic!("it goes"),
            Err(stays) => stays.counts,
        }
    }

    /// No order reaches that program any more, whatever the reason. Its tenant has the most, but the other one has the largest
    /// program that can still be stopped.
    fn a_tenant_pays_for(cannot_be_stopped: impl Fn(&Arc<Running>)) {
        reserved(START, RANGE_BYTES);
        let part = guaranteed(128 * MIB) / MIB;
        let rest = MARK / MIB - 5 * part;
        let runs = [
            with_code(1, 1, 0, 2 * part),
            with_code(2, 1, 2 * part, 3 * part),
            with_code(1, 1, 5 * part, rest + 4),
        ];
        have_collected(&runs);
        cannot_be_stopped(&runs[2]);
        // Its run has ended: then the watchdog does not know it any more.
        let is_known = runs[2].control.is_stopped();
        look(
            &runs[..if is_known { 3 } else { 2 }],
            Instant::now() + PATIENCE,
        );
        assert_eq!(are_over(&runs)[..2], [true, false]);
    }

    #[test]
    fn a_tenant_pays_for_an_isolate_that_goes_slowly() {
        if !is_alone("code::tests::a_tenant_pays_for_an_isolate_that_goes_slowly") {
            return;
        }
        a_tenant_pays_for(|run| assert!(run.control.finish().is_ok()));
    }

    #[test]
    fn a_tenant_pays_for_a_program_that_stops_late() {
        if !is_alone("code::tests::a_tenant_pays_for_a_program_that_stops_late") {
            return;
        }
        a_tenant_pays_for(|run| run.control.stop(Stop::Cancelled));
    }

    #[test]
    fn a_tenant_pays_for_its_lost_program() {
        if !is_alone("code::tests::a_tenant_pays_for_its_lost_program") {
            return;
        }
        a_tenant_pays_for(|run| {
            let code = code_of(run);
            run.lose(Lost::DidNotStop);
            // It can still open more.
            let slot = code.slot.load(Ordering::Relaxed);
            assert!(opened(
                Some((code, slot)),
                at(RANGE_BYTES / PIECE / 2),
                PIECE
            ));
            let beyond = code.open.load(Ordering::Relaxed) - guaranteed(128 * MIB);
            assert_eq!(counts_of_what_stays(slot), beyond);
        });
    }

    /// Its thread may only have been late, and V8 still collects garbage on it.
    #[test]
    fn a_tenant_does_not_pay_for_what_its_lost_program_has_given_back() {
        if !is_alone("code::tests::a_tenant_does_not_pay_for_what_its_lost_program_has_given_back")
        {
            return;
        }
        reserved(START, RANGE_BYTES);
        let part = guaranteed(128 * MIB) / MIB;
        let lost = with_code(1, 1, 0, MARK / MIB);
        let code = code_of(&lost);
        let slot = code.slot.load(Ordering::Relaxed);
        code.lose();
        for left in [2 * part, 0] {
            code.count(slot, left * MIB, 0);
            let beyond = (left * MIB).saturating_sub(guaranteed(128 * MIB));
            let Err(stays) = OUT_OF_REACH[slot].look(Instant::now(), PATIENCE) else {
                panic!("it does not go");
            };
            assert_eq!(stays.counts, beyond);
        }
        // The same for one whose isolate is about to go.
        let going = with_code(1, 1, 0, 2 * part);
        code_of(&going).goes();
        let slot = code_of(&going).slot.load(Ordering::Relaxed);
        code_of(&going).count(slot, part * MIB, 0);
        let now = Instant::now();
        assert_eq!(
            OUT_OF_REACH[slot].look(now, LONGEST_WAIT).ok(),
            Some(part * MIB)
        );
        code_of(&going).end(slot);
        // Without that, the first one would have to go for its tenant.
        let others = MARK / MIB - 5 * part;
        let runs = [
            with_code(1, 1, 0, 2 * part),
            with_code(2, 1, 2 * part, 3 * part),
            with_code(3, 1, 5 * part, others + 4),
        ];
        // There was room, so the first look only sees that.
        look(&runs, Instant::now());
        have_collected(&runs);
        look(&runs, Instant::now());
        assert_eq!(are_over(&runs), [false, false, true]);
    }

    /// The watchdog looks while one program goes and the next one gets its slot.
    #[test]
    fn a_tenant_does_not_pay_for_the_program_that_had_the_slot_before() {
        if !is_alone("code::tests::a_tenant_does_not_pay_for_the_program_that_had_the_slot_before")
        {
            return;
        }
        let beyond = [(1, 200), (2, 100)];
        let has_seen_enough = AtomicBool::new(false);
        let (mut seen, mut wrong) = ([0; 2], None);
        thread::scope(|threads| {
            threads.spawn(|| {
                while !has_seen_enough.load(Ordering::Relaxed) {
                    for (tenant, beyond) in beyond {
                        let code = Code::default();
                        code.begin(0, tenant, 128 * MIB);
                        code.set(guaranteed(128 * MIB) + beyond * PIECE);
                        code.stays();
                        code.end(0);
                    }
                }
            });
            // Nothing may panic here, or the other thread would go on for ever.
            while wrong.is_none() && seen.iter().any(|&times| times < 10_000) {
                let stays = OUT_OF_REACH[0].look(Instant::now(), PATIENCE).err();
                let Some(stays) = stays.filter(|stays| stays.counts > 0) else {
                    continue;
                };
                let is_there = (stays.tenant, stays.counts / PIECE);
                match beyond.iter().position(|&it| it == is_there) {
                    Some(at) => seen[at] += 1,
                    None => wrong = Some(is_there),
                }
            }
            has_seen_enough.store(true, Ordering::Relaxed);
        });
        assert_eq!(wrong, None);
    }

    /// Whoever gives a program up does so on another thread, and it can come to its end at that moment.
    #[test]
    fn a_tenant_does_not_pay_for_a_program_that_ends_while_it_is_given_up() {
        if !is_alone(
            "code::tests::a_tenant_does_not_pay_for_a_program_that_ends_while_it_is_given_up",
        ) {
            return;
        }
        reserved(START, RANGE_BYTES);
        let run = with_code(1, 1, 0, 100);
        let code = code_of(&run);
        let slot = code.slot.load(Ordering::Relaxed);
        code.is_out_of_reach(|| {
            code.count(slot, 50 * MIB, 0);
            0
        });
        let beyond = 50 * MIB - guaranteed(128 * MIB);
        assert_eq!(counts_of_what_stays(slot), beyond);
        assert!(!OUT_OF_REACH[slot].is_empty());
        OUT_OF_REACH[slot].what.store(0, Ordering::Relaxed);
        code.is_out_of_reach(|| {
            code.end(slot);
            0
        });
        assert!(OUT_OF_REACH[slot].is_empty());
    }

    #[test]
    fn a_tenant_pays_for_an_isolate_that_makes_forms() {
        if !is_alone("code::tests::a_tenant_pays_for_an_isolate_that_makes_forms") {
            return;
        }
        a_tenant_pays_for(|run| {
            assert!(run.control.finish().is_ok());
            code_of(run).stays();
        });
    }

    /// Whoever has collected is stopped if the range fills again, but not if there was room meanwhile. The watchdog may not
    /// have looked then.
    #[test]
    fn whoever_has_collected_is_asked_again_if_there_was_room_that_nobody_saw() {
        if !is_alone(
            "code::tests::whoever_has_collected_is_asked_again_if_there_was_room_that_nobody_saw",
        ) {
            return;
        }
        reserved(START, RANGE_BYTES);
        let runs = [with_code(1, 1, 0, MARK / MIB + 1)];
        let code = code_of(&runs[0]);
        assert_eq!(asks(&runs), Some(0));
        code.set(ASK_AGAIN_BELOW);
        code.set(MARK + PIECE);
        code.has_collected();
        // It was asked before there was room, so that counts no more.
        assert_eq!(asks(&runs), Some(0));
        code.set(ASK_AGAIN_BELOW + PIECE);
        code.has_collected();
        code.set(MARK + PIECE);
        assert_eq!(asks(&runs), None);
        assert_eq!(are_over(&runs), [true]);
    }

    /// The same if that was while the watchdog looks.
    #[test]
    fn whoever_has_collected_is_not_stopped_if_there_is_room_while_the_watchdog_looks() {
        if !is_alone(
            "code::tests::whoever_has_collected_is_not_stopped_if_there_is_room_while_the_watchdog_looks",
        ) {
            return;
        }
        reserved(START, RANGE_BYTES);
        let half = MARK / MIB / 2;
        let runs = [
            with_code(1, 1, 0, half + 20),
            with_code(2, 1, half + 20, half - 19),
        ];
        assert_eq!(asks(&runs), Some(0));
        code_of(&runs[0]).has_collected();
        let other = runs[1].clone();
        ONCE_MEASURED.set(Some(Box::new(move || {
            let has = other.control.memory.javascript.open.load(Ordering::Relaxed);
            code_of(&other).set(has - RESERVE / 2);
            code_of(&other).set(has);
        })));
        assert_eq!(asks(&runs), None);
        assert_eq!(are_over(&runs), [false; 2]);
        assert_eq!(asks(&runs), Some(0));
    }

    /// Whoever has collected and still has the most goes before others are asked: they have less.
    #[test]
    fn nobody_is_asked_for_one_that_has_the_most_and_has_collected() {
        if !is_alone("code::tests::nobody_is_asked_for_one_that_has_the_most_and_has_collected") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let half = MARK / MIB / 2;
        let runs = [
            with_code(1, 1, 0, half + 2),
            with_code(2, 1, half + 2, half),
        ];
        assert_eq!(asks(&runs), Some(0));
        code_of(&runs[0]).has_collected();
        assert_eq!(asks(&runs), None);
        assert_eq!(are_over(&runs), [true, false]);
    }

    /// One look stops as many as it takes. One that did not stop in time is not taken for gone.
    #[test]
    fn beside_one_that_does_not_stop_all_that_have_more_go_at_once() {
        if !is_alone("code::tests::beside_one_that_does_not_stop_all_that_have_more_go_at_once") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let more = MARK / MIB / 11;
        let most = MARK / MIB - more;
        let runs = [
            with_code(1, 1, 0, most),
            with_code(2, 1, most, more + 2),
            with_code(3, 1, most + more + 2, more + 1),
        ];
        runs[0].control.stop(Stop::Cancelled);
        // Its end is said, and its thread is not back.
        runs[0].control.overdue(Hold::new()).unwrap();
        look(&runs, Instant::now());
        assert_eq!(are_over(&runs)[1..], [true, true]);
    }

    #[test]
    fn the_watchdog_looks_at_once_when_it_gets_short_and_at_each_step_when_little_is_left() {
        assert!(!is_news(MARK - PIECE, MARK));
        assert!(is_news(MARK, MARK + PIECE));
        assert!(!is_news(MARK + PIECE, WAIT_BELOW));
        assert!(is_news(WAIT_BELOW, WAIT_BELOW + PIECE));
        assert!(is_news(WAIT_BELOW + PIECE, WAIT_BELOW + 2 * PIECE));
    }

    /// The threads that wait are asked for their answer, not for how long they took.
    #[test]
    fn whoever_finds_no_room_waits_until_others_have_left_and_then_one_takes_it_at_a_time() {
        if !is_alone(
            "code::tests::whoever_finds_no_room_waits_until_others_have_left_and_then_one_takes_it_at_a_time",
        ) {
            return;
        }
        reserved(START, RANGE_BYTES);
        let waits = |slot| wait_for_room(slot, &Cell::new(LONGEST_WAIT));
        let other = with_code(3, 1, 0, ENOUGH_FOR_ALL / MIB);
        // With much room nobody keeps others.
        assert!(waits(1) && waits(2));
        assert_eq!((takes(), WAITS.get()), (None, 0));
        code_of(&other).set(MARK + PIECE);
        let left = Cell::new(Duration::from_millis(1));
        assert!(!wait_for_room(1, &left));
        assert_eq!((left.get(), WAITS.get()), (Duration::ZERO, 1));
        let leaves = other.clone();
        let first = thread::spawn(move || {
            ONCE_IT_WAITS.set(Some(Box::new(move || code_of(&leaves).set(MARK - PIECE))));
            waits(1)
        });
        assert!(first.join().unwrap());
        assert_eq!(takes(), Some(1));
        // V8 collects several times before it tries again. It stays the turn of this one, and no new one begins.
        let since = TAKES.load(Ordering::Relaxed);
        Code::default().count(1, PIECE, 0);
        has_taken(2);
        assert_eq!(takes(), Some(1));
        thread::sleep(Duration::from_millis(1));
        assert!(waits(1));
        assert_eq!((TAKES.load(Ordering::Relaxed), WAITS.get()), (since, 1));
        it_has_just_begun();
        // The next one goes on when that has its piece.
        ONCE_IT_WAITS.set(Some(Box::new(|| has_taken(1))));
        let left = Cell::new(Duration::from_secs(10));
        assert!(wait_for_room(2, &left));
        assert_eq!((takes(), WAITS.get()), (Some(2), 2));
        assert!(!left.get().is_zero());
        // Or has left.
        ONCE_IT_WAITS.set(Some(Box::new(|| Code::default().end(2))));
        assert!(wait_for_room(1, &left));
        assert_eq!((takes(), WAITS.get()), (Some(1), 3));
        assert!(!left.get().is_zero());
        // Others have taken the room meanwhile. Whoever waits in vain keeps nobody.
        code_of(&other).set(MARK + PIECE);
        assert!(!wait_for_room(1, &Cell::new(Duration::ZERO)));
        assert_eq!(takes(), None);
    }

    /// The others are asked to collect their garbage as long as there is time.
    #[test]
    fn whoever_waits_hurries_the_watchdog_only_when_it_has_no_time() {
        let half = LONGEST_WAIT / 2;
        let moment = Duration::from_millis(1);
        assert!(!has_no_time(half + moment, half));
        assert!(has_no_time(half, half));
        // It has waited for its turn, and the room got short only now.
        assert!(!has_no_time(half, PATIENCE - moment));
        assert!(!has_no_time(PATIENCE, moment));
        assert!(has_no_time(moment, moment));
        assert!(has_no_time(Duration::ZERO, Duration::ZERO));
    }

    /// For its turn it can have waited longer than that.
    #[test]
    fn the_time_in_which_there_was_room_hurries_nobody() {
        if !is_alone("code::tests::the_time_in_which_there_was_room_hurries_nobody") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let other = with_code(3, 1, 0, MARK / MIB);
        assert!(wait_for_room(1, &Cell::new(LONGEST_WAIT)));
        ONCE_IT_WAITS.set(Some(Box::new(move || {
            code_of(&other).set(MARK + PIECE);
            // When it has looked at its time once.
            ONCE_IT_TAKES_ITS_TURN.set(Some(Box::new(move || {
                assert_eq!(HURRY.load(Ordering::Relaxed), 0);
                code_of(&other).set(PIECE);
                has_taken(1);
            })));
        })));
        assert!(wait_for_room(2, &Cell::new(LONGEST_WAIT / 2)));
        assert!(ONCE_IT_TAKES_ITS_TURN.take().is_none());
    }

    #[test]
    fn room_in_between_ends_the_time_in_which_there_was_too_much() {
        if !is_alone("code::tests::room_in_between_ends_the_time_in_which_there_was_too_much") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let other = with_code(3, 1, 0, MARK / MIB + 1);
        let (mut since, now) = (None, Instant::now());
        assert_eq!(short_for(&mut since, now), Some(Duration::ZERO));
        assert_eq!(short_for(&mut since, now + PATIENCE), Some(PATIENCE));
        code_of(&other).set(MARK);
        assert_eq!(short_for(&mut since, now + PATIENCE), None);
        code_of(&other).set(MARK + PIECE);
        let again = now + 2 * PATIENCE;
        assert_eq!(short_for(&mut since, again), Some(Duration::ZERO));
        assert_eq!(short_for(&mut since, again + PATIENCE), Some(PATIENCE));
    }

    /// What the one before has opened is known to the next.
    #[test]
    fn nobody_goes_on_with_the_room_of_the_one_before() {
        if !is_alone("code::tests::nobody_goes_on_with_the_room_of_the_one_before") {
            return;
        }
        nearly_full();
        assert!(wait_for_room(1, &Cell::new(LONGEST_WAIT)));
        ONCE_IT_TAKES_ITS_TURN.set(Some(Box::new(|| {
            Code::default().set(9 * PIECE);
            has_taken(1);
        })));
        assert!(!wait_for_room(2, &Cell::new(Duration::ZERO)));
        assert!(ONCE_IT_TAKES_ITS_TURN.take().is_none());
    }

    /// It can be lost, or go on without a piece in one long call. Each of the others would wait for it as long as it can.
    #[test]
    fn whoever_never_ends_its_turn_is_waited_for_once() {
        if !is_alone("code::tests::whoever_never_ends_its_turn_is_waited_for_once") {
            return;
        }
        nearly_full();
        let waits = |slot| wait_for_room(slot, &Cell::new(LONGEST_WAIT));
        let began = Instant::now();
        assert!(waits(1) && waits(2));
        // And not before that. A turn is counted in whole microseconds.
        assert!(began.elapsed() + Duration::from_micros(1) >= LONGEST_WAIT);
        assert_eq!(WAITS.get(), 1);
        has_taken(2);
        assert!(waits(3));
        assert_eq!(WAITS.get(), 1);
    }

    /// There is room. If it took the turn and gave it back, the next one would take room at the same time as the one that has it.
    #[test]
    fn whoever_has_not_waited_for_another_leaves_it_its_turn() {
        if !is_alone("code::tests::whoever_has_not_waited_for_another_leaves_it_its_turn") {
            return;
        }
        nearly_full();
        assert!(wait_for_room(1, &Cell::new(LONGEST_WAIT)));
        it_has_just_begun();
        // A program that was told to stop, and has waited before.
        assert!(!wait_for_room(2, &Cell::new(Duration::ZERO)));
        has_taken(2);
        assert_eq!(takes(), Some(1));
        // Or has a moment left of that. The other one has had no more.
        assert!(!wait_for_room(2, &Cell::new(Duration::from_millis(1))));
        assert_eq!(takes(), Some(1));
        // The turn goes to another one meanwhile, which has just begun.
        ONCE_IT_WAITS.set(Some(Box::new(|| {
            has_taken(1);
            assert!(wait_for_room(3, &Cell::new(LONGEST_WAIT)));
            it_has_just_begun();
        })));
        assert!(!wait_for_room(2, &Cell::new(Duration::from_millis(1))));
        assert_eq!(takes(), Some(3));
        // Or nobody takes it.
        ONCE_IT_WAITS.set(Some(Box::new(|| has_taken(3))));
        assert!(wait_for_room(2, &Cell::new(Duration::ZERO)));
        assert_eq!(takes(), Some(2));
    }

    /// Else that would count as time in which it could have taken room, and the next one would not wait for it.
    #[test]
    fn whoever_waits_for_room_has_no_turn_yet() {
        if !is_alone("code::tests::whoever_waits_for_room_has_no_turn_yet") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let other = with_code(3, 1, 0, MARK / MIB + 1);
        ONCE_IT_WAITS.set(Some(Box::new(move || {
            assert_eq!(takes(), None);
            code_of(&other).set(MARK);
        })));
        assert!(wait_for_room(1, &Cell::new(LONGEST_WAIT)));
        assert_eq!(takes(), Some(1));
    }

    /// As if it had begun to go only now, however long the test takes.
    pub(crate) fn goes_soon(run: &Arc<Running>) {
        let code = code_of(run);
        code.goes();
        let place = &OUT_OF_REACH[code.slot.load(Ordering::Relaxed)];
        place.what.fetch_or(1 << 63, Ordering::Relaxed);
    }

    fn is_gone(run: &Arc<Running>) {
        code_of(run).end(code_of(run).slot.load(Ordering::Relaxed));
    }

    /// What happens when this thread looks for room the next times, one after the other.
    pub(crate) fn at_each_look(happens: Vec<Box<dyn FnOnce()>>) {
        let mut happens = happens.into_iter();
        if let Some(first) = happens.next() {
            ONCE_IT_TAKES_ITS_TURN.set(Some(Box::new(move || {
                first();
                at_each_look(happens.collect());
            })));
        }
    }

    /// There is room in all once the first of them has left, but it can be in pieces too small for a long function. V8 tries once, and
    /// then the thread is lost.
    #[test]
    fn whoever_waits_for_room_waits_for_all_that_are_about_to_go() {
        if !is_alone("code::tests::whoever_waits_for_room_waits_for_all_that_are_about_to_go") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let half = MARK / MIB / 2;
        let [stays, first, second] = [half + 1, half / 2, half / 2].map(|mib| {
            static FROM: AtomicUsize = AtomicUsize::new(0);
            with_code(1, 1, FROM.fetch_add(mib, Ordering::Relaxed), mib)
        });
        assert!(open() > MARK);
        let sets = |run: &Arc<Running>, open| {
            let run = run.clone();
            move || code_of(&run).set(open)
        };
        let (fills, leaves_room) = (sets(&stays, MARK + PIECE), sets(&stays, MARK - PIECE));
        let (first_too, second_too) = (first.clone(), second.clone());
        let looks: Vec<Box<dyn FnOnce()>> = vec![
            Box::new(move || {
                goes_soon(&first);
                is_gone(&second);
            }),
            // There was room, and the first one was still there. Now others have it.
            Box::new(move || {
                is_gone(&first_too);
                fills();
            }),
            Box::new({
                let second = second_too.clone();
                move || {
                    code_of(&second).set(PIECE);
                    goes_soon(&second);
                    leaves_room();
                }
            }),
            // Again there was room, and the second one was still there.
            Box::new(move || is_gone(&second_too)),
        ];
        ONCE_IT_WAITS.set(Some(Box::new(move || at_each_look(looks))));
        // However long the test takes.
        let hours = Duration::from_secs(10_000);
        assert!(wait_with(1, &Cell::new(hours), hours));
        assert!(ONCE_IT_TAKES_ITS_TURN.take().is_none());
        assert_eq!((takes(), WAITS.get()), (Some(1), 1));
    }

    /// V8 collects several times before it tries again. If it gave its turn back for whoever ends meanwhile, the next one could take the room
    /// that it has waited for.
    #[test]
    fn whoever_has_the_turn_keeps_it_when_another_is_about_to_go() {
        if !is_alone("code::tests::whoever_has_the_turn_keeps_it_when_another_is_about_to_go") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let other = with_code(3, 1, 0, MARK / MIB);
        assert!(wait_for_room(1, &Cell::new(LONGEST_WAIT)));
        goes_soon(&other);
        assert!(wait_for_room(1, &Cell::new(LONGEST_WAIT)));
        assert_eq!((takes(), WAITS.get()), (Some(1), 0));
        // Now there is too little. So it waits for all again.
        code_of(&other).set(MARK + PIECE);
        assert!(!wait_for_room(1, &Cell::new(Duration::ZERO)));
        assert_eq!(takes(), None);
    }

    /// It cannot wait for them. V8 tries once more in any case, and without a turn another one could take the room at the same time.
    #[test]
    fn whoever_has_no_time_left_takes_its_turn_though_another_is_about_to_go() {
        if !is_alone(
            "code::tests::whoever_has_no_time_left_takes_its_turn_though_another_is_about_to_go",
        ) {
            return;
        }
        reserved(START, RANGE_BYTES);
        goes_soon(&with_code(3, 1, 0, MARK / MIB));
        assert!(wait_for_room(1, &Cell::new(Duration::ZERO)));
        assert_eq!((takes(), WAITS.get()), (Some(1), 0));
    }

    /// Another tenant fills the range, leaves room for a moment now and then, and has always a program that is about to go. A program lets
    /// room pass for that until [`PATIENCE`] after the first time, no shorter, and takes the next. There is a millisecond at least between
    /// two looks, so a slow machine makes them fewer.
    #[test]
    fn a_tenant_whose_programs_end_all_the_time_does_not_keep_another_from_the_room() {
        if !is_alone(
            "code::tests::a_tenant_whose_programs_end_all_the_time_does_not_keep_another_from_the_room",
        ) {
            return;
        }
        const ROOM_AT_EACH: usize = 10;
        const MOST: usize = PATIENCE.as_millis() as usize + 3 * ROOM_AT_EACH;
        fn at_every_look(looks: usize, happens: impl Fn(usize) + 'static) {
            assert!(looks < MOST, "it lets the room pass again and again");
            ONCE_IT_TAKES_ITS_TURN.set(Some(Box::new(move || {
                happens(looks);
                at_every_look(looks + 1, happens);
            })));
        }
        reserved(START, RANGE_BYTES);
        let waits = with_code(1, 1, 0, 1);
        let [fills, ends] = [1, 2].map(|from| with_code(2, 1, from, 1));
        goes_soon(&ends);
        code_of(&fills).set(MARK);
        at_every_look(1, move |looks| {
            let has_room = looks % ROOM_AT_EACH == 0;
            code_of(&fills).set(if has_room { MARK - 8 * PIECE } else { MARK });
        });
        let slot = code_of(&waits).slot.load(Ordering::Relaxed);
        let began = Instant::now();
        assert!(wait_for_room(slot, &Cell::new(Duration::from_secs(10_000))));
        assert!(began.elapsed() >= PATIENCE);
        assert_eq!((takes(), WAITS.get()), (Some(slot), 1));
    }

    /// The [`PATIENCE`] is over at this look after the one at which it began, or before: there is a millisecond at least between two looks,
    /// except that the first two of a wait come at once. A slow machine makes them fewer.
    const PATIENCE_IN_LOOKS: usize = PATIENCE.as_millis() as usize + 1;

    /// What happens at each look of this thread whether it has its turn, with the number of that look, from 1 on.
    fn at_every_look_counted(happens: impl Fn(usize) + 'static) {
        fn next(looks: usize, happens: std::rc::Rc<dyn Fn(usize)>) {
            ONCE_IT_TAKES_ITS_TURN.set(Some(Box::new(move || {
                happens(looks);
                next(looks + 1, happens);
            })));
        }
        next(1, std::rc::Rc::new(happens));
    }

    /// A little more than half of the room is taken, one program is about to go, and another one has the turn and keeps it. The docs say
    /// that the waiter waits for that one within its half second also if there is enough. It waits all of it and no longer, and goes on
    /// without the turn.
    #[test]
    fn whoever_has_room_waits_for_the_turn_of_another_as_long_as_it_has_time() {
        if !is_alone(
            "code::tests::whoever_has_room_waits_for_the_turn_of_another_as_long_as_it_has_time",
        ) {
            return;
        }
        // The half second of the docs.
        assert_eq!(LONGEST_WAIT, Duration::from_millis(500));
        const MOST: usize = LONGEST_WAIT.as_millis() as usize + 2;
        // And the half of the room.
        assert_eq!(ENOUGH_FOR_ALL, RANGE_BYTES / 2);
        reserved(START, RANGE_BYTES);
        let leaving = with_code(3, 1, 0, 1);
        code_of(&leaving).set(ENOUGH_FOR_ALL + PIECE);
        // It takes its turn while nobody is about to go, and keeps it.
        assert!(wait_for_room(1, &Cell::new(LONGEST_WAIT)));
        it_has_just_begun();
        goes_soon(&leaving);
        at_every_look_counted(|look| assert!(look <= MOST, "it waits longer than it has time"));
        let left = Cell::new(LONGEST_WAIT);
        assert!(!wait_for_room(2, &left));
        ONCE_IT_TAKES_ITS_TURN.take();
        assert_eq!(open(), ENOUGH_FOR_ALL + PIECE);
        assert_eq!(
            (left.get(), takes(), WAITS.get()),
            (Duration::ZERO, Some(1), 1)
        );
    }

    /// The docs say that the [`PATIENCE`] for those that are about to go begins when the waiter has its turn and there is room, not before.
    /// First there is room and another one has the turn, for longer than the half second of the docs: the waiter has more time here, and
    /// nothing but that may end its wait. Then it has its turn and there is no room, and then there is some.
    #[test]
    fn whoever_has_room_lets_it_pass_from_its_own_turn_on_and_not_longer_than_its_patience() {
        if !is_alone(
            "code::tests::whoever_has_room_lets_it_pass_from_its_own_turn_on_and_not_longer_than_its_patience",
        ) {
            return;
        }
        // The 50 milliseconds of the docs.
        assert_eq!(PATIENCE, Duration::from_millis(50));
        // Later than the half second after the first look.
        const OWN_TURN: usize = LONGEST_WAIT.as_millis() as usize + 10;
        // Later than the PATIENCE after that.
        const ROOM_TOO: usize = OWN_TURN + PATIENCE_IN_LOOKS + 10;
        reserved(START, RANGE_BYTES);
        let leaving = with_code(3, 1, 0, MARK / MIB);
        assert!(wait_for_room(1, &Cell::new(LONGEST_WAIT)));
        it_has_just_begun();
        goes_soon(&leaving);
        let looks = std::rc::Rc::new(Cell::new(0));
        at_every_look_counted({
            let looks = looks.clone();
            move |look| {
                assert!(
                    look <= ROOM_TOO + PATIENCE_IN_LOOKS,
                    "it lets the room pass again and again"
                );
                looks.set(look);
                if look == OWN_TURN {
                    has_taken(1);
                    code_of(&leaving).set(MARK + PIECE);
                }
                if look == ROOM_TOO {
                    code_of(&leaving).set(MARK);
                }
            }
        });
        // However long the test takes.
        let hours = Duration::from_secs(10_000);
        let left = Cell::new(hours);
        assert!(wait_for_room(2, &left));
        ONCE_IT_TAKES_ITS_TURN.take();
        // All of its time was there for the turn of another, not a part of it.
        assert!(left.get() > hours / 2);
        let looks = looks.get();
        // It let the room pass at the look at which it had both first.
        assert!(
            looks > ROOM_TOO,
            "it had its turn and room first at look {ROOM_TOO} and went on at look {looks}"
        );
        assert_eq!((takes(), WAITS.get()), (Some(2), 1));
    }

    /// The docs say that a waiter whose [`PATIENCE`] is over waits for the turn of another too, and then takes the next room there is. And
    /// that the [`PATIENCE`] begins anew if it has lost its turn between two tries of V8, within the time it has left.
    #[test]
    fn whoever_has_let_room_pass_waits_for_a_turn_too_and_lets_it_pass_anew_at_the_next_try() {
        if !is_alone(
            "code::tests::whoever_has_let_room_pass_waits_for_a_turn_too_and_lets_it_pass_anew_at_the_next_try",
        ) {
            return;
        }
        // Later than the PATIENCE after the first look.
        const TURN_ENDS: usize = PATIENCE_IN_LOOKS + 10;
        reserved(START, RANGE_BYTES);
        let leaving = with_code(3, 1, 0, MARK / MIB);
        goes_soon(&leaving);
        let looks = std::rc::Rc::new(Cell::new(0));
        // It had its turn and room at the first look, and let it pass. So another one can have the turn.
        at_every_look_counted({
            let looks = looks.clone();
            move |look| {
                assert!(look <= TURN_ENDS, "its patience did not go on meanwhile");
                looks.set(look);
                if look == 2 {
                    assert!(wait_for_room(1, &Cell::new(Duration::ZERO)));
                    it_has_just_begun();
                }
                if look == TURN_ENDS {
                    has_taken(1);
                }
            }
        });
        let hours = Duration::from_secs(10_000);
        assert!(wait_for_room(2, &Cell::new(hours)));
        assert_eq!((looks.get(), takes()), (TURN_ENDS, Some(2)));
        // V8 tries again, and the room was filled. At the second look there is some.
        let tries_again = |left: Duration, most: usize| {
            code_of(&leaving).set(MARK + PIECE);
            at_every_look_counted({
                let (looks, leaving) = (looks.clone(), leaving.clone());
                move |look| {
                    assert!(look <= most, "it lets the room pass for too long");
                    looks.set(look);
                    if look == 2 {
                        code_of(&leaving).set(MARK);
                    }
                }
            });
            assert!(wait_for_room(2, &Cell::new(left)));
            ONCE_IT_TAKES_ITS_TURN.take();
            assert_eq!(takes(), Some(2));
            looks.get()
        };
        assert!(tries_again(hours, 2 + PATIENCE_IN_LOOKS) > 2);
        // With less time than the PATIENCE it has no more than that.
        tries_again(Duration::from_millis(10), 10 + 2);
        // The room that it lets pass can be the last: others fill it right after the first look.
        has_taken(2);
        at_every_look_counted(move |look| {
            if look == 2 {
                code_of(&leaving).set(MARK + PIECE);
            }
        });
        assert!(!wait_for_room(2, &Cell::new(Duration::from_millis(10))));
        ONCE_IT_TAKES_ITS_TURN.take();
        assert_eq!(takes(), None);
    }

    /// It was told to stop for the others, and has not come to its end yet. It has no more time for that than when it goes.
    #[test]
    fn whoever_was_told_to_stop_for_the_others_is_about_to_go() {
        if !is_alone("code::tests::whoever_was_told_to_stop_for_the_others_is_about_to_go") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let runs = [with_code(1, 1, 0, MARK / MIB + 1)];
        have_collected(&runs);
        let slot = code_of(&runs[0]).slot.load(Ordering::Relaxed);
        // Times count from there, so it has to be before `now`.
        LazyLock::force(&BEGAN);
        let now = Instant::now();
        assert_eq!(about_to_go(now), 0);
        assert_eq!(asks_at(&runs, now), None);
        assert_eq!(are_over(&runs), [true]);
        assert_eq!(about_to_go(now), 1 << slot);
        assert_eq!(about_to_go(now + PATIENCE), 0);
        // It can be at a piece of machine code itself, and does not wait for its own end.
        code_of(&runs[0]).set(MARK);
        OUT_OF_REACH[slot].told.fetch_or(1 << 62, Ordering::Relaxed);
        let moment = Duration::from_millis(1);
        assert!(wait_for_room(slot, &Cell::new(moment)));
        has_taken(slot);
        assert_eq!(WAITS.get(), 0);
        wait_for_room(slot + 1, &Cell::new(moment));
        assert_eq!(WAITS.get(), 1);
        is_gone(&runs[0]);
        assert_eq!(about_to_go(now), 0);
    }

    /// It waits for its turn and no more for others to go.
    #[test]
    fn whoever_goes_on_beside_another_hurries_nobody() {
        if !is_alone("code::tests::whoever_goes_on_beside_another_hurries_nobody") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let other = with_code(3, 1, 0, MARK / MIB);
        code_of(&other).set(MARK + PIECE);
        assert!(!wait_for_room(2, &Cell::new(Duration::ZERO)));
        assert_ne!(HURRY.load(Ordering::Relaxed), 0);
        code_of(&other).set(MARK);
        assert!(wait_for_room(1, &Cell::new(LONGEST_WAIT)));
        it_has_just_begun();
        assert!(!wait_for_room(2, &Cell::new(Duration::ZERO)));
        assert_eq!((takes(), HURRY.load(Ordering::Relaxed)), (Some(1), 0));
    }

    /// To ask one after the other can take longer than a program can wait, and its thread would be lost.
    #[test]
    fn nobody_is_asked_any_more_once_a_program_has_waited_for_long() {
        if !is_alone("code::tests::nobody_is_asked_any_more_once_a_program_has_waited_for_long") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let third = MARK / MIB / 3 + 1;
        let runs = [
            with_code(1, 1, 0, third + 2),
            with_code(2, 1, third + 2, third + 1),
            with_code(3, 1, 2 * third + 3, third),
        ];
        let now = Instant::now();
        assert_eq!(asks_at(&runs, now), Some(0));
        let later = now + TO_COLLECT;
        assert_eq!(asks_at(&runs, later), Some(1));
        assert!(!wait_for_room(5, &Cell::new(Duration::ZERO)));
        assert_eq!(asks_at(&runs, later), None);
        assert_eq!(are_over(&runs), [true, false, false]);
        // The room gets short again, and nobody waits.
        code_of(&runs[0]).set(0);
        assert_eq!(asks_at(&runs, later), None);
        code_of(&runs[2]).set(2 * third * MIB);
        assert_eq!(asks_at(&runs, later), Some(2));
    }

    /// Its piece can be what makes the room short again.
    #[test]
    fn whoever_has_waited_for_long_and_goes_on_hurries_nobody() {
        if !is_alone("code::tests::whoever_has_waited_for_long_and_goes_on_hurries_nobody") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let runs = [with_code(1, 1, 0, MARK / MIB + 1)];
        let gives_back = runs[0].clone();
        ONCE_IT_WAITS.set(Some(Box::new(move || {
            // When it has looked at its time once.
            ONCE_IT_TAKES_ITS_TURN.set(Some(Box::new(move || {
                code_of(&gives_back).set(MARK - PIECE);
            })));
        })));
        assert!(wait_for_room(5, &Cell::new(Duration::ZERO)));
        assert_eq!(WAITS.get(), 1);
        code_of(&runs[0]).set(MARK + PIECE);
        assert_eq!(asks(&runs), Some(0));
        assert_eq!(are_over(&runs), [false]);
    }

    /// Its last collection has made the room, before the watchdog came to look.
    #[test]
    fn whoever_goes_on_at_once_after_it_has_waited_in_vain_hurries_nobody() {
        if !is_alone(
            "code::tests::whoever_goes_on_at_once_after_it_has_waited_in_vain_hurries_nobody",
        ) {
            return;
        }
        reserved(START, RANGE_BYTES);
        let runs = [with_code(1, 1, 0, MARK / MIB + 1)];
        let left = Cell::new(Duration::ZERO);
        assert!(!wait_for_room(5, &left));
        code_of(&runs[0]).set(MARK - PIECE);
        assert!(wait_for_room(5, &left));
        assert_eq!(WAITS.get(), 1);
        code_of(&runs[0]).set(MARK + PIECE);
        assert_eq!(asks(&runs), Some(0));
        assert_eq!(are_over(&runs), [false]);
    }

    /// It has found room above the mark, and nobody waits any more.
    #[test]
    fn whoever_has_its_piece_after_it_has_waited_in_vain_hurries_nobody() {
        if !is_alone(
            "code::tests::whoever_has_its_piece_after_it_has_waited_in_vain_hurries_nobody",
        ) {
            return;
        }
        reserved(START, RANGE_BYTES);
        let runs = [with_code(1, 1, 0, MARK / MIB + 1)];
        assert!(!wait_for_room(5, &Cell::new(Duration::ZERO)));
        has_taken(5);
        assert_eq!(asks(&runs), Some(0));
        assert_eq!(are_over(&runs), [false]);
    }

    #[test]
    fn whoever_has_its_piece_does_not_take_the_hurry_of_another() {
        if !is_alone("code::tests::whoever_has_its_piece_does_not_take_the_hurry_of_another") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let runs = [with_code(1, 1, 0, MARK / MIB + 1)];
        for slot in [5, 6] {
            assert!(!wait_for_room(slot, &Cell::new(Duration::ZERO)));
        }
        has_taken(6);
        assert_eq!(asks(&runs), None);
        assert_eq!(are_over(&runs), [true]);
    }

    /// Whoever comes then does not wait either.
    #[test]
    fn nobody_waits_for_its_turn_any_more_once_there_is_enough_for_all() {
        if !is_alone("code::tests::nobody_waits_for_its_turn_any_more_once_there_is_enough_for_all")
        {
            return;
        }
        reserved(START, RANGE_BYTES);
        let other = with_code(3, 1, 0, MARK / MIB);
        let left = Cell::new(LONGEST_WAIT);
        assert!(wait_for_room(1, &left));
        ONCE_IT_WAITS.set(Some(Box::new(move || {
            code_of(&other).set(ENOUGH_FOR_ALL);
        })));
        assert!(wait_for_room(2, &Cell::new(Duration::ZERO)));
        assert_eq!((takes(), WAITS.get()), (Some(1), 1));
    }

    /// Nor is it waited for longer than for its collection.
    #[test]
    fn whoever_does_not_hear_is_passed_over_and_stopped_if_the_others_have_no_garbage() {
        if !is_alone(
            "code::tests::whoever_does_not_hear_is_passed_over_and_stopped_if_the_others_have_no_garbage",
        ) {
            return;
        }
        reserved(START, RANGE_BYTES);
        let half = MARK / MIB / 2;
        let runs = [
            with_code(1, 1, 0, half + 2),
            with_code(2, 1, half + 2, half),
        ];
        let now = Instant::now();
        assert_eq!(asks_at(&runs, now), Some(0));
        let soon = now + TO_COLLECT - Duration::from_millis(1);
        assert_eq!(asks_at(&runs, soon), None);
        let later = now + TO_COLLECT;
        assert_eq!(asks_at(&runs, later), Some(1));
        // Its collection for another reason was over after that, so nobody knows any more when it was asked.
        runs[1].control.has_collected();
        assert_eq!(asks_at(&runs, later + TO_COLLECT), None);
        assert_eq!(are_over(&runs), [false, false]);
        code_of(&runs[1]).has_collected();
        assert_eq!(asks_at(&runs, later), None);
        assert_eq!(are_over(&runs), [true, false]);
    }

    #[test]
    fn what_a_program_has_counts_as_going_from_its_end_until_its_isolate_is_gone() {
        if !is_alone(
            "code::tests::what_a_program_has_counts_as_going_from_its_end_until_its_isolate_is_gone",
        ) {
            return;
        }
        let code = Code::default();
        code.begin(1, 7, 128 * MIB);
        code.set(90 * PIECE);
        code.goes();
        code.goes();
        assert_eq!(going(), 90);
        // A compiled form is made first.
        code.stays();
        assert_eq!(going(), 0);
        code.goes();
        assert_eq!(going(), 90);
        // Its thread does not come so far.
        code.lose();
        assert_eq!(going(), 0);
        // Another one says its end.
        code.goes();
        assert_eq!(going(), 0);
        code.end(1);
        assert_eq!((going(), open()), (0, 0));
        let code = Code::default();
        code.begin(0, 7, 128 * MIB);
        code.set(90 * PIECE);
        code.goes();
        // One is lost that has not begun, and so has no slot yet.
        Code::default().lose();
        assert_eq!(going(), 90);
        code.end(0);
        assert_eq!((going(), open()), (0, 0));
        // Nor does it count for its tenant any more.
        let left = OUT_OF_REACH[0].look(Instant::now(), PATIENCE);
        assert!(left.is_err_and(|left| left.counts == 0));
    }

    /// Not much has to be free for that.
    #[test]
    fn nobody_is_stopped_if_there_is_enough_by_then() {
        if !is_alone("code::tests::nobody_is_stopped_if_there_is_enough_by_then") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let half = MARK / MIB / 2;
        let runs = [with_code(1, 1, 0, half), with_code(2, 1, half, half + 1)];
        have_collected(&runs);
        let gives_back = runs[1].clone();
        let gives_back = move || code_of(&gives_back).set((half - 1) * MIB);
        ONCE_MEASURED.set(Some(Box::new(gives_back)));
        look(&runs, Instant::now());
        assert!(ONCE_MEASURED.take().is_none());
        assert_eq!(are_over(&runs), [false, false]);
        assert!(open() > ASK_AGAIN_BELOW);
    }

    /// A thread that was lost comes back, and its isolate goes.
    #[test]
    fn nobody_is_stopped_for_what_a_lost_thread_gives_back_by_then() {
        if !is_alone("code::tests::nobody_is_stopped_for_what_a_lost_thread_gives_back_by_then") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let half = MARK / MIB / 2;
        let runs = [with_code(1, 1, 0, half), with_code(2, 1, half, half - 4)];
        have_collected(&runs);
        let lost = Code::default();
        lost.set(8 * MIB);
        lost.lose();
        ONCE_MEASURED.set(Some(Box::new(move || lost.end(3))));
        look(&runs, Instant::now());
        assert!(ONCE_MEASURED.take().is_none());
        assert_eq!(are_over(&runs), [false, false]);
        assert!(open() > ASK_AGAIN_BELOW);
    }

    /// As much as before is lost then, and nobody has less.
    #[test]
    fn nobody_is_stopped_if_one_is_lost_while_another_one_comes_back() {
        if !is_alone("code::tests::nobody_is_stopped_if_one_is_lost_while_another_one_comes_back") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let half = MARK / MIB / 2;
        let runs = [
            with_code(1, 1, 0, half),
            with_code(2, 1, half, half - 12),
            with_code(3, 1, 2 * half - 12, 8),
        ];
        have_collected(&runs);
        let back = Code::default();
        back.set(8 * MIB);
        back.lose();
        let lost = runs[2].clone();
        ONCE_MEASURED.set(Some(Box::new(move || {
            back.end(4);
            code_of(&lost).lose();
        })));
        look(&runs, Instant::now());
        assert!(ONCE_MEASURED.take().is_none());
        assert!((ASK_AGAIN_BELOW..=MARK).contains(&open()));
        assert_eq!(are_over(&runs), [false; 3]);
    }

    /// It had all its code when the watchdog read that, and still has.
    #[test]
    fn nobody_is_stopped_if_one_comes_to_its_end_by_then() {
        if !is_alone("code::tests::nobody_is_stopped_if_one_comes_to_its_end_by_then") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let half = MARK / MIB / 2;
        let runs = [
            with_code(1, 1, 0, half + 2),
            with_code(2, 1, half + 2, half),
        ];
        have_collected(&runs);
        let ends = runs[1].clone();
        ONCE_MEASURED.set(Some(Box::new(move || {
            assert!(ends.control.finish().is_ok());
        })));
        look(&runs, Instant::now());
        assert!(ONCE_MEASURED.take().is_none());
        assert_eq!(are_over(&runs), [false, false]);
    }

    /// The watchdog still has it among its programs until its loss is reported.
    #[test]
    fn a_program_whose_loss_is_being_reported_counts_once() {
        if !is_alone("code::tests::a_program_whose_loss_is_being_reported_counts_once") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let third = MARK / MIB / 3 + 1;
        let runs = [
            with_code(1, 1, 0, third + 4),
            with_code(2, 1, third + 4, third),
            with_code(3, 1, 2 * third + 4, third),
        ];
        have_collected(&runs);
        code_of(&runs[0]).lose();
        look(&runs, Instant::now());
        // One is enough. The lost one has the most, but to stop it would give no room.
        let are_over = are_over(&runs);
        assert!(!are_over[0] && are_over[1] != are_over[2], "{are_over:?}");
    }

    /// Also if another one takes all that at once.
    #[test]
    fn whoever_gives_back_its_code_while_the_watchdog_looks_is_not_stopped_for_it() {
        if !is_alone(
            "code::tests::whoever_gives_back_its_code_while_the_watchdog_looks_is_not_stopped_for_it",
        ) {
            return;
        }
        reserved(START, RANGE_BYTES);
        let half = MARK / MIB / 2;
        let runs = [
            with_code(1, 1, 0, half + 2),
            with_code(2, 1, half + 2, half),
        ];
        have_collected(&runs);
        let [gives_back, takes] = runs.clone();
        ONCE_MEASURED.set(Some(Box::new(move || {
            code_of(&takes).set(MARK + PIECE);
            code_of(&gives_back).set(PIECE);
        })));
        look(&runs, Instant::now());
        assert!(ONCE_MEASURED.take().is_none());
        assert_eq!(are_over(&runs), [false, false]);
        look(&runs, Instant::now());
        assert_eq!(are_over(&runs), [false, true]);
    }

    /// Else one could go that had less than another one all the time.
    #[test]
    fn nobody_is_stopped_by_an_order_that_has_changed_by_then() {
        if !is_alone("code::tests::nobody_is_stopped_by_an_order_that_has_changed_by_then") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let half = MARK / MIB / 2;
        let runs = [
            with_code(1, 1, 0, half + 2),
            with_code(2, 1, half + 2, half),
        ];
        have_collected(&runs);
        let grows = runs[1].clone();
        ONCE_MEASURED.set(Some(Box::new(move || {
            code_of(&grows).set((half + 4) * MIB);
        })));
        look(&runs, Instant::now());
        assert_eq!(are_over(&runs), [false, false]);
        look(&runs, Instant::now());
        assert_eq!(are_over(&runs), [false, true]);
    }

    /// Both open something each time that the first one has been read. So the second one seems to have more, and never has.
    #[test]
    fn nobody_is_stopped_for_being_read_later_than_the_largest() {
        if !is_alone("code::tests::nobody_is_stopped_for_being_read_later_than_the_largest") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let half = MARK / MIB / 2;
        let runs = [
            with_code(1, 1, 0, half + 2),
            with_code(2, 1, half + 2, half + 1),
        ];
        have_collected(&runs);
        let both = runs.clone();
        EACH_TIME_IT_READS.set(Some(Box::new(move |read| {
            if ptr::eq(read, code_of(&both[0])) {
                for code in both.iter().map(code_of) {
                    code.set(code.open.load(Ordering::Relaxed) + 2 * MIB);
                }
            }
        })));
        look(&runs, Instant::now());
        assert!(!are_over(&runs)[1]);
        EACH_TIME_IT_READS.take();
        look(&runs, Instant::now());
        assert_eq!(are_over(&runs), [true, false]);
    }

    /// Else none of them would ever go first both times.
    #[test]
    fn one_goes_also_if_all_have_the_same() {
        if !is_alone("code::tests::one_goes_also_if_all_have_the_same") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let third = MARK / MIB / 3 + 1;
        let runs = [0, 1, 2].map(|i| with_code(i, 1, i as usize * third, third));
        have_collected(&runs);
        look(&runs, Instant::now());
        assert_eq!(are_over(&runs).iter().filter(|it| **it).count(), 1);
    }

    /// What it opens after it has been read goes with it too.
    #[test]
    fn nobody_is_stopped_for_what_a_stopped_program_opens_meanwhile() {
        if !is_alone("code::tests::nobody_is_stopped_for_what_a_stopped_program_opens_meanwhile") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let half = MARK / MIB / 2;
        let runs = [
            with_code(1, 1, 0, half),
            with_code(2, 1, half, half),
            with_code(3, 1, 2 * half, 4),
        ];
        have_collected(&runs);
        runs[2].control.stop(Stop::Cancelled);
        let stopped = runs[2].clone();
        EACH_TIME_IT_READS.set(Some(Box::new(move |read| {
            if ptr::eq(read, code_of(&stopped)) {
                read.set(read.open.load(Ordering::Relaxed) + PIECE);
            }
        })));
        look(&runs, Instant::now());
        assert_eq!(are_over(&runs)[..2], [false, false]);
    }

    /// One each time that the programs are read.
    #[test]
    fn nobody_is_stopped_for_isolates_that_are_gone_meanwhile() {
        if !is_alone("code::tests::nobody_is_stopped_for_isolates_that_are_gone_meanwhile") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let half = MARK / MIB / 2;
        let runs = [with_code(1, 1, 0, half), with_code(2, 1, half, half)];
        have_collected(&runs);
        let mut go = [0, 1]
            .map(|i| with_code(3, 1, 2 * half + 4 * i, 4))
            .to_vec();
        go.iter().for_each(|run| code_of(run).goes());
        let last = runs[1].clone();
        EACH_TIME_IT_READS.set(Some(Box::new(move |read| {
            if ptr::eq(read, code_of(&last))
                && let Some(gone) = go.pop()
            {
                code_of(&gone).end(code_of(&gone).slot.load(Ordering::Relaxed));
            }
        })));
        look(&runs, Instant::now());
        assert_eq!(are_over(&runs), [false, false]);
        assert_eq!(open(), MARK);
    }

    /// They could open something each time that it looks, and it would never come to stop one.
    #[test]
    fn whoever_goes_first_goes_also_if_others_have_more_by_then() {
        if !is_alone("code::tests::whoever_goes_first_goes_also_if_others_have_more_by_then") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let runs = [
            with_code(1, 1, 0, MARK / MIB),
            with_code(2, 1, MARK / MIB, 1),
        ];
        have_collected(&runs);
        let grows = runs[1].clone();
        ONCE_MEASURED.set(Some(Box::new(move || code_of(&grows).set(2 * MIB))));
        look(&runs, Instant::now());
        assert_eq!(are_over(&runs), [true, false]);
    }

    /// Its thread is still in one long call of V8. The watchdog does not have it among its programs any more.
    #[test]
    fn what_a_lost_program_opens_after_that_counts_too() {
        if !is_alone("code::tests::what_a_lost_program_opens_after_that_counts_too") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let half = MARK / MIB / 2;
        let runs = [with_code(1, 1, 0, half), with_code(2, 1, half, half - 4)];
        have_collected(&runs);
        let lost = with_code(3, 1, 2 * half - 4, 1);
        code_of(&lost).lose();
        look(&runs, Instant::now());
        assert_eq!(are_over(&runs), [false, false]);
        code_of(&lost).set(8 * MIB);
        look(&runs, Instant::now());
        assert_eq!(are_over(&runs), [true, false]);
    }

    /// What it had before it collected is no reason to stop it.
    #[test]
    fn whoever_has_collected_while_the_watchdog_looks_is_not_stopped_for_what_it_had() {
        if !is_alone(
            "code::tests::whoever_has_collected_while_the_watchdog_looks_is_not_stopped_for_what_it_had",
        ) {
            return;
        }
        reserved(START, RANGE_BYTES);
        let runs = [with_code(1, 1, 0, MARK / MIB + 1)];
        assert_eq!(asks(&runs), Some(0));
        let collects = runs[0].clone();
        ONCE_MEASURED.set(Some(Box::new(move || {
            code_of(&collects).set(PIECE);
            code_of(&collects).has_collected();
        })));
        assert_eq!(asks(&runs), None);
        assert!(ONCE_MEASURED.take().is_none());
        assert_eq!(are_over(&runs), [false]);
    }

    /// All of one tenant, and together they have by far the most.
    #[test]
    fn programs_within_their_part_have_nothing_that_counts() {
        if !is_alone("code::tests::programs_within_their_part_have_nothing_that_counts") {
            return;
        }
        reserved(START, RANGE_BYTES);
        let part = guaranteed(128 * MIB) / MIB;
        let many = MARK / MIB / 2 / part + 1;
        let mut runs: Vec<_> = (0..many).map(|i| with_code(1, 1, i * part, part)).collect();
        let more = MARK / MIB - many * part + 1;
        runs.push(with_code(2, 1, many * part, more));
        assert_eq!(asks(&runs), Some(many));
        code_of(&runs[many]).has_collected();
        assert_eq!(asks(&runs), None);
        let is_over: Vec<_> = (runs.iter().map(|run| run.control.memory.is_over())).collect();
        assert_eq!(is_over.iter().position(|it| *it), Some(many));
    }

    /// Whether a program with this limit has been told its part.
    pub(crate) fn has_its_part(code: &Code, heap_bytes: usize) -> bool {
        code.guaranteed.load(Ordering::Relaxed) == guaranteed(heap_bytes)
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
