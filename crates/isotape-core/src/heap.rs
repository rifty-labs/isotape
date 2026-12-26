//! The memory all heaps of the process share: 4 GiB of addresses.
//!
//! V8 cannot go on if it finds no room there while it makes an isolate or collects garbage, and then the process has to end. It
//! loses a program that gets none for an object. So programs that could need more than there is do not
//! run at the same time: each has a [`Share`]. V8 keeps its own limit for a heap well, but not for one object
//! of any size, and it does not count the addresses that an object leaves unused. So we count.
//!
//! **What holds:** every address that is open is charged to one share or to nobody, never to both, before V8
//! can use it, until V8 closes it; no share is charged more than it has; and all shares together with what is
//! nobody's fit into the range ([`ROOM`]). So a program that keeps to its share always finds the rest of it.
//!
//! One rule makes that true: what is charged to no share *is* nobody's. [`nobodys`] is all that is open less
//! what the shares are charged. Nothing can be missing in the sum, only be charged to nobody for a while, and
//! that keeps others from beginning or growing. What changes a side of it:
//!
//! | | |
//! |---|---|
//! | V8 opens a piece for a program: a page, or a large object | [`Share::may_open`] charges its share before. One that would pass it needs [`Share::hold`]. One that is stopped may pass it by a little, and one at a time by far more: [`Share::takes_what_is_free`]. |
//! | V8 opens a piece while it collects garbage | Nobody's until the count after that. It cannot be refused, and [`SPARE`] is there for it. |
//! | An isolate is made, and its state loaded | [`Room::make`] charges its share before for what that takes: [`Held`]. |
//! | An isolate is made that no run waits for, and its state loaded | [`Room::ahead`]: nobody's, and only if there is room beside all shares. |
//! | V8 gives a program a page it kept, of this program or of another | V8 asks nobody. The page was nobody's, and stays that until the next count. It does so only with pages for small objects: `--no-large-page-pool` in [`V8_FLAGS`](crate::V8_FLAGS). |
//! | V8 comes to its own limit | It has none for the one request it is at, and that is counted here: see [`Share::lift`]. A program that is stopped may pass its limit by [`AFTER_STOP`] in pages, and by [`LARGE_AFTER_STOP`] in large objects if no share needs the room, to get to where it stops. One that has more than its share and leaves the others too little is stopped, also in the middle of a long call if all its garbage is collected, and if it goes on its thread is lost: [`Share::takes_from_others`]. |
//! | V8 collects garbage and keeps the pages | [`Share::count`]: they are nobody's from then on. If that is too much, V8 has to let go of them at once. |
//! | An isolate ends | Its share is free, and the pages V8 keeps are nobody's. |
//! | A program begins | [`Share::run`] counts what its isolate really has. Until then its share is charged for the most that can be. |
//! | V8 closes a piece, on any thread | [`close`]. Its share is charged for it until the next count. |
//! | V8 closes the end of a large object that was cut short | Its last step stays open, and [`close`] remembers whose that is. |
//!
//! The shares grow in two places only, [`Claim::take`] and [`Share::hold`], and both look at the whole sum.
//!
//! Machine code is not in this range, see [`code`](crate::code).
//!
//! **Not closed:** programs can leave the range full of holes, so that a neighbour finds no room for a
//! large object although there is enough in all: seen for 8 MiB, with 2.5 GiB open. That one is then lost, with the
//! limit `memory`. No run begins where that is so already, see [`Claim::take`], but it can become so while the run goes on.
//! An isolate that no run waits for has to go as soon as it is in the only place for a large object: see
//! [`has_a_place`]. But what was made while it was there lies elsewhere than it would without it, as beside any run. So when it is gone it can leave a hole of
//! its own size instead of a longer place.
//!
//! The functions V8 calls here run under its locks. They allocate nothing, do not call V8, and hold our
//! lock for a few steps only.

use std::cell::Cell;
use std::ffi::c_void;
use std::ops::Range;
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::allocator::Refusal;
use crate::limits::{HEAP_CUSHION, old_heap_of};
use crate::malloc::{self, Account};
use crate::mappings::{self, Shape};
use crate::setup::MOST_IN_OBJECTS;
use crate::spare::{self, Wait};
use crate::wasm_places::{self, Ahead};
use crate::{Error, Limits, addresses, code, counts, kept_pages, to_stop};

const MIB: usize = 1024 * 1024;

pub(crate) const RANGE_BYTES: usize = 1 << 32;

/// What limits are checked against: the range that all heaps in one process have together when V8
/// compresses pointers, less room for what V8 itself keeps there.
pub(crate) const SHARED_HEAP_BYTES: usize = if cfg!(feature = "ptrcomp") {
    3584 * MIB
} else {
    // No limit.
    usize::MAX
};

/// What is to be free before V8 collects all garbage of a program in place of its thread. V8 moves objects out of pages with holes, and closes
/// those pages only after that. It moves up to 12 MiB of the old ones at a time (`compaction_max_evacuated_bytes_mb_for_reduce_memory`), and an object of
/// 128 KiB takes a page of 256 for itself, so that can open 24. New objects come on top, and what V8 keeps for itself in another space. So this is no bound: the most that we
/// have measured for one program is 29 MiB.
///
/// It is not set aside: programs that keep to their shares would be refused for it, also if V8 opens much less.
const MOVES: usize = 32 * MIB;

/// The end of the range that programs cannot take. It is for collecting garbage, and for the parts of a new
/// isolate that V8 does not take from the pages it keeps. [`READ_ONLY`] is a part of it that nobody gets.
const SPARE: usize = 128 * MIB;

/// V8 keeps the first part of the range for the objects that all isolates share and nobody changes. They need less than
/// 2 MiB, which count as open. The rest does not, but V8 gives it to nobody.
const READ_ONLY: usize = 16 * MIB;

/// All that programs can have open.
const ROOM: usize = RANGE_BYTES - SPARE;

/// The most that any program gets past its share to stop in, if no share needs the room: see [`Share::takes_what_is_free`].
///
/// Mostly that is enough: a loop of 100 turns that makes an array in each opened 17 MiB after the stop, and V8 does not look for one between them.
const TO_STOP: usize = 16 * MIB;

/// The same for one program at a time, the one that has the [turn](to_stop): all that no share needs, but for [`LEFT_BY_THE_STOPPED`].
///
/// An array or a `Map` that grows needs its next size in one piece. That is the case with a `heapMiB` of 128 too: a `Map` needs 161 MiB past its
/// share there. And if many grow in turn, each can need one before V8 looks for the stop. No size is enough for all: with a `heapMiB` of
/// 600 and more an array can need more than this, and is lost if the others have the rest.
pub(crate) const TO_STOP_ALONE: usize = ROOM - 3584 * MIB - LEFT_BY_THE_STOPPED;
const _: () = assert!(TO_STOP_ALONE == 256 * MIB);

/// What a stopped program gets past its share whoever has the room: see [`Share::goes_on_to_stop`].
const STEPS_TO_STOP: usize = 4;

/// What has to stay free beside [`TO_STOP`] and all shares: those steps of all programs, which could come out of a neighbour's
/// share otherwise. With as much again as the isolate that no run waits for needs to stay, see [`Heap::is_tight`].
const LEFT_BY_THE_STOPPED: usize = SLOTS * STEPS_TO_STOP * PIECE + ENOUGH_FOR_A_SPARE / 2;

// With less after those steps the others count as short, and a program would be lost for what it got to stop in: see
// `takes_from_others`. Many that stop at once can still lose each other. We look at what a piece takes when it is opened,
// and the next collection of garbage can count large objects for up to twice that: see `addresses_of`.
const _: () = assert!(ENOUGH_FOR_A_SPARE / 2 >= HEAP_CUSHION);

/// More than those parts of an isolate without a snapshot.
const NEW_ISOLATE: usize = 8 * MIB;

/// An isolate that no run waits for is in the way of a program which has the [turn](to_stop) if it is larger: with a state of more than 16 MiB. What a
/// smaller one takes is missing in [`TO_STOP_ALONE`].
const SMALL_AHEAD: usize = NEW_ISOLATE + 16 * MIB;

/// That and what V8 has open for itself.
const LEFT_OPEN: usize = SMALL_AHEAD + 2 * MIB;

/// An isolate that no run waits for is made only if so much is left beside it, and goes when less than half of that is.
/// So it is gone before a program is short of what it has.
pub(crate) const ENOUGH_FOR_A_SPARE: usize = 128 * MIB;

/// V8 gives out the range in these steps. A page for small objects is one of them.
pub(crate) const PIECE: usize = 256 * 1024;

/// The least that V8 opens for an object with a piece to itself. The object has more than
/// `kMaxRegularHeapObjectSize`, half a piece, and V8 rounds up to pages of the system.
const LARGE_OBJECT: usize = PIECE / 2 + PAGE;

/// Of the system. Where it is larger than this we count too much, never too little.
const PAGE: usize = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    16 * 1024
} else {
    4096
};

/// What a program that is stopped may still open in pages when it is past its limit and [`HEAP_CUSHION`].
const AFTER_STOP: usize = HEAP_CUSHION / 2;

/// The same in large objects, with the one that it was stopped for: as large as the largest V8 makes.
const LARGE_AFTER_STOP: usize = LARGEST_OBJECT;

/// The largest that V8 makes: a text of 2^29 characters with 2 bytes each, or an array with as many bytes.
const LARGEST_OBJECT: usize = 1 << 30;

struct Heap {
    /// Of the runs whose end was not said yet.
    claimed: usize,
    /// How often the isolate of a run has gone and no other was there.
    all_gone: u64,
    /// Of the isolates that exist, but not that of [`warm_up`](crate::warm_up), which is small and has no
    /// share. Can hold a run more than `claimed`: its end was said, but its isolate is still there.
    taken: usize,
    /// Of the runs that were accepted and have no [`Share`] yet. No program grows into that.
    awaited: usize,
    /// By slot, the owners of the shares that exist.
    tenants: [Option<Tenant>; SLOTS],
    /// For each [`Question`] one bit for each slot whose program was asked and has not answered yet. One that is inside a long
    /// call would have a list of them.
    asked: [u64; 2],
    leaving: Leaving,
    /// See [`Turn`].
    is_making_room: bool,
    /// See [`Emptying`].
    is_emptying: bool,
    /// See [`InPlace`].
    is_collecting_in_place: bool,
    /// See [`leave_with_a_lost_thread`].
    has_lost_a_thread: bool,
    /// The turns of the [`Hold`]s, in no order. Grows in [`with_a_place`] only.
    holds: Vec<u64>,
    next_turn: u64,
}

/// Whose share a slot has.
struct Tenant {
    /// Of its [`Claim`].
    turn: u64,
    /// The first turn after the end of its run was said. From then on its isolate is only taken down.
    ended: Option<u64>,
    /// Once its program runs.
    isolate: Option<v8::IsolateHandle>,
}

impl Heap {
    /// Whether the shares and what is nobody's leave no room for `more`.
    fn is_short(&self, more: usize) -> bool {
        cfg!(feature = "ptrcomp") && self.taken + more + nobodys() > ROOM
    }

    /// The program that runs there.
    fn program(&self, slot: usize) -> Option<v8::IsolateHandle> {
        self.tenants[slot].as_ref()?.isolate.clone()
    }

    /// Whether the spare isolate has to go. Call [`spare::let_go`] without the lock then.
    fn is_tight(&self) -> bool {
        self.is_short(ENOUGH_FOR_A_SPARE / 2)
    }

    /// The same as [`is_short`](Self::is_short), for a run that waits if it is so. Then [`close`] wakes it when it no longer is.
    fn is_short_until_closed(&self, more: usize) -> bool {
        ENOUGH_BELOW.fetch_max(ROOM - self.taken - more + 1, Ordering::SeqCst);
        // Either this sees what a thread has closed, or that thread sees that a run waits.
        fence(Ordering::SeqCst);
        self.is_short(more)
    }

    fn turn(&mut self) -> u64 {
        self.next_turn += 1;
        self.next_turn - 1
    }

    /// Whether the thread of a run that had ended before this turn is still busy.
    fn is_held(&self, turn: u64) -> bool {
        self.holds.iter().any(|&hold| hold < turn)
    }

    /// Whether an isolate is still there whose run has ended, as `ended` wants it.
    fn has_ended(&self, ended: impl Fn(u64) -> bool) -> bool {
        self.tenants
            .iter()
            .flatten()
            .any(|it| it.ended.is_some_and(&ended))
    }

    /// Whether a program goes on, or is about to begin.
    fn has_running(&self) -> bool {
        self.tenants.iter().flatten().any(|it| it.ended.is_none())
    }
}

/// An isolate is stuck and never gives its share back, so the process has to end, and no other run
/// may begin. The service hears of that first, and only then of the runs that did not begin.
#[derive(Clone, Copy, PartialEq)]
enum Leaving {
    No,
    /// It is being said. Runs that would begin wait.
    BeingSaid,
    Said,
}

static HEAP: Mutex<Heap> = Mutex::new(Heap {
    claimed: 0,
    all_gone: 0,
    taken: 0,
    awaited: 0,
    tenants: [const { None }; SLOTS],
    asked: [0; 2],
    leaving: Leaving::No,
    is_making_room: false,
    is_emptying: false,
    is_collecting_in_place: false,
    has_lost_a_thread: false,
    holds: Vec::new(),
    next_turn: 0,
});
static CHANGED: Condvar = Condvar::new();
/// For those that wait in [`Emptying::begin`]. Not [`CHANGED`]: runs that wait for room would have each other empty the store
/// again and again.
static EMPTIED: Condvar = Condvar::new();
/// For those that wait in [`InPlace::begin`].
static COLLECTED: Condvar = Condvar::new();

/// See [`this_thread_is_lost`].
static THE_TURN_IS_LOST: AtomicBool = AtomicBool::new(false);

/// A run that waits could begin if less than this were nobody's. 0: none waits for that. The most if several do.
///
/// V8 can close pages of its own accord, on a thread of its own, and nothing else may happen after that.
static ENOUGH_BELOW: AtomicUsize = AtomicUsize::new(0);

/// For how long a run waits beside programs that go on, for memory that nobody needs any more: pages that V8 has yet to
/// close, isolates of runs that have ended meanwhile, or the one that no run waits for. Mostly enough: the last
/// has to be loaded first if that is under way, and the slowest state we built took 0.18 seconds for all of it, in a release build
/// on one machine. On a slower or a busy one the wait can be in vain, and the run goes to another process. If the memory is not
/// there by then, a program may have it, which can last as long as that one. [`waits_in_vain`](crate::Counts::waits_in_vain) says how often
/// that was so. No test of this module depends on how long that is: there it is
/// over in a moment, and a wait that lost its bound would never be.
pub(crate) const FREED_WITHIN: Duration = Duration::from_millis(if cfg!(test) { 1 } else { 250 });

/// Whoever holds this waits for nothing, so a lost thread may take it. Not for `malloc` either: in a
/// build that does not count, a lost thread may keep its lock, and then nobody could say that the process
/// is leaving. And not for a thread whose stack ends while it has this.
fn lock() -> MutexGuard<'static, Heap> {
    malloc::reach_ahead();
    HEAP.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) fn lock_for_tests() -> impl Sized {
    lock()
}

/// The lock, with room for one more [`Hold`].
fn with_a_place() -> MutexGuard<'static, Heap> {
    loop {
        let needed = {
            let heap = lock();
            if heap.holds.len() < heap.holds.capacity() {
                return heap;
            }
            2 * heap.holds.len() + 8
        };
        let mut larger = Vec::with_capacity(needed);
        let mut heap = lock();
        if heap.holds.capacity() < needed {
            larger.append(&mut heap.holds);
            std::mem::swap(&mut heap.holds, &mut larger);
        }
        // Before the smaller one is given back.
        drop(heap);
    }
}

/// From now on nothing begins in this process. `say` tells the service.
///
/// Whoever holds this module's lock waits for nothing, so a lost thread may take it.
pub(crate) fn leave(say: impl FnOnce()) {
    {
        let mut heap = lock();
        if heap.leaving == Leaving::No {
            heap.leaving = Leaving::BeingSaid;
        }
    }
    say();
    spare::keep_none();
    lock().leaving = Leaving::Said;
    CHANGED.notify_all();
}

/// The same, because of a thread that never comes back. So nobody waits without a bound any more for what it may have.
pub(crate) fn leave_with_a_lost_thread(say: impl FnOnce()) {
    {
        let mut heap = lock();
        heap.has_lost_a_thread = true;
        if THE_TURN_IS_LOST.swap(false, Ordering::Acquire) {
            heap.is_collecting_in_place = false;
        }
        if heap.leaving == Leaving::No {
            heap.leaving = Leaving::BeingSaid;
        }
    }
    EMPTIED.notify_all();
    COLLECTED.notify_all();
    spare::a_thread_is_lost();
    leave(say);
}

/// Returns when the service knows that this process is leaving, or if `is_cancelled` says so; see [`wake`]. No run may end as
/// "not begun" before that.
pub(crate) fn wait_until_it_is_said(is_cancelled: impl Fn() -> bool) {
    let mut heap = lock();
    while heap.leaving != Leaving::Said && !is_cancelled() {
        #[cfg(all(test, feature = "ptrcomp"))]
        tests::WAIT_TO_BE_SAID.fetch_add(1, Ordering::Relaxed);
        heap = CHANGED.wait(heap).unwrap_or_else(PoisonError::into_inner);
    }
}

/// Whether nothing begins any more in this process. The service may not know yet, see [`wait_until_it_is_said`].
pub(crate) fn is_leaving() -> bool {
    lock().leaving != Leaving::No
}

/// Whether what live isolates may take, and what the runs need that wait, is no more than half of the heap. Then the
/// next run finds room for its share, unless many come at once or it asks for more than half.
pub(crate) fn is_half_free() -> bool {
    let heap = lock();
    heap.taken + heap.awaited <= SHARED_HEAP_BYTES / 2
}

/// Whether a run waits that may find no place for its largest object. If none waits, the next one waits for one compiled form at
/// most. Else one program that leaves no such place would keep all others from having any.
pub(crate) fn may_wait_for_a_piece() -> bool {
    lock().awaited > 0 && !has_a_piece(LARGEST_OBJECT + PIECE)
}

/// Runs that have their share: those whose isolate is being made or taken down too.
pub(crate) fn how_many_run() -> usize {
    lock().tenants.iter().flatten().count()
}

/// Call it before V8 starts. On macOS the first use of a `Condvar` takes memory, and [`wake`] is also called inside of V8:
/// for that memory a program could be lost with our lock. That can come before any run has waited: the first one that finds
/// too little room has the others counted before it does. The same goes for a `Mutex`: whoever says that a thread is lost takes
/// ours first, and the lost one may have the lock of that memory.
pub(crate) fn get_ready() {
    drop(lock());
    CHANGED.notify_all();
    EMPTIED.notify_all();
    COLLECTED.notify_all();
    to_stop::get_ready();
    spare::get_ready();
}

/// Those that wait look again: a run was cancelled, or there may be more room.
pub(crate) fn wake() {
    // With the lock, or it could come between the look of the run and its sleep.
    let heap = lock();
    CHANGED.notify_all();
    drop(heap);
}

/// Drops an isolate that is no run's. V8 keeps some of its pages, and they were nobody's before, too. So a run that has
/// emptied V8's store before that, or just now, could not see that it is worth doing again. Runs that wait hear of it here.
pub(crate) fn give_up<T>(isolate: T) {
    drop(isolate);
    is_given_up();
    wake();
}

/// The first half of that. It takes no lock. [`wake`] has to follow.
pub(crate) fn is_given_up() {
    GIVEN_UP.fetch_add(1, Ordering::Relaxed);
}

/// What an isolate holds that has started from a snapshot, before its program begins.
#[derive(Clone, Copy, Default)]
pub(crate) struct Held {
    pub(crate) bytes: usize,
    /// The range it takes for them.
    pub(crate) addresses: usize,
}

/// More than any state wastes. Its objects have at most [`MOST_IN_OBJECTS`], and take at most twice that of
/// the range, see [`addresses_of`]. The rest is for pages that are not full.
const MOST_WASTED: usize = MOST_IN_OBJECTS + 128 * MIB;

// So a run fits into an empty process, whatever its limit is.
const _: () = assert!(Limits::MAX_HEAP_BYTES + HEAP_CUSHION + MOST_WASTED <= SHARED_HEAP_BYTES);

impl Held {
    /// Addresses that hold nothing. Numbers that are not true must not end the process, so this is 0 then.
    fn wasted(self) -> usize {
        self.addresses.saturating_sub(self.bytes)
    }

    /// Whether a state can have these.
    pub(crate) fn can_be(self) -> bool {
        self.wasted() <= MOST_WASTED
    }
}

/// A run's claim to a [`Share`].
///
/// It is made when a run is accepted. The share is taken before its isolate is made, and given back when
/// that is gone. Whoever hears of the end of a run may use its share again at once: the claim ends
/// with [`release`](Self::release), and the next run waits until the memory is really there.
///
/// All claims together never pass what there is. So a run finds its share taken only if isolates of runs that have
/// ended are still there, or if programs have more than their shares: see [`Share::hold`].
pub(crate) struct Claim {
    heap_bytes: usize,
    held: Held,
    addresses: usize,
    turn: u64,
    /// These two change under the lock only. Until the end was said:
    is_claimed: AtomicBool,
    /// Until it has its share, or has ended without one.
    is_awaited: AtomicBool,
}

/// Why a run cannot begin here.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Refused {
    /// The process is about to end, or the run was cancelled.
    NotBegun,
    /// Programs that go on have what it needs, or have left it in pieces that are too small.
    NoRoom,
}

impl Claim {
    /// The service counts the same, so it never asks for more than there is.
    pub(crate) fn new(heap_bytes: usize, held: Held) -> Result<Self, Error> {
        let asked = share_of(heap_bytes, held);
        let mut heap = lock();
        let left = SHARED_HEAP_BYTES - heap.claimed;
        if asked > left {
            return Err(Error::NoHeapLeft { asked, left });
        }
        heap.claimed += asked;
        heap.awaited += asked;
        Ok(Self {
            heap_bytes,
            held,
            addresses: asked,
            turn: heap.turn(),
            is_claimed: AtomicBool::new(true),
            is_awaited: AtomicBool::new(true),
        })
    }

    /// Never waits for a program that goes on. It waits
    ///
    /// - while a [`Hold`] is there that is older;
    /// - for the isolates of runs that had ended before this one was accepted;
    /// - for V8 to close pages that nobody needs, if no program goes on that could have them instead;
    /// - for those pages, and for isolates of runs that ended later, for [`FREED_WITHIN`] at most.
    ///
    /// Beside others it also needs [a piece](Self::has_a_piece) for its largest object. For that alone it waits only
    /// for the isolates of runs that had ended before, and for the one that no run waits for.
    ///
    /// `is_cancelled` ends all that, see [`wake`]. `let_go` gives back what the thread of the run has and can do without. It
    /// comes before all else that makes room, and before the run waits or is sent away: others may need that room, and cannot ask
    /// for it. Not once the process is leaving: that can take a lock of V8 that a lost thread keeps, and first the run has to
    /// end as "not begun".
    pub(crate) fn take(
        &self,
        account: &Arc<Account>,
        is_cancelled: impl Fn() -> bool,
        let_go: impl FnOnce(),
    ) -> Result<Rc<Share>, Refused> {
        let addresses = self.addresses;
        let mut let_go = Some(let_go);
        // What was nobody's when the run had tried all it can to make that less, what of that programs had `BEYOND` their shares,
        // and `GIVEN_UP` and `all_gone` before it did. `None` also if it may have tried too early.
        // `BEYOND` alone can become less: then V8 keeps what a program had, and the sum is the same.
        // The first two can be the same though the store is not empty. A program gets pages from it and gives them back before it
        // was counted. Or V8 opens as much for a collection of garbage as it leaves after it, and the program is charged for the
        // same as before. Or one gives back as much as another is found to have more, before the run has looked. While a program
        // goes on, the run is sent away after `FREED_WITHIN`, once those that had ended before are gone. Once all have gone nobody else sees to those pages, so it
        // tries once more. `kept_pages` cannot do it: it needs room, and so much is awaited already.
        // Known gap, for which there is no test: if so many pages are kept then that the range has no room even for the isolate
        // that empties the store, nothing is done, and the run waits until V8 has closed enough of them.
        let mut tried = None;
        // Whether it has emptied the store when only the piece was missing, and if that was the last time. It does so at once, and
        // once more when those that it waits for have gone. Not for others: beside many short runs that would have no end.
        let mut emptied = None;
        // `GIVEN_UP` while the isolate that no run waits for was still to go after that. Whoever gives that one up adds to it before
        // the place is empty, so it is from before that. Others add to it too. Without our lock: V8 may have the other one.
        let look_at_spare = || {
            let before = GIVEN_UP.load(Ordering::Relaxed);
            spare::is_going().then_some(before)
        };
        let mut spare_goes = None;
        let mut until = None;
        let mut heap = lock();
        loop {
            if heap.leaving == Leaving::Said || is_cancelled() {
                self.is_no_longer_awaited(&mut heap);
                return Err(Refused::NotBegun);
            }
            let is_open = heap.leaving == Leaving::No && !heap.is_held(self.turn);
            let has_share = heap.taken + addresses <= SHARED_HEAP_BYTES;
            let may_begin = is_open && has_share;
            let is_short = heap.is_short(addresses);
            if may_begin && !is_short && self.has_a_piece(&heap) {
                break;
            }
            if heap.leaving == Leaving::No
                && let Some(let_go) = let_go.take()
            {
                drop(heap);
                let_go();
                heap = lock();
                continue;
            }
            let one_goes = heap.has_ended(|turn| turn <= self.turn);
            let mut at_most = None;
            if is_open && !one_goes && heap.has_running() {
                // What programs have beyond their shares they may keep, and so with the places they have. So nothing can come of a
                // wait. V8 may be closing pages that it had taken out of its store before: that is rare, and not waited for.
                let in_vain = if has_share {
                    !is_short && emptied == Some(true)
                } else {
                    !heap.has_ended(|_| true)
                };
                if in_vain {
                    self.is_no_longer_awaited(&mut heap);
                    return Err(Refused::NoRoom);
                }
                let now = Instant::now();
                let until = *until.get_or_insert(now + FREED_WITHIN);
                if until <= now {
                    self.is_no_longer_awaited(&mut heap);
                    counts::waited_in_vain();
                    return Err(Refused::NoRoom);
                }
                at_most = Some(until - now);
            }
            if may_begin {
                let given_up = GIVEN_UP.load(Ordering::Relaxed);
                let all_gone = heap.all_gone;
                if !is_short && spare_goes.is_some_and(|before| before != given_up) {
                    drop(heap);
                    spare_goes = look_at_spare();
                    heap = lock();
                    continue;
                }
                let left = || (nobodys(), BEYOND.load(Ordering::Acquire));
                let to_empty = if is_short {
                    tried != Some((left(), given_up, all_gone))
                } else {
                    emptied.is_none_or(|is_last| !is_last && !one_goes && spare_goes.is_none())
                };
                if to_empty {
                    drop(heap);
                    let given_back = GIVEN_BACK.load(Ordering::Acquire);
                    make_room(addresses, For::ARunToBegin);
                    if !is_short {
                        spare_goes = look_at_spare();
                        // If it went meanwhile, what is read after the look has it.
                        let all_had_gone = !one_goes
                            && spare_goes.is_none()
                            && GIVEN_UP.load(Ordering::Relaxed) == given_up;
                        emptied = Some(emptied.is_some() || all_had_gone);
                    }
                    let left = left();
                    // Read last: `charge` adds to it before `nobodys` can show what it gave back.
                    let is_all = GIVEN_BACK.load(Ordering::Relaxed) == given_back;
                    tried = is_all.then_some((left, given_up, all_gone));
                    // Anything may have changed meanwhile.
                    heap = lock();
                    continue;
                }
                // In this order: if only the piece is missing, whatever is closed from here on wakes the run.
                if !heap.is_short_until_closed(addresses) && self.has_a_piece(&heap) {
                    continue;
                }
            }
            heap = match at_most {
                None => CHANGED.wait(heap).unwrap_or_else(PoisonError::into_inner),
                Some(time) => {
                    let woken = CHANGED.wait_timeout(heap, time);
                    woken.unwrap_or_else(PoisonError::into_inner).0
                }
            };
        }
        self.is_no_longer_awaited(&mut heap);
        heap.taken += addresses;
        // Without a range there can be more programs than slots, and nobody asks whose a piece is.
        let free = heap.tenants.iter().position(Option::is_none);
        let slot = free.unwrap_or(SLOTS - 1);
        heap.tenants[slot] = Some(Tenant {
            turn: self.turn,
            ended: None,
            isolate: None,
        });
        if heap.awaited > 0 {
            // One that waited beside no program now waits beside this one, and so with a bound.
            CHANGED.notify_all();
        }
        let is_tight = heap.is_tight();
        drop(heap);
        account
            .javascript
            .begin(slot, account.tenant(), self.heap_bytes);
        mappings::begins(slot, account.tenant());
        if is_tight {
            spare::let_go();
        }
        Ok(Rc::new(Share {
            heap_bytes: self.heap_bytes,
            addresses,
            more: Cell::new(0),
            slot,
            // What a state says need not be true.
            known_new: Cell::new(0),
            known_bytes: Cell::new(self.held.bytes.min(self.heap_bytes)),
            known_code: Cell::new(0),
            known_addresses: Cell::new(self.held.addresses.min(addresses)),
            since: Cell::new(0),
            marked: Cell::default(),
            charged: Cell::new(0),
            beyond: Cell::new(0),
            has_begun: Cell::new(false),
            is_collecting: Cell::new(false),
            is_asked: Cell::new(false),
            is_past_limit: Cell::new(false),
            pages_after_stop: Cell::new(0),
            had_after_stop: Cell::new(None),
            is_collected_now: Cell::new(false),
            looked_at: Cell::new(0),
            lifted: Cell::new(0),
            is_last_lift: Cell::new(false),
            has_opened_a_large_one: Cell::new(false),
            refused: Cell::new(0),
            is_emptied_for_a_place: Cell::default(),
            steps_to_stop: Cell::new(STEPS_TO_STOP),
            left_to_stop: Cell::new(TO_STOP.min(addresses / 10)),
            time_to_wait_to_stop: Cell::new(to_stop::LONGEST_WAIT),
            refusal: Refusal::default(),
            waits_for_code: Cell::new(None),
            time_to_wait: Cell::new(code::LONGEST_WAIT),
            has_just_collected: Cell::new(false),
            may_have_exports: Cell::new(false),
            account: account.clone(),
        }))
    }

    /// Whether what is free has a piece for an object as large as the run may make one. Without it the run could be lost with
    /// `memory` within its limit, and the process with it.
    ///
    /// If no isolate is there, waiting or going elsewhere cannot give it a better one.
    fn has_a_piece(&self, heap: &Heap) -> bool {
        let largest = self.heap_bytes.min(LARGEST_OBJECT);
        // V8 puts a few words before the object.
        heap.tenants.iter().all(Option::is_none) || has_a_piece(largest + PIECE)
    }

    /// The end of the run is about to be said.
    pub(crate) fn release(&self) {
        let mut heap = lock();
        if !self.is_claimed.swap(false, Ordering::Relaxed) {
            return;
        }
        heap.claimed -= self.addresses;
        // If the run never got as far as to ask for its share.
        self.is_no_longer_awaited(&mut heap);
        let turn = heap.turn();
        // Its isolate may be gone already.
        let mut tenants = heap.tenants.iter_mut().flatten();
        if let Some(tenant) = tenants.find(|it| it.turn == self.turn) {
            tenant.ended = Some(turn);
        }
    }

    fn is_no_longer_awaited(&self, heap: &mut Heap) {
        if self.is_awaited.swap(false, Ordering::Relaxed) {
            heap.awaited -= self.addresses;
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        // Mostly it was released, and then nobody has to wait for the lock again.
        if *self.is_claimed.get_mut() {
            self.release();
        }
    }
}

/// The limit, what V8 can pass that by while it stops the program, and what the state wastes.
fn share_of(heap_bytes: usize, held: Held) -> usize {
    heap_bytes + HEAP_CUSHION + held.wasted()
}

/// What a program may take of the range, see [`share_of`]. Given back on drop, that is, when the isolate
/// is gone. Used on the thread of the run only.
pub(crate) struct Share {
    heap_bytes: usize,
    addresses: usize,
    /// Taken on top, out of what no share needs.
    more: Cell<usize>,
    slot: usize,
    /// What V8 held after the last collection of garbage, and the addresses that took at most.
    known_bytes: Cell<usize>,
    /// How much of that is the space for new objects.
    known_new: Cell<usize>,
    /// The machine code it held then. It is not in the range, and V8 counts it against the limit.
    known_code: Cell<usize>,
    known_addresses: Cell<usize>,
    /// Pieces opened since then.
    since: Cell<usize>,
    /// All its marks in [`OWNERS`] are within these steps.
    marked: Cell<Range<usize>>,
    /// Its part of [`CHARGED`]. Never more than `addresses` and `more` together.
    charged: Cell<usize>,
    /// Its part of [`BEYOND`].
    beyond: Cell<usize>,
    /// Everything the program starts from is there.
    has_begun: Cell<bool>,
    /// V8 is collecting garbage.
    is_collecting: Cell<bool>,
    /// The addresses ran out after a small collection, and V8 was asked for a full one.
    is_asked: Cell<bool>,
    /// See [`is_full`](Self::is_full).
    is_past_limit: Cell<bool>,
    pages_after_stop: Cell<usize>,
    /// The addresses it had when V8 first collected garbage after the stop, or what [`collected_now`](Self::collected_now) has
    /// put there later.
    had_after_stop: Cell<Option<usize>>,
    /// We had V8 collect all garbage inside a call of the program, and that has told it to stop, or was done in place of losing its
    /// thread. After that its thread is lost without another one. What V8 collects of its own accord does not count.
    is_collected_now: Cell<bool>,
    /// The addresses it had when it last had the others [looked at](Question::Look).
    looked_at: Cell<usize>,
    /// What V8's limit has to be again after [`lift`](Self::lift). 0 if it is.
    lifted: Cell<usize>,
    /// The program is stopped, and V8 gets no other limit, see [`lift`](Self::lift).
    is_last_lift: Cell<bool>,
    /// Since the last [`lift`](Self::lift): an object of more than one step.
    has_opened_a_large_one: Cell<bool>,
    /// The size of the piece that was refused last.
    refused: Cell<usize>,
    /// Whether V8 has given back all that it kept for nobody since it announced its last try, because the program found no place.
    is_emptied_for_a_place: Cell<bool>,
    /// See [`goes_on_to_stop`](Self::goes_on_to_stop). For all programs together less than a part of [`SPARE`].
    steps_to_stop: Cell<usize>,
    /// What it may still take past its share to stop in: see [`takes_what_is_free`](Self::takes_what_is_free).
    left_to_stop: Cell<usize>,
    /// How long it can still wait for its [turn](to_stop) to take more than that.
    time_to_wait_to_stop: Cell<Duration>,
    refusal: Refusal,
    /// V8 has collected garbage twice or a last time, and that can be for machine code: how long the program can still wait for room.
    waits_for_code: Cell<Option<Duration>>,
    /// How long it can wait for the next piece. A stopped program has only what is left of its last wait, which may have begun before: it has to come back soon.
    time_to_wait: Cell<Duration>,
    /// V8 has collected all garbage of its own accord, and the program has done no step since. See
    /// [`collected_once_more`](Self::collected_once_more).
    has_just_collected: Cell<bool>,
    /// See [`has_a_module`](Self::has_a_module).
    may_have_exports: Cell<bool>,
    account: Arc<Account>,
}

/// What has to happen after a collection of garbage.
#[derive(Debug, PartialEq)]
pub(crate) enum After {
    Enough,
    /// The addresses run out. Some of what the program has may be garbage that a small collection does not see.
    CollectAll,
    /// The same, and the program does not come to it: it is inside one long call. Or its thread would be lost. V8 has to do it
    /// before the call goes on, see [`Share::may_collect_now`] and [`Share::collected_now`].
    CollectAllNow,
    /// The program has more than there is for it.
    Stop,
    /// It was told to stop and did not, and goes on taking what others may need. Its thread must not go on.
    Lose,
}

impl Share {
    /// `addresses` are open for this program. What is beyond its share stays nobody's.
    fn charge(&self, addresses: usize) {
        let most = self.addresses + self.more.get();
        for (all, own, now) in [
            (&CHARGED, &self.charged, addresses.min(most)),
            (&BEYOND, &self.beyond, addresses.saturating_sub(most)),
        ] {
            let before = own.replace(now);
            if now < before {
                // First, so that whoever finds less finds this too.
                GIVEN_BACK.fetch_add(1, Ordering::Release);
            }
            // After what V8 has opened was counted, and `nobodys` reads in the other order. So a piece is nobody's for a
            // moment rather than missing. It wraps if this is less, and so does the sum.
            if now != before {
                all.fetch_add(now.wrapping_sub(before), Ordering::Release);
            }
        }
    }

    /// From now on what is opened on this thread counts for this program, until the result is dropped.
    /// Nothing is refused before [`run`](Self::run).
    pub(crate) fn enter(self: &Rc<Self>) -> Inside {
        INSIDE.set(Rc::as_ptr(self));
        SLOT.set(Some(self.slot));
        Inside(self.clone())
    }

    /// What V8 held on the heap when it was last asked, machine code included: after each collection of garbage, and when the
    /// program is counted.
    pub(crate) fn known(&self) -> usize {
        self.known_bytes.get() + self.known_code.get()
    }

    /// The same, and what V8 has opened since. The pages it has taken from those it keeps are missing, and new machine code.
    pub(crate) fn counted(&self) -> usize {
        self.known() + self.since.get()
    }

    /// The same with the new machine code, in whole steps.
    pub(crate) fn counted_with_code(&self) -> usize {
        let code = self.known_code.get();
        self.counted() - code + code.max(self.account.javascript.taken())
    }

    /// For its isolate, and what the state brings.
    fn steps_at_first(&self) -> u64 {
        steps_for_isolate(self.known_addresses.get())
    }

    /// It is charged for its isolate from now on, whether that is still to be made or was nobody's until now.
    pub(crate) fn has_isolate(&self) {
        let addresses = self.steps_at_first() as usize * PIECE;
        self.known_addresses.set(addresses);
        self.charge(addresses);
    }

    /// Everything the program starts from is on the heap.
    pub(crate) fn run(&self, isolate: &mut v8::Isolate) {
        self.has_begun.set(true);
        if !cfg!(feature = "ptrcomp") {
            return;
        }
        // Until now it is charged for all that its isolate might open, and most open far less. A program that waits may
        // have no other count for long, and the difference would hide what others have beyond their shares.
        self.measure(isolate);
        let mut heap = lock();
        if let Some(tenant) = &mut heap.tenants[self.slot] {
            tenant.isolate = Some(isolate.thread_safe_handle());
        }
        // Only if the state had more than it says.
        let is_short = heap.is_short(0);
        let is_awaited = heap.awaited > 0;
        drop(heap);
        if is_short {
            make_room(0, For::AProgram);
        } else if is_awaited {
            // Whoever waits could not have us counted while the state was loaded, and may wait for just that.
            CHANGED.notify_all();
        }
    }

    fn marks_steps(&self, steps: Range<usize>) {
        let before = self.marked.take();
        self.marked.set(if before.is_empty() {
            steps
        } else {
            before.start.min(steps.start)..before.end.max(steps.end)
        });
    }

    /// Whether what is opened on this thread is for the program, and not for V8's own work.
    fn is_running(&self) -> bool {
        self.has_begun.get() && !self.is_collecting.get()
    }

    /// V8 is about to collect garbage.
    pub(crate) fn collecting(&self) {
        self.is_collecting.set(true);
        if self.refusal.collecting() {
            self.collects_for_a_refused_request();
        }
    }

    /// So not for machine code: we do not refuse that. See [`collected_once_more`](Self::collected_once_more).
    pub(crate) fn collects_for_a_refused_request(&self) {
        self.has_just_collected.set(false);
    }

    /// V8 has collected garbage, of the whole heap if `is_full`.
    pub(crate) fn collected(&self, isolate: &mut v8::Isolate, is_full: bool) -> After {
        let is_enough = self.count(isolate, is_full);
        self.is_collecting.set(false);
        if self.goes_on_taking() {
            // Some of that may be garbage, and a small collection does not see that of old objects. So all of it is collected
            // before the thread is given up. Once: a call can make garbage without end.
            return if is_full || self.is_collected_now.replace(true) {
                After::Lose
            } else {
                After::CollectAllNow
            };
        }
        match (is_enough, is_full) {
            (true, _) => {
                self.is_asked.set(false);
                After::Enough
            }
            (false, true) => After::Stop,
            (false, false) if self.is_asked.replace(true) => {
                // V8 was asked to collect all, and does not come to that: the program is inside one long call. Once is
                // enough if that stops it: after that it may take no more.
                if !self.is_collected_now.get() && self.takes_from_others() {
                    After::CollectAllNow
                } else {
                    After::Enough
                }
            }
            (false, false) => After::CollectAll,
        }
    }

    /// Before all garbage is collected as [`After::CollectAllNow`] says. The program may have to wait here for others that do the
    /// same, and an error says what has to happen instead. Keep the result until the garbage is collected.
    pub(crate) fn may_collect_now(&self) -> Result<InPlace, After> {
        let in_place_of_its_thread = self.is_collected_now.get();
        let turn = InPlace::begin(in_place_of_its_thread).ok_or(After::Lose)?;
        // The others may have given back enough meanwhile. One that is to be stopped collects all the same: all that wait would see that at
        // once, go on, and take it together.
        if in_place_of_its_thread && !self.goes_on_taking() {
            self.is_collected_now.set(false);
            return Err(After::Enough);
        }
        // What V8 opens for this nobody can refuse, and programs that keep to their shares would be refused for it. Where the shares are given
        // away, one that is to be stopped never finds so much, and would be stopped for garbage. But once a thread is lost, the process
        // ends soon, and what that one has does not come back. Then those that keep to their shares go first.
        let is_short = || open_or_promised(STEPS.load(Ordering::Relaxed)) + MOVES > ROOM;
        if (in_place_of_its_thread || lock().has_lost_a_thread) && is_short() {
            // It may be so only for what V8 keeps of programs that have ended.
            empty_the_store_and_wait();
            if is_short() {
                return Err(After::Lose);
            }
        }
        Ok(turn)
    }

    /// The garbage was collected as [`After::CollectAllNow`] says.
    pub(crate) fn collected_now(&self, isolate: &mut v8::Isolate) -> After {
        // Set before: its thread was about to be lost. If not, this is to stop it.
        let in_place_of_its_thread = self.is_collected_now.get();
        let after = self.collected(isolate, true);
        if after == After::Stop || in_place_of_its_thread {
            // The call goes on, so the program gets nothing more while it may take from others. This also counts for
            // one that was stopped before and had more then: it could take that much again. The space for new objects is
            // at its smallest here, and to grow back to its size counts as taking more.
            let has = self.known_addresses.get();
            let had = self.had_after_stop.get().filter(|_| in_place_of_its_thread);
            self.had_after_stop
                .set(Some(had.map_or(has, |had| had.min(has))));
            self.is_collected_now.set(true);
        }
        after
    }

    fn last_try_is_over(&self) {
        self.refusal.last_try_is_over();
        self.needs_no_room_for_code();
        self.may_go_on();
    }

    /// V8 has what it asked for, and can be busy with that for long. If the program is not told to stop, it needed no more than it may have, and
    /// its [turn](to_stop) is over.
    fn may_go_on(&self) {
        if !self.account.is_over() {
            to_stop::is_over(self.slot);
        }
    }

    /// V8 has the piece of machine code that it has collected garbage for, or did so for something else, or the program has to stop first.
    pub(crate) fn needs_no_room_for_code(&self) {
        self.has_just_collected.set(false);
        self.waits_for_code.set(None);
        code::has_taken(self.slot);
    }

    #[cfg(test)]
    pub(crate) fn has_just_collected(&self) -> bool {
        self.has_just_collected.get()
    }

    #[cfg(test)]
    pub(crate) fn has_new_objects(&self) -> bool {
        self.known_new.get() > 0
    }

    /// Whether V8 has a higher limit for now. See [`lift`](Self::lift).
    #[cfg(test)]
    pub(crate) fn is_lifted(&self) -> bool {
        self.lifted.get() != 0
    }

    /// A function that a module of WebAssembly exports needs machine code to be called. The program makes its first module.
    pub(crate) fn has_a_module(&self) {
        self.may_have_exports.set(true);
    }

    pub(crate) fn may_have_exports(&self) -> bool {
        self.may_have_exports.get()
    }

    /// V8 has collected all garbage of its own accord. If it finds no room for a piece of machine code, it does so twice, one right after
    /// the other, and tries again after each. For regular expressions it then [collects a last time](Self::may_need_room_for_code). For
    /// faster code of JavaScript it does without. But what an export of WebAssembly needs to be called it must have, and it gives the
    /// program up at once. So a program that may have any waits after the second one. V8 does not say which of these it is, so such a
    /// program can wait for faster code too. (That V8 leaves none of the two out is a flag of ours in `engine.rs`:
    /// `--no-detect-ineffective-gcs-near-heap-limit`.)
    ///
    /// For a request that we have refused V8 does the same, but we know of that, see
    /// [`collects_for_a_refused_request`](Self::collects_for_a_refused_request).
    ///
    /// `says_that_it_is_over`: that what V8 did before this collection is over, which ends any wait for that. The caller has the program do
    /// that between two steps too.
    pub(crate) fn collected_once_more(&self, says_that_it_is_over: impl FnOnce()) {
        let is_second = self.has_just_collected.get();
        let left = self.waits_for_code.get();
        says_that_it_is_over();
        self.has_just_collected.set(true);
        // One that has filled its own heap is about to be told to stop. Then it has no time for that.
        if is_second && !self.has_filled(old_heap_of(self.heap_bytes)) {
            self.waits_for_code
                .set(Some(left.unwrap_or(self.time_to_wait.get())));
        }
    }

    /// V8 announces its last collections of garbage, and that can be for machine code.
    pub(crate) fn may_need_room_for_code(&self) {
        if self.waits_for_code.get().is_none() {
            self.waits_for_code.set(Some(self.time_to_wait.get()));
        }
    }

    /// V8 has collected garbage and tries once more. See [`code::wait_for_room`].
    pub(crate) fn wait_for_room_for_code(&self) {
        if let Some(left) = self.waits_for_code.get() {
            // It waits with its turn if there is room in all: we cannot tell what V8 wants. Without any it most likely wants this. If it is told to stop it keeps
            // the turn in any case, so others can wait for it that much longer.
            if to_stop::has_the_turn(self.slot) && code::is_short() {
                self.may_go_on();
            }
            let left = Cell::new(left);
            code::wait_for_room(self.slot, &left);
            self.waits_for_code.set(Some(left.get()));
            if self.account.is_over() {
                self.time_to_wait.set(left.get());
            }
        }
    }

    /// See [`Refusal::is_last_try`].
    pub(crate) fn is_last_try(&self) -> bool {
        let is_last = self.refusal.is_last_try();
        if is_last {
            self.is_emptied_for_a_place.set(false);
            // V8 may find a place in the pages it has then, and not ask again. The next request has tries of its own.
            self.interrupt(count_now, ptr::null_mut());
        }
        is_last
    }

    /// V8 is about to collect garbage a last time for a request, and cannot go on without what that needs. If that is more than its share, or can
    /// be, the program gets its [turn](to_stop). Call this before it is told to stop: then it has little time.
    ///
    /// `knows_how_much`: the request was [refused](Self::is_last_try) before. Otherwise V8 has come to its own limit, or finds no place, and does not say
    /// for how much: for a table of a `Map` it asks us only after that.
    ///
    /// It does not wait for its turn once it is told to stop: all its time is for that. Nor while others wait for this one, to [collect](InPlace) their
    /// garbage. If V8 may be here for want of room for machine code, which is not in the range, it takes no turn either: it can have to wait for that
    /// room, and others would wait for it.
    ///
    /// Nor does it wait while it makes a WebAssembly module: whoever has the turn may have to wait for that before it can collect.
    pub(crate) fn gets_room_to_stop(&self, limit: usize, knows_how_much: bool) {
        if !cfg!(feature = "ptrcomp") {
            return;
        }
        let may_need_it = if knows_how_much {
            self.past_with(self.refused.get()) > 0
        } else {
            !code::is_short() || self.has_filled(limit)
        };
        if !may_need_it {
            return;
        }
        let tenant = self.account.tenant();
        if !to_stop::takes(self.slot, tenant) {
            let has_to_stop = || self.account.is_over();
            if HAS_THE_TURN.get() || wasm_places::this_thread_makes_one() || has_to_stop() {
                return;
            }
            // Nobody else is to wait for this one meanwhile.
            code::has_taken(self.slot);
            if !to_stop::wait(self.slot, tenant, &self.time_to_wait_to_stop, has_to_stop) {
                return;
            }
        }
        // The isolate that no run waits for can be most of what is in its way. However much the shares leave now: others can take that
        // before this one asks.
        spare::let_go_if_large();
        if wait_until_it_is_gone() == Wait::Over {
            empty_the_store_in_a_turn();
        }
        // Others can have what counts as nobody's, within their shares. Mostly they have looked before V8 has collected all garbage. What V8 keeps
        // for nobody goes then, see `count`.
        if self.is_too_much_nobodys() {
            ask_all(Question::Look);
        }
    }

    /// Whether so much is missing in what the [turn](to_stop) gives that it is worth an isolate to have V8 give it back. It keeps what programs have
    /// past their shares, and a small isolate made ahead stays.
    fn is_too_much_nobodys(&self) -> bool {
        nobodys() > LEFT_OPEN + BEYOND.load(Ordering::Acquire)
    }

    /// How much of `len` bytes more would be past its share. V8 gives it pages that it has kept, and asks nobody. So it can be past that already, and
    /// that is no part of it.
    fn past_with(&self, len: usize) -> usize {
        let has = self.known_addresses.get() + self.since.get();
        (has + len).saturating_sub(has.max(self.addresses + self.more.get()))
    }

    /// Whether the program has all but a step of `limit`, which V8 has for the old objects and machine code. What there is for new objects is
    /// no part of that.
    fn has_filled(&self, limit: usize) -> bool {
        self.counted() - self.known_new.get() + PIECE >= limit
    }

    /// V8 cannot make an object and is about to collect garbage for it a last time. Whether that is because the
    /// heap is full. `limit`: what V8 lets the old objects have now.
    ///
    /// V8 announces it in the same way if it finds no place in the range, and does not always ask us before. It lets
    /// go of the pages of ended programs then, and there may be a place. If the program has far less than its limit,
    /// we cannot tell. Then it goes on, and what V8 asks for next is not refused: it stops the program if that is
    /// more than its limit has room for.
    pub(crate) fn is_full(&self, limit: usize) -> bool {
        if !cfg!(feature = "ptrcomp") {
            // There is no range, and nothing is counted.
            return true;
        }
        self.refused.set(0);
        self.refusal.last_try();
        self.is_emptied_for_a_place.set(false);
        let is_full = self.has_filled(limit);
        if !is_full {
            self.is_past_limit.set(true);
        }
        is_full
    }

    /// The limit for V8 when it has come to its own. `initial`: the first it had.
    ///
    /// A table that grows needs its old size and twice that at the same time. V8 has to let that through, or the thread
    /// is lost. So it has no limit for the request it is at, which is counted in [`may_open`](Self::may_open). Right
    /// after that it needs one again, see [`lowered`](Self::lowered): nobody asks us for machine code, nor for the pages
    /// that V8 opens while it collects garbage.
    ///
    /// Once the program is stopped, V8 gets that one time more. A call that does not stop when told would go on growing. In its [turn](to_stop)
    /// it gets it again after each object of more than one step, as long as that limit leaves it no more than the turn gives: if many arrays grow, V8 comes to its limit for one after
    /// the other. Not for pages: V8 opens those while it collects garbage too, and then nobody is asked.
    pub(crate) fn lift(&self, current: usize, initial: usize) -> usize {
        let limit = initial + HEAP_CUSHION;
        if !cfg!(feature = "ptrcomp") {
            return limit;
        }
        let has_opened_a_large_one = self.has_opened_a_large_one.take();
        if self.account.is_over() && self.is_last_lift.replace(true) {
            let has = self.known_addresses.get() + self.since.get();
            // The limit that V8 has after that is a quarter more than what it has, see `lowered`.
            let is_within_its_turn =
                to_stop::has_the_turn(self.slot) && has + has / 4 <= self.addresses + TO_STOP_ALONE;
            if !has_opened_a_large_one || !is_within_its_turn {
                return current;
            }
        }
        self.lifted.set(limit);
        RANGE_BYTES
    }

    /// The request that V8 announced its last collection for is over. The limit it has to get again, if it has another.
    pub(crate) fn lowered(&self) -> Option<usize> {
        self.last_try_is_over();
        let limit = self.lifted.get();
        if limit == 0 {
            return None;
        }
        let has = self.known_bytes.get() + self.known_code.get() + self.since.get();
        // V8 sets none that is less than what is on the heap and a quarter of that, garbage included. Then it has to be
        // told again after the next collection.
        if has + has / 4 <= limit {
            self.lifted.set(0);
        }
        Some(if self.account.is_over() {
            limit.max(has + AFTER_STOP)
        } else {
            limit
        })
    }

    /// V8 calls `callback` between two steps of the program.
    pub(crate) fn interrupt(
        &self,
        callback: unsafe extern "C" fn(v8::UnsafeRawIsolatePtr, *mut c_void),
        data: *mut c_void,
    ) {
        let program = lock().program(self.slot);
        if let Some(program) = program {
            interrupt(&program, callback, data);
        }
    }

    /// The program asks for a piece of `len` bytes. Whether it gets it; then it is counted as open.
    fn may_open(&self, len: usize) -> bool {
        let after_stop = self.pages_after_stop.get();
        // If the first says yes and the piece is refused all the same, it is the addresses that run out, and not the heap.
        // An object that grows within the last step it has opens nothing: that costs nobody anything.
        let is_granted = self.is_within_limit(len)
            && (len == 0
                || if self.may_go_past(len) && self.hold(len) {
                    open_for_program(len)
                } else {
                    self.takes_what_is_free(len)
                        || self.goes_on_to_stop(len)
                        || self.takes_of_the_place(len)
                });
        if is_granted {
            self.refusal.granted();
            self.may_go_on();
            self.since.set(self.since.get() + len);
            let has = self.known_addresses.get() + self.since.get();
            self.charge(has);
            if len > PIECE {
                self.has_opened_a_large_one.set(true);
            }
            if self.has_just_collected.get() || self.waits_for_code.get().is_some() {
                // So it was for this, and what V8 does with it can take long.
                self.needs_no_room_for_code();
            }
        } else {
            // V8 asks several times for each piece.
            self.pages_after_stop.set(after_stop);
            self.refusal.refused();
            self.refused.set(len);
        }
        is_granted
    }

    fn is_within_limit(&self, len: usize) -> bool {
        let more = self.since.get() + len;
        // V8 keeps its own limit for pages, but not for the request it has come to that for, and never for a large object.
        if self.known_bytes.get() + more > self.heap_bytes + HEAP_CUSHION {
            if self.account.is_over() {
                if len <= PIECE {
                    self.pages_after_stop.set(self.pages_after_stop.get() + len);
                }
                let most = self.heap_bytes + HEAP_CUSHION + LARGE_AFTER_STOP;
                if self.pages_after_stop.get() > AFTER_STOP || self.known_bytes.get() + more > most
                {
                    return false;
                }
            } else if self.refusal.is_last() {
                self.account.stop();
            } else {
                // Some of it may be garbage. V8 collects that and asks again.
                return false;
            }
        }
        true
    }

    /// A program that is stopped soon sees that, but until then it may need more objects than fit into its share. It gets a
    /// tenth of its share on top, [`TO_STOP`] at most, for once and in pieces of any size, as long as that is free beside all
    /// shares, also those that nobody has yet, and [`LEFT_BY_THE_STOPPED`] too. Whether it gets `len`; then that is open.
    ///
    /// The one that has the [turn](to_stop) gets as much as is free that way: [`TO_STOP_ALONE`]. It can be here before it is told to stop: its share is
    /// full of addresses, and its heap not of bytes. So it is told with what it gets; if it gets nothing, all is as for one without the turn.
    ///
    /// Only for the last try of a request: V8 has collected all garbage then, and cannot go on without. Sooner it would be
    /// room for garbage, and that counts against the program and against runs that begin.
    ///
    /// Nothing is kept for it. If others have the room, it has [a few steps](Self::goes_on_to_stop).
    fn takes_what_is_free(&self, len: usize) -> bool {
        if !self.refusal.is_last() {
            return false;
        }
        let past = self.past_with(len);
        let left = self.left_to_stop.get();
        let has_enough_left = self.account.is_over() && past <= left;
        if !has_enough_left && !to_stop::has_the_turn(self.slot) {
            return false;
        }
        // Until it is charged: another one could find the same room free.
        let heap = lock();
        let may =
            fits_beside_all_runs(nobodys() + past + LEFT_BY_THE_STOPPED) && open_for_program(len);
        if may {
            self.left_to_stop.set(left.saturating_sub(past));
            self.charge(self.known_addresses.get() + self.since.get() + len);
        }
        drop(heap);
        if may {
            self.account.stop();
        }
        may
    }

    /// Without a few small objects its thread would be lost, so it gets these whoever has the room. One that is inside a long
    /// call of V8's own code goes on for longer, and is lost. Whether it gets `len`; then that is open.
    fn goes_on_to_stop(&self, len: usize) -> bool {
        let left = self.steps_to_stop.get();
        let may = self.account.is_over() && len <= PIECE && left > 0 && open_for_program(len);
        self.steps_to_stop.set(left - usize::from(may));
        may
    }

    /// Whether the program may have a piece of `len`, as far as that is past its share. The shares of the others are the matter of [`hold`](Self::hold).
    ///
    /// Not while mappings are short: a few programs that cut their large arrays short would bring all others to their end. What it has had since we last
    /// looked it can have again. And only if that [leaves a place](Self::leaves_a_place).
    fn may_go_past(&self, len: usize) -> bool {
        let is_more = self.goes_past(len, self.addresses + self.more.get());
        !(is_more && addresses::are_for_shares_only()) && self.leaves_a_place(len)
    }

    /// Whether the program has more than `most` with a piece of `len`. One that is being stopped soon gives back what it gets, and a refusal would cost its
    /// thread. It gets few pages, and large objects, which are one mapping each.
    fn goes_past(&self, len: usize, most: usize) -> bool {
        let has = self.known_addresses.get() + self.since.get();
        len > 0 && has + len > most && !self.account.is_over()
    }

    /// Whether the range has a place left for what a [turn](to_stop) gives, if the program opens a piece of `len` past its share. It can leave
    /// holes everywhere long before the sum of all is used up. V8 does not ask us for a piece that it finds no place for, so its thread would be lost.
    /// What it gets to stop is not refused for that.
    fn leaves_a_place(&self, len: usize) -> bool {
        if !self.goes_past(len, self.addresses) {
            return true;
        }
        // A small one fills up a hole, or takes a step of the place. A large one could be all of it.
        let large = if len > PIECE {
            len.min(LARGEST_OBJECT)
        } else {
            0
        };
        has_a_place_for(TO_STOP_ALONE + large)
    }

    /// It is the last try, and there is room, but no [place](Self::leaves_a_place) that it would leave, or mappings are short. V8 cannot go on without the piece, and may never
    /// have asked before. So the program gets it, and is stopped with that. Whether it does; then that is open.
    fn takes_of_the_place(&self, len: usize) -> bool {
        let may = self.refusal.is_last() && self.hold(len) && open_for_program(len);
        if may {
            self.account.stop();
        }
        may
    }

    /// How far past its share the program can be with what the shares of the others leave.
    fn most_past(&self, heap: &Heap) -> usize {
        // Without that, a run would find its share taken more often, and be sent away. One that is being stopped soon
        // gives back what it gets, and a refusal would cost its thread.
        let awaited = if self.account.is_over() {
            0
        } else {
            heap.awaited
        };
        let others = heap.taken - self.more.get();
        (SHARED_HEAP_BYTES - others).saturating_sub(awaited)
    }

    /// The program needs `next` on top of the addresses it has. False if they are more than its share and there is
    /// no rest.
    fn hold(&self, next: usize) -> bool {
        let has = self.known_addresses.get() + self.since.get();
        let more = (has + next).saturating_sub(self.addresses);
        let had = self.more.get();
        if more == had || (next > 0 && more < had) {
            return true;
        }
        let mut heap = lock();
        let others = heap.taken - had;
        // What the program has beyond its share is nobody's until now, and then no longer.
        let beyond = has - self.charged.get().min(has);
        if more > had
            && (more > self.most_past(&heap) || heap.is_short((more - had).saturating_sub(beyond)))
        {
            // The heap may be far from its limit. The callers stop the program with `memory` for want of another
            // reason: see <https://github.com/rifty-labs/isotape/issues/3>.
            return false;
        }
        heap.taken = others + more;
        let is_tight = heap.is_tight();
        drop(heap);
        if is_tight {
            spare::let_go();
        }
        self.more.set(more);
        self.charge(has);
        if more < had {
            CHANGED.notify_all();
        }
        true
    }

    pub(crate) fn slot(&self) -> usize {
        self.slot
    }

    /// The isolate is gone, and its machine code with it. The rest is kept until this goes.
    pub(crate) fn has_no_isolate_any_more(&self) {
        // Whoever has the turn next looks at once at what is nobody's. Pages of this one that are kept count twice until this goes, there and with
        // what all have: whoever finds no room for that reason has them given back first.
        self.charge(0);
        to_stop::is_over(self.slot);
        self.account.javascript.end(self.slot);
        mappings::has_gone(self.slot);
    }

    /// Asks V8 what is on the heap. `isolate` was made after [`enter`](Self::enter).
    pub(crate) fn held(&self, isolate: &mut v8::Isolate) -> Held {
        self.spaces(isolate).0
    }

    /// What [`held`](Self::held) says, and the bytes of machine code: in pages for many functions, and in large ones.
    fn spaces(&self, isolate: &mut v8::Isolate) -> (Held, usize, [usize; 2]) {
        let (mut bytes, mut new, mut large, mut code) = (0, 0, 0, [0; 2]);
        for index in 0..isolate.number_of_heap_spaces() {
            let Some(space) = isolate.get_heap_space_statistics(index) else {
                continue;
            };
            match space.space_name().to_bytes() {
                // Not in this range.
                b"code_space" => {
                    code[0] += space.space_size();
                    continue;
                }
                b"code_large_object_space" => {
                    code[1] += space.space_size();
                    continue;
                }
                // Shared by all.
                b"read_only_space" => continue,
                b"new_space" => new += space.space_size(),
                b"new_large_object_space" => {
                    new += space.space_size();
                    large += space.space_size();
                }
                b"large_object_space" | b"trusted_large_object_space" => {
                    large += space.space_size();
                }
                _ => {}
            }
            bytes += space.space_size();
        }
        let held = Held {
            bytes,
            addresses: bytes - large + addresses_of(large, &MARKED[self.slot]),
        };
        (held, new, code)
    }

    /// Finds out what the program has. Some of that can have been nobody's.
    fn measure(&self, isolate: &mut v8::Isolate) -> Held {
        counts::heap_counted();
        let (held, new, code) = self.spaces(isolate);
        self.known_bytes.set(held.bytes);
        self.known_new.set(new);
        let [small, large] = code;
        self.known_code.set(small + large);
        self.account.javascript.count(self.slot, small, large);
        self.known_addresses.set(held.addresses);
        self.since.set(0);
        self.charge(held.addresses);
        held
    }

    /// Counts the program between two of its steps. `false` if it has more than it may: some of it may be garbage.
    ///
    /// If somebody `only_looks`, or it is about to sleep, it needs nothing on top of its share now. So it takes nothing that others
    /// may wait for, and it has too much only if that leaves the others too little of theirs.
    fn recount(&self, isolate: &mut v8::Isolate, only_looks: bool) -> bool {
        self.last_try_is_over();
        let counted = || (self.charged.get(), self.beyond.get());
        let before = counted();
        self.measure(isolate);
        let is_held = if only_looks && self.beyond.get() > 0 {
            let has_room = || !lock().is_short(0);
            // That can be pages of programs that have ended, and is not its fault.
            has_room() || {
                empty_the_store_and_wait();
                has_room()
            }
        } else {
            self.hold(0)
        };
        if counted() != before {
            // Someone may wait for that. If nothing has changed nobody hears of it: they would ask again.
            wake();
        }
        is_held
    }

    /// Whether the program has more than its share, and that leaves the others too little of theirs.
    ///
    /// V8 opens pages while it collects garbage, and nobody can refuse them. After [`lift`](Self::lift) it takes no limit
    /// below what is on the heap and a quarter more, also for a program that is stopped. With a large heap that is more than
    /// [`SPARE`]. [`HEAP_CUSHION`] is for what the others that do the same open until their next count.
    fn takes_from_others(&self) -> bool {
        let is_short = || lock().is_short(HEAP_CUSHION);
        let has = self.known_addresses.get();
        if has <= self.addresses + self.more.get() {
            return false;
        }
        if !is_short() {
            // Others may have pages that V8 had kept, and we do not see those. Once it is short it can be too late to ask. All
            // others pay for that, so this one has to have grown by a step since the last time, or to have become much smaller:
            // if it takes and gives back the same step all the time nobody hears of it.
            let last = self.looked_at.get();
            if (has > last || has + AFTER_STOP <= last) && lock().is_short(SPARE) {
                self.looked_at.set(has);
                ask_all(Question::Look);
            }
            return false;
        }
        // That can be pages of programs that have ended, and nobody pays for those.
        empty_the_store_and_wait();
        is_short()
    }

    /// Whether the program is stopped, has taken more since, and [takes from others](Self::takes_from_others). Asked once
    /// after each collection of garbage.
    ///
    /// A program that has taken no more since its stop is about to end, and then all it has is free again. Without its
    /// thread nothing of it would be.
    fn goes_on_taking(&self) -> bool {
        if !self.account.is_over() {
            return false;
        }
        let has = self.known_addresses.get();
        let Some(had) = self.had_after_stop.get() else {
            self.had_after_stop.set(Some(has));
            return false;
        };
        has > had && self.takes_from_others()
    }

    /// After a collection of garbage. Whether the program has what it may.
    fn count(&self, isolate: &mut v8::Isolate, is_full: bool) -> bool {
        // While a state is loaded only a part of it is there. We know all of it from the snapshot.
        if !self.has_begun.get() {
            return true;
        }
        let held = self.measure(isolate);
        let bytes = held.bytes + self.known_code.get();
        // Machine code is not asked for, and V8 opens many pages while it collects. So this is where both are seen
        // once V8 has come to its limit. Some of it may be garbage until all of that is collected.
        let most = self.heap_bytes + if is_full { 0 } else { HEAP_CUSHION };
        let is_past = self.is_past_limit.get() && bytes > most;
        // V8 asks for that once more now, and a program that is stopped first keeps its thread.
        let next = if self.refusal.is_last() {
            self.refused.get()
        } else {
            0
        };
        // Here too. Whoever is refused it for want of a place or of mappings is not charged for it.
        let holds = || self.may_go_past(next) && self.hold(next);
        let mut is_held = holds();
        // What it has past both counts as nobody's already.
        let lacks = (held.addresses + next)
            .saturating_sub(self.addresses + self.more.get() + self.beyond.get());
        // V8 does not always ask before its last try. What it asks for then is a page at least.
        let asks = next.max(PIECE);
        let heap = lock();
        let (is_short, is_awaited) = (heap.is_short(lacks), heap.awaited > 0);
        let more = (held.addresses + asks).saturating_sub(self.addresses);
        // As in `hold`: it keeps what it once had.
        let have_the_shares_room = more <= self.most_past(&heap).max(self.more.get());
        drop(heap);
        // Once for each last try: what is in the way after that is not V8's. And a place is no help if the shares leave no room.
        let lacks_a_place = is_full
            && self.refusal.is_last()
            && !self.is_emptied_for_a_place.get()
            && have_the_shares_room
            && !self.leaves_a_place(asks);
        let has_the_turn = to_stop::has_the_turn(self.slot);
        // The pages that V8 has just collected are nobody's now, and V8 would give them to any program. They can also be all that is in the way of a place.
        if is_short || (lacks_a_place && !has_the_turn) {
            let is_emptied = empty_the_store_and_wait();
            if lacks_a_place && is_emptied {
                self.is_emptied_for_a_place.set(true);
            }
            is_held = is_held || holds();
            // One that has too much itself asks nobody. Two of them would keep each other counting for ever.
            if is_held && lock().is_short(0) {
                ask_all(Question::Count);
            }
        } else if lacks_a_place
            || (is_full && self.refusal.is_last() && has_the_turn && self.is_too_much_nobodys())
        {
            // Neighbours have collected garbage while V8 did so for the last try of this one: that fills V8's store again.
            let is_emptied = empty_the_store_in_a_turn();
            if lacks_a_place && is_emptied {
                self.is_emptied_for_a_place.set(true);
            }
            is_held = is_held || holds();
        }
        if is_awaited {
            // Less may be nobody's than before.
            CHANGED.notify_all();
        }
        kept_pages::pages_were_left();
        is_held && !is_past
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        // V8 keeps pages for others. From here on they are nobody's.
        for owner in &OWNERS[self.marked.take()] {
            let mark = owner.load(Ordering::Relaxed);
            if slot_of(mark) == Some(self.slot) {
                disown(owner, mark);
            }
        }
        self.charge(0);
        to_stop::is_over(self.slot);
        self.account.javascript.end(self.slot);
        mappings::has_gone(self.slot);
        let mut heap = lock();
        let gone = heap.tenants[self.slot].take();
        heap.all_gone += u64::from(heap.tenants.iter().all(Option::is_none));
        for asked in &mut heap.asked {
            *asked &= !(1 << self.slot);
        }
        heap.taken -= self.addresses + self.more.get();
        drop(heap);
        CHANGED.notify_all();
        kept_pages::pages_were_left();
        // Not under the lock: it can have the last handle of the isolate, and that is memory.
        drop(gone);
    }
}

/// While this is there, no run begins that is accepted later. Its owner is a run whose end is said
/// though its thread is still busy. If it does not come back, the process has to end, and a run
/// that had begun meanwhile could be lost with it, through no fault of its own.
pub(crate) struct Hold(u64);

impl Hold {
    pub(crate) fn new() -> Self {
        let mut heap = with_a_place();
        let turn = heap.turn();
        heap.holds.push(turn);
        Self(turn)
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        lock().holds.retain(|&turn| turn != self.0);
        CHANGED.notify_all();
    }
}

/// The most addresses that large objects of `bytes` in all can take, for a program that has `marked`: see [`OWNERS`].
///
/// Those in one step each look like any page when V8 opens them. There are no more of them than steps that look so,
/// and each has at least [`LARGE_OBJECT`] of the bytes that are not in steps we know.
///
/// V8 cannot tell us which is which, so this stays the most it can be:
/// - Its figures for each space are sums. To ask for them right after each step does not work either: V8 gives up the place
///   for the next objects for that (`Heap::FreeMainThreadLinearAllocationAreas`), and a step is opened inside of an
///   allocation.
/// - It marks a large object where it starts. But a large object can grow in place, so what stands at the start of a
///   later step can be bytes of the program, and look like any mark.
fn addresses_of(bytes: usize, marked: &AtomicU64) -> usize {
    let marked = marked.load(Ordering::Relaxed);
    let count = |unit: u64| (marked / unit % (1 << 20)) as usize;
    let rest = bytes.saturating_sub(count(1) * PAGE);
    (count(LARGE) + (rest / LARGE_OBJECT).min(count(SINGLE))) * PIECE
}

thread_local! {
    // Constant and without a destructor, so that the hooks can read them at any time.
    /// The share of the program whose isolate lives on this thread, or null.
    static INSIDE: Cell<*const Share> = const { Cell::new(ptr::null()) };
    /// The slot of that share, also while something else is opened on this thread and `INSIDE` is null.
    static SLOT: Cell<Option<usize>> = const { Cell::new(None) };
    /// While there are [`Pieces`] on this thread: all their marks in [`OWNERS`] are from the first of these steps to before
    /// the second.
    static AHEAD: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
}

/// What V8 opens on this thread for an isolate that no run waits for, while it loads a state. It is nobody's. But the run that
/// gets the isolate has to know its large objects, or it would count too little for them: see [`addresses_of`]. So they are
/// marked for a slot that no program has. There is one such isolate at a time, until its run has the marks.
pub(crate) struct Pieces(());

impl Pieces {
    pub(crate) fn note() -> Self {
        AHEAD.set(Some((OWNERS.len(), 0)));
        Self(())
    }

    /// They belong to the program with this share now. V8 can close one on another thread meanwhile, and another run can open
    /// something in its place. Then that mark is no longer ours to give.
    pub(crate) fn give_to(self, share: &Share) {
        let steps = marked_ahead();
        for owner in &OWNERS[steps.clone()] {
            let mark = owner.load(Ordering::Relaxed);
            if slot_of(mark) == Some(NO_PROGRAMS_SLOT) {
                #[cfg(all(test, feature = "ptrcomp"))]
                tests::a_mark_was_read();
                pass_on(owner, mark, share.slot);
            }
        }
        share.marks_steps(steps);
        // Nothing is left to take away.
        AHEAD.set(None);
    }
}

impl Drop for Pieces {
    fn drop(&mut self) {
        // V8 keeps pages of the isolate for others.
        for owner in &OWNERS[marked_ahead()] {
            let mark = owner.load(Ordering::Relaxed);
            if slot_of(mark) == Some(NO_PROGRAMS_SLOT) {
                disown(owner, mark);
            }
        }
        AHEAD.set(None);
    }
}

fn marked_ahead() -> Range<usize> {
    let (from, to) = AHEAD.get().unwrap_or((0, 0));
    from.min(to)..to
}

/// Whether one object of `bytes` is within the limit of the program on this thread. For what V8 makes from
/// outside: it would let the first one through whatever the limit is.
pub(crate) fn fits(bytes: usize) -> bool {
    // SAFETY: as in `may_open`.
    let share = unsafe { INSIDE.get().as_ref() };
    share.is_none_or(|share| bytes <= share.heap_bytes)
}

/// V8 takes `len` bytes for machine code from `start`. Whether they are in the range for that of JavaScript.
pub(crate) fn code_opened(start: usize, len: usize) -> bool {
    // SAFETY: as in `may_open`.
    let share = unsafe { INSIDE.get().as_ref() };
    let program = share.map(|share| (&share.account.javascript, share.slot));
    let is_in_the_range = code::opened(program, start, len);
    // While V8 collects garbage it opens pages to move small functions there. That is not what it had no room for.
    if let Some(share) = share.filter(|share| is_in_the_range && !share.is_collecting.get()) {
        // The next piece has a time of its own, also in the same call of V8. See `time_to_wait` for a stopped program.
        share.needs_no_room_for_code();
        share.may_go_on();
    }
    is_in_the_range
}

/// See [`Share::enter`].
pub(crate) struct Inside(#[expect(dead_code, reason = "`INSIDE` points to it")] Rc<Share>);

impl Drop for Inside {
    fn drop(&mut self) {
        INSIDE.set(ptr::null());
        SLOT.set(None);
    }
}

/// Where the range starts. 0 until V8 has reserved it.
static START: AtomicUsize = AtomicUsize::new(0);

/// How many steps of it are open, by whom and for whatever, plus 2^32 times those that isolates which are being
/// made may still open. One number, so that what such an isolate opens goes from one to the other at once.
static STEPS: AtomicU64 = AtomicU64::new(0);

/// What the shares are charged of the steps that are open, in bytes. All together, and never more than the shares have.
static CHARGED: AtomicUsize = AtomicUsize::new(0);

/// What programs have at most and are not charged for, because it is more than their shares.
static BEYOND: AtomicUsize = AtomicUsize::new(0);

/// How often a program was charged for less than before: it is over or has collected garbage, and V8 has got pages of it.
/// If that comes while a run empties V8's store, it may be too late for that, and has to be done once more. Later the run sees
/// it by [`nobodys`] and [`BEYOND`].
static GIVEN_BACK: AtomicU64 = AtomicU64::new(0);

/// How often an isolate that is no run's has gone: see [`give_up`]. [`nobodys`] never shows that.
static GIVEN_UP: AtomicU64 = AtomicU64::new(0);

/// What is open, or promised to an isolate that is being made, and charged to no share. Mostly pages that V8 keeps when a program ends or has collected its
/// garbage, for whoever needs one next. For how long: [`kept_pages`].
///
/// A share can be charged for more than its program has, until its next count or for as long as it has large objects, see
/// [`addresses_of`]. That hides as much of the pages that V8 keeps, but nothing of what programs have [`BEYOND`] their shares.
fn nobodys() -> usize {
    let charged = CHARGED.load(Ordering::Acquire);
    let open = open_or_promised(STEPS.load(Ordering::Relaxed));
    // As `CHARGED`: whoever finds less here finds `GIVEN_BACK` too.
    open.saturating_sub(charged)
        .max(BEYOND.load(Ordering::Acquire))
}

/// Both together.
fn open_or_promised(steps: u64) -> usize {
    ((steps >> 32) + (steps & 0xffff_ffff)) as usize * PIECE
}

/// One bit for each step that is open, by whom and for whatever.
static OPEN: [AtomicU64; RANGE_BYTES / BLOCK] = [const { AtomicU64::new(0) }; RANGE_BYTES / BLOCK];

/// Counts the mappings of the range.
static SHAPE: Shape<{ mappings::WORDS }> = Shape::new();

/// As many steps as a `u64` has bits.
const BLOCK: usize = 64 * PIECE;

fn blocks_for_a_place(len: usize) -> usize {
    len.saturating_add(BLOCK).div_ceil(BLOCK)
}

/// Whether the range would [have a place](has_a_place) if no program had anything. V8 has something in the first block.
pub(crate) fn can_have_a_place(more: usize) -> bool {
    blocks_for_a_place(LARGEST_OBJECT.saturating_add(more)) < OPEN.len()
}

/// Whether the range has a place for the largest object there can be, and for `more` beside it.
///
/// Only then is there an isolate that no run waits for. So it has to go before a run needs the place it is in, and nobody
/// has to find out that one does: V8 does not always ask us before it gives up. Small objects of a program do not matter here. V8
/// takes the smallest place that is large enough, so they fill up the holes.
///
/// It says nothing of the object after that. While that isolate is there others are made beside it, and it leaves a hole when it
/// goes, as any run does. A place for all that the shares may still open would mean next to no such isolates, and programs that
/// give back what they have would still spoil it.
///
/// `more` can come from a state, and what that says need not be true.
pub(crate) fn has_a_place(more: usize) -> bool {
    has_a_place_for(LARGEST_OBJECT.saturating_add(more))
}

/// In whole blocks: it can be there and not be seen if it is hardly larger than `len`.
fn has_a_place_for(len: usize) -> bool {
    let needed = blocks_for_a_place(len);
    let mut free = 0;
    OPEN.iter().any(|block| {
        free = if block.load(Ordering::SeqCst) == 0 {
            free + 1
        } else {
            0
        };
        free == needed
    })
}

/// The bits of these steps, block by block. None if an object only grew inside of its last step.
fn bits(Range { start, end }: Range<usize>) -> impl Iterator<Item = (&'static AtomicU64, u64)> {
    let blocks = start / 64..end.div_ceil(64);
    blocks.filter(move |_| start < end).map(move |block| {
        let from = start.max(block * 64) - block * 64;
        let to = end.min((block + 1) * 64) - block * 64;
        (&OPEN[block], u64::MAX >> (64 - (to - from)) << from)
    })
}

/// These steps are open now. If that takes a place away, the isolate that no run waits for has to go. But not for what is
/// opened to make a place for it: whether there is one is seen after that.
fn mark_open(steps: Range<usize>) {
    let mut is_new = false;
    for (block, bits) in bits(steps) {
        // Of two threads that do this at the same time, the later one sees both.
        is_new |= block.fetch_or(bits, Ordering::SeqCst) == 0;
    }
    if is_new && !EMPTIES_AHEAD.get() && !has_a_place(0) {
        spare::let_go();
    }
}

/// For each step of the range 0, or a mark: whose it was when it was opened, and what we know of it.
///
/// That a large object is there we know of a piece longer than one step, and of one whose end V8 has given back because
/// the object was cut short: see [`mark`]. A step that was opened alone is a [`single`]: a large object, or a page for
/// small ones, unless V8 was collecting garbage: then it is a page. Such a page can have come to another program since. A large
/// object cannot: `--no-large-page-pool`.
static OWNERS: [AtomicU16; RANGE_BYTES / PIECE] =
    [const { AtomicU16::new(0) }; RANGE_BYTES / PIECE];

/// For each slot what its program has in the steps that are marked, see [`weight`].
static MARKED: [AtomicU64; SLOTS + 1] = [const { AtomicU64::new(0) }; SLOTS + 1];

/// For as many programs as there can be, see below. And as many as a `u64` has bits, for [`Heap::asked`].
pub(crate) const SLOTS: usize = 64;

/// For [`Pieces`].
const NO_PROGRAMS_SLOT: usize = SLOTS;

// Each program has a slot, and a mark fits into a byte.
const _: () = assert!(
    !cfg!(feature = "ptrcomp")
        || SHARED_HEAP_BYTES / (Limits::MIN_HEAP_BYTES + HEAP_CUSHION) <= SLOTS
);

/// A step of a large object. `bytes` of it are open, or more.
fn mark(slot: usize, bytes: usize) -> u16 {
    ((bytes / PAGE) as u16) << 8 | (slot as u16 + 1)
}

/// A step that was opened alone.
fn single(slot: usize) -> u16 {
    IS_SINGLE << 8 | (slot as u16 + 1)
}

/// In place of the pages. A step has 64 at most.
const IS_SINGLE: u16 = 0xff;

fn slot_of(mark: u16) -> Option<usize> {
    usize::from(mark & 0xff).checked_sub(1)
}

/// The units of [`MARKED`]: steps of large objects, and steps that were opened alone. 1 is a page in the former that we
/// know to be open. The range has 2^20 pages, and no program has all of them.
const LARGE: u64 = 1 << 20;
const SINGLE: u64 = 1 << 40;

/// What the step counts in [`MARKED`].
fn weight(mark: u16) -> u64 {
    match mark >> 8 {
        IS_SINGLE => SINGLE,
        pages => LARGE + u64::from(pages),
    }
}

/// For who opens or closes the step. Whatever mark is there goes: the system can have refused a piece here after we have counted it.
///
/// In one go: while V8 closes a step, another thread can [pass its mark on](pass_on) or [take it away](disown).
fn own(owner: &AtomicU16, mark: u16) {
    if let Some(slot) = slot_of(mark) {
        MARKED[slot].fetch_add(weight(mark), Ordering::Relaxed);
    }
    let before = owner.swap(mark, Ordering::Relaxed);
    if let Some(slot) = slot_of(before) {
        MARKED[slot].fetch_sub(weight(before), Ordering::Relaxed);
    }
}

/// The step is that of the program with this slot now, and that is on this thread. Nothing if `mark` is no longer there, as in
/// [`disown`].
fn pass_on(owner: &AtomicU16, mark: u16, slot: usize) {
    let new = mark & 0xff00 | (slot as u16 + 1);
    let passed = owner.compare_exchange(mark, new, Ordering::Relaxed, Ordering::Relaxed);
    if let (Ok(_), Some(from)) = (passed, slot_of(mark)) {
        // Whoever closes the step can have taken it off already. Only this thread reads that count, and not before this.
        MARKED[slot].fetch_add(weight(new), Ordering::Relaxed);
        MARKED[from].fetch_sub(weight(mark), Ordering::Relaxed);
    }
}

/// Whoever takes the mark away takes it off the count, so that happens once. Nothing if `mark` is no longer there:
/// another thread may have closed the piece, and a third opened one in its place.
fn disown(owner: &AtomicU16, mark: u16) {
    let Some(slot) = slot_of(mark) else {
        return;
    };
    let taken = owner.compare_exchange(mark, 0, Ordering::Relaxed, Ordering::Relaxed);
    if taken.is_ok() {
        MARKED[slot].fetch_sub(weight(mark), Ordering::Relaxed);
    }
}

/// Whether so many bytes are free in one piece, to the step. [`has_a_place`] is for each time that V8 opens something: it reads less, and
/// can say no to a piece that is up to two blocks larger than it asks for.
fn has_a_piece(len: usize) -> bool {
    let needed = len.div_ceil(PIECE) as u32;
    let mut free = 0;
    OPEN[READ_ONLY / BLOCK..].iter().any(|block| {
        let open = block.load(Ordering::SeqCst);
        let mut at = 0;
        while at < 64 {
            let more = (open >> at).trailing_zeros().min(64 - at);
            free += more;
            at += more;
            if free >= needed {
                return true;
            }
            if at < 64 {
                free = 0;
                at += (open >> at).trailing_ones();
            }
        }
        false
    })
}

/// V8 has reserved `len` addresses for no program.
pub(crate) fn reserved(start: usize, len: usize) {
    // The first of this size. V8 reserves it when it starts, and never gives it back.
    if cfg!(feature = "ptrcomp") && start != 0 && len == RANGE_BYTES {
        let _ = START.compare_exchange(0, start, Ordering::Relaxed, Ordering::Relaxed);
    }
}

/// Whether we know where the range is, or there is none.
pub(crate) fn is_known() -> bool {
    !cfg!(feature = "ptrcomp") || START.load(Ordering::Relaxed) != 0
}

/// What all shares have, and what is nobody's. For tests.
#[doc(hidden)]
pub fn heap_sums() -> (usize, usize) {
    let heap = lock();
    (heap.taken, nobodys())
}

/// The slot of the program on this thread.
pub(crate) fn slot() -> Option<usize> {
    SLOT.get()
}

/// By slot, how many mappings of the range go with each program, as far as we know which steps are its own: not of pages that V8 has opened while it
/// collected garbage. Reads the whole table, so it is for the watchdog when they are short.
pub(crate) fn mappings_of_programs() -> [usize; SLOTS] {
    let mut of = [0; SLOTS];
    for (step, owner) in OWNERS.iter().enumerate() {
        let slot = slot_of(owner.load(Ordering::Relaxed));
        if let Some(of) = slot.and_then(|slot| of.get_mut(slot)) {
            *of += SHAPE.goes_with(step);
        }
    }
    of
}

/// Where the range starts and how much of it is open. For tests.
#[doc(hidden)]
pub fn heap_range() -> (usize, usize) {
    let open = STEPS.load(Ordering::Relaxed) & 0xffff_ffff;
    (START.load(Ordering::Relaxed), open as usize * PIECE)
}

/// Whether so many bytes of it are free in one piece. For tests.
#[doc(hidden)]
pub fn heap_has_a_piece(len: usize) -> bool {
    has_a_piece(len)
}

/// The steps of the range that these addresses begin in.
fn steps(start: usize, len: usize) -> Option<Range<usize>> {
    let range = START.load(Ordering::Relaxed);
    let from = start
        .checked_sub(range)
        .filter(|from| range != 0 && *from < RANGE_BYTES)?;
    let steps = from.div_ceil(PIECE)..(from + len).div_ceil(PIECE);
    (steps.end <= OWNERS.len()).then_some(steps)
}

/// V8 is about to open `len` bytes from `start`. Whether it may, or `None` if they are not in the range.
///
/// If the system then refuses them, they stay counted. We would refuse too much then, never too
/// little.
///
/// V8 also asks here to make a large object longer in place. After a refusal it does not collect garbage
/// but at once asks for a new piece of the new length, which puts [`Refusal`] right.
pub(crate) fn may_open(start: usize, len: usize) -> Option<bool> {
    let steps = steps(start, len)?;
    #[cfg(all(test, feature = "ptrcomp"))]
    if !tests::has_room(steps.len()) {
        return Some(false);
    }
    let from = start - START.load(Ordering::Relaxed);
    let owners = &OWNERS[steps.clone()];
    // SAFETY: `Inside` keeps the share alive while the pointer is set, and only this thread sets it.
    let program = unsafe { INSIDE.get().as_ref() };
    if let Some(share) = program.filter(|share| share.is_running()) {
        if !share.may_open(owners.len() * PIECE) {
            return Some(false);
        }
    } else {
        let count = owners.len() as u64;
        let promised = PROMISED.get().min(count);
        PROMISED.set(PROMISED.get() - promised);
        // More than what is taken off is there: this thread has promised it.
        STEPS.fetch_add(count.wrapping_sub(promised << 32), Ordering::Relaxed);
    }
    mark_open(steps.clone());
    SHAPE.opens(from, from + len);
    let slot = if let Some(share) = program {
        share.marks_steps(steps);
        Some(share.slot)
    } else if let Some((from, to)) = AHEAD.get() {
        AHEAD.set(Some((from.min(steps.start), to.max(steps.end))));
        Some(NO_PROGRAMS_SLOT)
    } else {
        None
    };
    match (slot, owners) {
        // V8 makes no large object while it collects garbage, so this is a page.
        (Some(_), [owner]) if program.is_some_and(|share| share.is_collecting.get()) => {
            own(owner, 0)
        }
        (Some(slot), [owner]) => own(owner, single(slot)),
        (Some(slot), [full @ .., last]) => {
            for owner in full {
                own(owner, mark(slot, PIECE));
            }
            // V8 has rounded `len` up to whole steps, so this one may hold next to nothing.
            own(last, mark(slot, 0));
        }
        _ => {}
    }
    Some(true)
}

/// V8 is about to close them, on any thread. Whether they are in the range.
///
/// If they start inside of a step, that one stays open. V8 cuts off the end of a large object like this when the
/// object was cut short.
pub(crate) fn close(start: usize, len: usize) -> bool {
    let Some(closed) = steps(start, len) else {
        return false;
    };
    let count = closed.len() as u64;
    let from = start - START.load(Ordering::Relaxed);
    SHAPE.closes(from, from + len);
    for (block, bits) in bits(closed.clone()) {
        block.fetch_and(!bits, Ordering::SeqCst);
    }
    for owner in &OWNERS[closed] {
        own(owner, 0);
    }
    let left = start % PIECE;
    // SAFETY: as in `may_open`.
    if let Some(share) = unsafe { INSIDE.get().as_ref() }.filter(|_| left != 0)
        && let Some(cut) = steps(start - left, PIECE)
    {
        own(&OWNERS[cut.start], mark(share.slot, left));
    }
    less_is_open(count);
    true
}

/// Takes `count` off [`STEPS`], and wakes the runs that wait if it is enough for one.
fn less_is_open(count: u64) {
    // In this order, see `is_short_until_closed`.
    STEPS.fetch_sub(count, Ordering::SeqCst);
    let enough = ENOUGH_BELOW.load(Ordering::SeqCst);
    if enough != 0 && nobodys() < enough {
        // Whoever still waits after that says so again.
        ENOUGH_BELOW.store(0, Ordering::SeqCst);
        wake();
    }
}

/// Counts `len` more as open unless less than [`SPARE`] would be left then.
fn open_for_program(len: usize) -> bool {
    let steps = (len / PIECE) as u64;
    let more = |before| (open_or_promised(before) + len <= ROOM).then_some(before + steps);
    (STEPS.try_update(Ordering::Relaxed, Ordering::Relaxed, more)).is_ok()
}

thread_local! {
    // As `INSIDE`.
    /// The steps that the isolate which is being made on this thread may still open.
    static PROMISED: Cell<u64> = const { Cell::new(0) };

    /// Whether an [`InPlace`] is this thread's.
    static HAS_THE_TURN: Cell<bool> = const { Cell::new(false) };
    /// This thread is in [`empty_the_store_ahead_for`].
    static EMPTIES_AHEAD: Cell<bool> = const { Cell::new(false) };
}

/// For an isolate whose state takes so many addresses.
fn steps_for_isolate(state: usize) -> u64 {
    (NEW_ISOLATE + state).div_ceil(PIECE) as u64
}

/// Whether an isolate with this state that no run waits for takes so much that it goes for a program which has the [turn](to_stop).
pub(crate) fn is_large_ahead(state: Held) -> bool {
    steps_for_isolate(state.addresses) as usize * PIECE > SMALL_AHEAD
}

/// Whether every run that can be accepted has room beside so much that is nobody's.
fn fits_beside_all_runs(nobodys: usize) -> bool {
    !cfg!(feature = "ptrcomp") || nobodys <= ROOM - SHARED_HEAP_BYTES
}

/// The most addresses of a state that an isolate is made ahead for: with them [`Room::ahead_for_a_state`] finds room in a
/// process that has nothing else. [`READ_ONLY`] is more than what V8 has open there for itself, which is nobody's too.
///
/// The service has the same bound, for its warning: `MOST_KEPT_READY_MIB` in packages/isotape/src/environment.ts.
const MOST_AHEAD: usize = 360 * MIB;

const _: () = assert!(
    !cfg!(feature = "ptrcomp") || MOST_AHEAD + NEW_ISOLATE + READ_ONLY == ROOM - SHARED_HEAP_BYTES
);

/// Whether an isolate with this state can ever be made ahead.
pub(crate) fn can_be_ahead(state: Held) -> bool {
    !cfg!(feature = "ptrcomp") || state.addresses <= MOST_AHEAD
}

/// One run after another makes room for its isolate, so that none begins while another still has V8 close pages. A thread that
/// is lost keeps it.
pub(crate) struct Turn(());

impl Turn {
    /// `None` if it does not come any more, or if `is_cancelled` says so; see [`wake`].
    pub(crate) fn wait(is_cancelled: impl Fn() -> bool) -> Option<Self> {
        let mut heap = lock();
        loop {
            if heap.leaving == Leaving::Said || is_cancelled() {
                return None;
            }
            if heap.leaving == Leaving::No && !heap.is_making_room {
                heap.is_making_room = true;
                return Some(Self(()));
            }
            heap = CHANGED.wait(heap).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        lock().is_making_room = false;
        CHANGED.notify_all();
    }
}

/// Room in the range for the isolate that is being made on this thread. If V8 finds none, the process has to end.
pub(crate) struct Room(());

impl Room {
    /// For the isolate of `share`, which is charged for it from now on. `None` as for [`Turn::wait`].
    pub(crate) fn make(share: &Share, is_cancelled: impl Fn() -> bool) -> Option<Self> {
        // Programs keep off the whole of `SPARE`, isolates off half of it.
        let is_short =
            |steps| cfg!(feature = "ptrcomp") && open_or_promised(steps) > RANGE_BYTES - SPARE / 2;
        let steps = share.steps_at_first();
        let promise = steps << 32;
        if is_short(STEPS.fetch_add(promise, Ordering::Relaxed) + promise) {
            // Not while it waits for its turn: `empty_the_store` would take it for an isolate that is being made, and
            // find no room for its own.
            STEPS.fetch_sub(promise, Ordering::Relaxed);
            let _turn = Turn::wait(&is_cancelled)?;
            if is_short(STEPS.load(Ordering::Relaxed) + promise) {
                empty_the_store_for(For::ARunToBegin);
                if is_leaving() {
                    wait_until_it_is_said(is_cancelled);
                    return None;
                }
            }
            STEPS.fetch_add(promise, Ordering::Relaxed);
        }
        share.has_isolate();
        // Only now: what `empty_the_store` opens is not for this isolate.
        PROMISED.set(steps);
        Some(Self(()))
    }

    /// For an isolate that no run waits for: it is nobody's. `None` if less than `beside` would be left with it, if
    /// the process is about to end, or if it is large and a program has the [turn](to_stop) to take what is nobody's, or waits for it.
    pub(crate) fn ahead(beside: usize) -> Option<Self> {
        Self::ahead_if(steps_for_isolate(0), beside, |_| true)
    }

    /// The same with a state, for [`spare`]. Loading it cannot be broken off, so it is begun only if every run that can still
    /// be accepted fits beside it: those have [`SHARED_HEAP_BYTES`] together.
    pub(crate) fn ahead_for_a_state(state: Held) -> Option<Self> {
        let steps = steps_for_isolate(state.addresses);
        Self::ahead_if(steps, ENOUGH_FOR_A_SPARE, fits_beside_all_runs)
    }

    /// `may_be`: whether so much may be nobody's with it.
    fn ahead_if(steps: u64, beside: usize, may_be: impl FnOnce(usize) -> bool) -> Option<Self> {
        let needs = steps as usize * PIECE;
        // Whoever gets the turn has a large one go after that, see `spare`. So it finds this one, or we find the turn.
        if needs > SMALL_AHEAD && to_stop::is_taken() {
            return None;
        }
        let heap = lock();
        if heap.leaving != Leaving::No
            || heap.is_short(heap.awaited + needs + beside)
            || !may_be(nobodys() + needs)
        {
            return None;
        }
        // Under the lock, where the shares grow: whoever asks next for more than it has finds this taken.
        STEPS.fetch_add(steps << 32, Ordering::Relaxed);
        drop(heap);
        PROMISED.set(steps);
        Some(Self(()))
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        less_is_open(PROMISED.replace(0) << 32);
    }
}

/// Less is to be nobody's, so that `more` fits beside it.
fn make_room(more: usize, whom: For) {
    empty_the_store_for(whom);
    let heap = lock();
    let is_needed = heap.is_short(more) && whom.may_go_into_v8(&heap);
    drop(heap);
    if is_needed {
        ask_all(Question::Count);
    }
}

/// Who needs the room.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum For {
    /// It may go on until the process ends.
    AProgram,
    /// It cannot begin any more once the process is leaving, and another process can take it. So it must not go into V8 then:
    /// it could wait there for a lock of a lost thread, or be lost too.
    ARunToBegin,
    /// An isolate made ahead. The same goes for it: no run would get it any more.
    NoRun,
}

impl For {
    fn may_go_into_v8(self, heap: &Heap) -> bool {
        self == Self::AProgram || heap.leaving == Leaving::No
    }
}

/// Finds out about what is nobody's although a program has it: V8 gave it pages that it had kept, or it came with more
/// than its state says.
fn ask_all(question: Question) {
    for slot in 0..SLOTS {
        let mut heap = lock();
        let program = heap.program(slot);
        let is_asked = heap.asked[question as usize] >> slot & 1 == 1;
        if program.is_some() {
            heap.asked[question as usize] |= 1 << slot;
        }
        drop(heap);
        if let Some(program) = program.filter(|_| !is_asked) {
            interrupt(&program, question.callback(), ptr::null_mut());
        }
    }
}

/// V8 calls `callback` between two steps of `program`. It takes memory for that under locks of the program that the watchdog
/// needs too, so whoever asks must not be lost there.
pub(crate) fn interrupt(
    program: &v8::IsolateHandle,
    callback: unsafe extern "C" fn(v8::UnsafeRawIsolatePtr, *mut c_void),
    data: *mut c_void,
) {
    malloc::uncounted(|| program.request_interrupt(callback, data));
}

/// What V8 has a program do for [`ask_all`].
#[derive(Clone, Copy)]
enum Question {
    /// [`count_now`]
    Count,
    /// [`look`]
    Look,
}

impl Question {
    fn callback(self) -> unsafe extern "C" fn(v8::UnsafeRawIsolatePtr, *mut c_void) {
        match self {
            Self::Count => count_now,
            Self::Look => look,
        }
    }

    /// The program on this thread is about to. Whoever asks from now on may mean something newer.
    fn is_answered(self) {
        // SAFETY: as in `may_open`.
        if let Some(share) = unsafe { INSIDE.get().as_ref() } {
            lock().asked[self as usize] &= !(1 << share.slot);
        }
    }
}

/// V8 calls this between two steps of a program. One that is inside a long call of V8's own code is not counted
/// before that is over, or has collected garbage.
unsafe extern "C" fn count_now(isolate: v8::UnsafeRawIsolatePtr, _: *mut c_void) {
    // SAFETY: V8 passes the isolate that calls, on its own thread, and lets it be asked for its figures here.
    let mut isolate = unsafe { v8::Isolate::from_raw_isolate_ptr(isolate) };
    Question::Count.is_answered();
    count(&mut isolate, false);
}

/// The same, but it may have more than its share as long as that leaves the others enough.
unsafe extern "C" fn look(isolate: v8::UnsafeRawIsolatePtr, _: *mut c_void) {
    // SAFETY: as in `count_now`.
    let mut isolate = unsafe { v8::Isolate::from_raw_isolate_ptr(isolate) };
    Question::Look.is_answered();
    count(&mut isolate, true);
}

/// The program on this thread is about to sleep. Nobody can ask it then what it has, and V8 may have given it pages that
/// it had kept: we do not see that.
pub(crate) fn sleeps(isolate: &mut v8::Isolate) {
    if cfg!(feature = "ptrcomp") {
        count(isolate, true);
    }
}

/// Between two steps of the program on this thread.
pub(crate) fn count(isolate: &mut v8::Isolate, only_looks: bool) {
    // SAFETY: as in `may_open`.
    let share = unsafe { INSIDE.get().as_ref() };
    if share.is_some_and(|share| !share.recount(isolate, only_looks)) {
        // Some of it may be garbage. If not, the program is stopped after that.
        isolate.low_memory_notification();
    }
}

/// One thread after another empties V8's store. Or one could leave its pages after another has emptied it, and that one would
/// not hear of it.
///
/// A thread that is lost there keeps it. The programs beside it may go on until the process ends, and come here inside of V8,
/// where nobody can stop them. So nobody waits any more then.
///
/// Programs wait here that make a module. So whoever has the turn never waits for those: see [`Ahead`].
struct Emptying {
    _ahead: Ahead,
}

impl Emptying {
    fn begin() -> Self {
        let _ahead = Ahead::wait();
        let mut heap = lock();
        while heap.is_emptying && !heap.has_lost_a_thread {
            #[cfg(all(test, feature = "ptrcomp"))]
            tests::WAIT_TO_EMPTY.fetch_add(1, Ordering::Relaxed);
            heap = EMPTIED.wait(heap).unwrap_or_else(PoisonError::into_inner);
        }
        heap.is_emptying = true;
        Self { _ahead }
    }
}

impl Drop for Emptying {
    fn drop(&mut self) {
        lock().is_emptying = false;
        EMPTIED.notify_all();
    }
}

/// One program after another has all its garbage collected [inside of a call](After::CollectAllNow). Many can come to that at once,
/// and what V8 opens for [all of them](MOVES) together would leave the programs beside them too little. Only programs past their shares wait here,
/// for one collection of each that goes before. No order is promised. That is on its own time.
///
/// Once a thread is [lost for good](leave_with_a_lost_thread) nobody gets a turn in place of its own thread any more. The others still do: most
/// of what they have may be garbage. All that wait hear of the loss at once, so without turns they would take the room of the programs beside them just then.
///
/// Whoever is stopped has no more time to end for that. If it is over, the watchdog gives up the program, but its thread may still come back. So it keeps
/// its place here, and what it has can be free again before the process ends.
///
/// Programs wait here that make a module. So whoever has the turn never waits for those: see [`Ahead`].
pub(crate) struct InPlace {
    _ahead: Ahead,
}

impl InPlace {
    /// `None` if there will be none for it.
    pub(crate) fn begin(in_place_of_its_thread: bool) -> Option<Self> {
        let _ahead = Ahead::wait();
        let mut heap = lock();
        let is_in_vain = |heap: &Heap| in_place_of_its_thread && heap.has_lost_a_thread;
        while heap.is_collecting_in_place && !is_in_vain(&heap) {
            #[cfg(all(test, feature = "ptrcomp"))]
            tests::WAIT_TO_COLLECT.fetch_add(1, Ordering::Relaxed);
            heap = COLLECTED.wait(heap).unwrap_or_else(PoisonError::into_inner);
        }
        if is_in_vain(&heap) {
            return None;
        }
        heap.is_collecting_in_place = true;
        HAS_THE_TURN.set(true);
        Some(Self { _ahead })
    }
}

/// V8 cannot go on with this thread. It opens nothing any more, so the next one may have its [turn](InPlace), once
/// [others hear of it](leave_with_a_lost_thread). Runs in a signal handler or inside `malloc`, so it takes no lock and allocates nothing.
pub(crate) fn this_thread_is_lost() {
    if HAS_THE_TURN.take() {
        THE_TURN_IS_LOST.store(true, Ordering::Release);
    }
    // What it has stays, and whoever is next finds out at once whether there is room beside that.
    if let Some(slot) = SLOT.get() {
        to_stop::is_lost(slot);
    }
}

impl Drop for InPlace {
    fn drop(&mut self) {
        let mut heap = lock();
        HAS_THE_TURN.set(false);
        heap.is_collecting_in_place = false;
        drop(heap);
        COLLECTED.notify_one();
    }
}

/// The shares fit into the range, so if it is short of room, V8 keeps pages of programs that have ended.
/// It lets go of them when an isolate hears that memory is short, and no other isolate is at hand.
///
/// V8 keeps some pages of that isolate too. It does not go through [`give_up`]: runs that wait would have each other empty
/// the store for ever.
///
/// Not if the isolate for that may find no room itself: this thread would be lost, and the process would have to end. What the
/// caller needs is not there then.
/// It is not promised here, unlike with [`Room`]: programs that keep to their share would be refused for it.
pub(crate) fn empty_the_store() {
    empty_the_store_for(For::AProgram);
}

/// Whether there was room for that.
fn empty_the_store_for(whom: For) -> bool {
    // The first to go. That needs no room.
    spare::let_go();
    empty_the_store_beside_the_spare(whom)
}

/// For an isolate with this state that no run waits for, on the thread that makes it. The run that has just ended had the same
/// state, and V8 keeps its pages for a while: two that are large do not fit there. Whether it was done: not if programs have the
/// room, or too much [`BEYOND`] their shares, or if it is large and one has the [turn](to_stop) to take it, and not if V8 keeps next to nothing, for then
/// nothing comes of it.
pub(crate) fn empty_the_store_ahead_for(state: Held) -> bool {
    let isolate = steps_for_isolate(state.addresses) as usize * PIECE;
    let is_in_the_way = isolate > SMALL_AHEAD && to_stop::is_taken();
    let could_fit = !is_in_the_way && {
        let heap = lock();
        let shares = heap.taken + heap.awaited;
        heap.leaving == Leaving::No
            && shares + isolate + ENOUGH_FOR_A_SPARE <= ROOM
            && fits_beside_all_runs(BEYOND.load(Ordering::Acquire) + isolate)
            && nobodys() > READ_ONLY
    };
    if could_fit {
        EMPTIES_AHEAD.set(true);
        empty_the_store_beside_the_spare(For::NoRun);
        EMPTIES_AHEAD.set(false);
    }
    could_fit
}

/// For the [bound](crate::bound_process) of the process, which grows by what the isolate that no run waits for has loaded: so that
/// one can stay. Whether there was room for that.
pub(crate) fn empty_the_store_for_the_bound() -> bool {
    empty_the_store_beside_the_spare(For::AProgram)
}

/// Whether there was room for that.
fn empty_the_store_beside_the_spare(whom: For) -> bool {
    // What this isolate opens is not for the program on this thread, and must not be refused.
    let program = INSIDE.replace(ptr::null());
    // Nor does it get what is promised to the isolate that is being made here.
    let promised = PROMISED.replace(0);
    let mut has_room = false;
    malloc::reach_far_ahead();
    malloc::uncounted(|| {
        let _turn = Emptying::begin();
        // Only now: a thread can be lost while this one waits for its turn.
        if !whom.may_go_into_v8(&lock()) {
            return;
        }
        let open = open_or_promised(STEPS.load(Ordering::Relaxed));
        has_room = open + NEW_ISOLATE <= RANGE_BYTES - READ_ONLY;
        if has_room {
            counts::isolate(v8::CreateParams::default())
                .memory_pressure_notification(v8::MemoryPressureLevel::Critical);
        }
    });
    PROMISED.set(promised);
    INSIDE.set(program);
    #[cfg(all(test, feature = "ptrcomp"))]
    tests::the_store_is_empty();
    has_room
}

/// For more of what the [turn](to_stop) gives. That is not worth standing still for the modules of others: whoever has it can have little time to stop.
/// Whether it was done.
fn empty_the_store_in_a_turn() -> bool {
    Ahead::without_a_wait().is_some_and(|_ahead| empty_the_store_beside_the_spare(For::AProgram))
}

/// Returns when the isolate that no run waits for is gone, if it has to go, and what V8 kept of it too: with a state that can be
/// some hundred MiB, all in the way of a large object. `false` if it may never go, see [`Wait::InVain`].
pub(crate) fn wait_until_the_spare_is_gone(whom: For) -> bool {
    let wait = wait_until_it_is_gone();
    if wait == Wait::Over {
        empty_the_store_beside_the_spare(whom);
    }
    wait != Wait::InVain
}

/// The same for a program that is refused or stopped if this is not enough. That must not be for what the isolate that no run
/// waits for still holds, so that one is gone before. What it leaves goes with the rest. For the exception see
/// [`Wait::InVain`]. Whether there was room for that.
fn empty_the_store_and_wait() -> bool {
    spare::let_go();
    wait_until_it_is_gone();
    empty_the_store_for(For::AProgram)
}

/// That can take much longer than others wait for room for machine code. So the program does not keep them from that meanwhile.
fn wait_until_it_is_gone() -> Wait {
    // SAFETY: as in `may_open`.
    if let Some(share) = unsafe { INSIDE.get().as_ref() } {
        code::has_taken(share.slot);
    }
    spare::wait_until_it_is_gone()
}

#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::run::tests::is_alone;

    /// So many steps of the range V8 gets, and then nothing more, as when it is full of holes that are too small.
    pub(crate) static STEPS_LEFT: AtomicUsize = AtomicUsize::new(NO_END);
    pub(crate) const NO_END: usize = usize::MAX;

    pub(super) fn has_room(steps: usize) -> bool {
        let less = |room| match room {
            NO_END => Some(NO_END),
            _ => usize::checked_sub(room, steps),
        };
        (STEPS_LEFT.try_update(Ordering::Relaxed, Ordering::Relaxed, less)).is_ok()
    }

    /// So much more is nobody's.
    pub(crate) fn pretend_open(bytes: usize) {
        STEPS.fetch_add((bytes / PIECE) as u64, Ordering::Relaxed);
    }

    /// So much more is open, and programs that run are charged for it.
    pub(crate) fn pretend_charged(bytes: usize) {
        CHARGED.fetch_add(bytes, Ordering::Relaxed);
        pretend_open(bytes);
    }

    thread_local! {
        /// What happens on this thread when it has emptied V8's store the next time.
        static THEN: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
        /// What happens elsewhere when this thread has read a mark the next time and is about to change it.
        static MEANWHILE: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
    }

    pub(super) fn a_mark_was_read() {
        if let Some(meanwhile) = MEANWHILE.take() {
            meanwhile();
        }
    }

    pub(super) fn the_store_is_empty() {
        if let Some(then) = THEN.take() {
            then();
        }
    }

    pub(crate) fn given_up() -> u64 {
        GIVEN_UP.load(Ordering::Relaxed)
    }

    /// As if V8 kept some of a program that has ended, until this goes.
    pub(crate) fn keep_pages() -> impl Drop {
        struct Kept;
        impl Drop for Kept {
            fn drop(&mut self) {
                STEPS.fetch_sub(KEPT, Ordering::Relaxed);
            }
        }
        const KEPT: u64 = (2 * READ_ONLY / PIECE) as u64;
        STEPS.fetch_add(KEPT, Ordering::Relaxed);
        Kept
    }

    pub(crate) fn when_the_store_is_empty(then: impl FnOnce() + 'static) {
        THEN.set(Some(Box::new(then)));
    }

    /// As if pages lay so that no place is left for what the [turn](to_stop) gives.
    fn leaves_no_place() {
        for at in (0..OWNERS.len()).step_by(TO_STOP_ALONE / PIECE) {
            mark_open(at..at + 1);
        }
    }

    /// V8 asks for it a last time after this.
    pub(crate) fn finds_no_place_for(program: &Share, len: usize) {
        leaves_no_place();
        assert!(!program.may_open(len));
        assert!(program.is_last_try());
    }

    /// The share of a run that does not count as accepted any more.
    pub(crate) fn share(heap_bytes: usize, held: Held) -> Rc<Share> {
        let claim = Claim::new(heap_bytes, held).unwrap();
        claim.take(&Arc::default(), || false, || ()).unwrap()
    }

    /// The same for one whose end was not said yet.
    fn running(heap_bytes: usize) -> (Claim, Rc<Share>) {
        START.store(RANGE_BYTES, Ordering::Relaxed);
        let claim = Claim::new(heap_bytes, Held::default()).unwrap();
        let share = claim.take(&Arc::default(), || false, || ()).unwrap();
        (claim, share)
    }

    /// Whether the run begins, or why not. What it had is free again.
    fn begins(claim: &Claim) -> Result<(), Refused> {
        claim.take(&Arc::default(), || false, || ()).map(drop)
    }

    /// A program in a range that is made up. V8 is not there, and nothing is really opened.
    fn program() -> Rc<Share> {
        START.store(RANGE_BYTES, Ordering::Relaxed);
        share(64 * MIB, Held::default())
    }

    #[test]
    fn the_store_is_not_emptied_if_the_isolate_for_that_may_find_no_room() {
        if !is_alone(
            "heap::tests::the_store_is_not_emptied_if_the_isolate_for_that_may_find_no_room",
        ) {
            return;
        }
        for (left, isolates) in [(NEW_ISOLATE - PIECE, 0), (NEW_ISOLATE, 1)] {
            STEPS.store(
                ((RANGE_BYTES - READ_ONLY - left) / PIECE) as u64,
                Ordering::Relaxed,
            );
            let before = counts::counts().isolates;
            empty_the_store();
            assert_eq!(counts::counts().isolates - before, isolates, "{left}");
        }
    }

    /// Or each run from a large state would cost an isolate for nothing, for as long as programs have the room.
    #[test]
    fn the_store_is_emptied_ahead_only_if_the_state_could_fit_then() {
        if !is_alone("heap::tests::the_store_is_emptied_ahead_only_if_the_state_could_fit_then") {
            return;
        }
        let state = Held {
            bytes: 0,
            addresses: MOST_AHEAD,
        };
        let empties = || {
            let before = counts::counts().isolates;
            let says = empty_the_store_ahead_for(state);
            (says, counts::counts().isolates - before)
        };
        let keeps = |bytes: usize| STEPS.store((bytes / PIECE) as u64, Ordering::Relaxed);
        keeps(READ_ONLY);
        assert_eq!(empties(), (false, 0));
        keeps(READ_ONLY + PIECE);
        assert_eq!(empties(), (true, 1));
        keeps(100 * MIB);
        let left = steps_for_isolate(MOST_AHEAD) as usize * PIECE + ENOUGH_FOR_A_SPARE;
        lock().taken = ROOM - left;
        assert_eq!(empties(), (true, 1));
        lock().taken += PIECE;
        assert_eq!(empties(), (false, 0));
        lock().taken = 0;
        BEYOND.store(READ_ONLY, Ordering::Relaxed);
        assert_eq!(empties(), (true, 1));
        BEYOND.store(READ_ONLY + PIECE, Ordering::Relaxed);
        assert_eq!(empties(), (false, 0));
        BEYOND.store(0, Ordering::Relaxed);
        to_stop::tests::has_the_turn_for_long(SLOTS - 1);
        assert_eq!(empties(), (false, 0));
    }

    /// It could wait there for a lock of that thread, and nobody will need its isolate.
    #[test]
    fn who_makes_an_isolate_ahead_stays_out_of_v8_once_a_thread_is_lost() {
        if !is_alone(
            "heap::tests::who_makes_an_isolate_ahead_stays_out_of_v8_once_a_thread_is_lost",
        ) {
            return;
        }
        pretend_open(100 * MIB);
        // A lost thread keeps it.
        std::mem::forget(Emptying::begin());
        let before = counts::counts().isolates;
        let makes = thread::spawn(|| empty_the_store_ahead_for(Held::default()));
        while WAIT_TO_EMPTY.load(Ordering::Relaxed) == 0 {
            assert!(!makes.is_finished(), "it did not need that");
            thread::yield_now();
        }
        leave_with_a_lost_thread(|| ());
        makes.join().unwrap();
        assert_eq!(counts::counts().isolates, before);
    }

    /// The room for that isolate is what it is emptied for.
    #[test]
    fn the_store_is_emptied_for_an_isolate_that_is_not_there_yet() {
        if !is_alone("heap::tests::the_store_is_emptied_for_an_isolate_that_is_not_there_yet") {
            return;
        }
        let program = program();
        program.known_addresses.set(500 * MIB);
        STEPS.store(((ROOM - 100 * MIB) / PIECE) as u64, Ordering::Relaxed);
        let before = counts::counts().isolates;
        let _room = Room::make(&program, || false);
        assert_eq!(counts::counts().isolates - before, 1);
        let all = open_or_promised(STEPS.load(Ordering::Relaxed));
        assert_eq!(all, ROOM + 400 * MIB + NEW_ISOLATE, "and it is promised");
    }

    #[test]
    fn what_is_promised_to_an_isolate_is_not_for_the_one_that_empties_the_store() {
        if !is_alone(
            "heap::tests::what_is_promised_to_an_isolate_is_not_for_the_one_that_empties_the_store",
        ) {
            return;
        }
        let program = share(64 * MIB, Held::default());
        let _room = Room::make(&program, || false);
        let promised = PROMISED.get();
        assert_ne!(promised, 0);
        assert!(empty_the_store_beside_the_spare(For::AProgram));
        assert_eq!(PROMISED.get(), promised);
    }

    /// Until then it is charged for less than its state has opened, and the rest counts as nobody's.
    #[test]
    fn whoever_waits_hears_when_a_program_begins() {
        if !is_alone("heap::tests::whoever_waits_hears_when_a_program_begins") {
            return;
        }
        let program = share(256 * MIB, Held::default());
        let _inside = program.enter();
        let mut isolate = counts::isolate(v8::CreateParams::default());
        v8::scope!(let scope, &mut isolate);
        let context = counts::context(scope);
        let scope = &mut v8::ContextScope::new(scope, context);
        fill(scope);
        let before = nobodys();
        let _claim = accepted(100 * MIB);
        let (says, sleeps) = mpsc::channel();
        let waits = thread::spawn(move || {
            let heap = lock();
            says.send(()).unwrap();
            // Only so that a wait that nobody ends is seen. Else it is over at once.
            let (_heap, woken) = CHANGED
                .wait_timeout(heap, Duration::from_secs(60))
                .unwrap_or_else(PoisonError::into_inner);
            !woken.timed_out()
        });
        sleeps.recv().unwrap();
        program.run(scope);
        assert!(nobodys() + 50 * MIB < before, "{} of {before}", nobodys());
        assert!(waits.join().unwrap());
    }

    #[test]
    fn a_piece_that_stays_when_its_program_ends_is_nobodys() {
        if !is_alone("heap::tests::a_piece_that_stays_when_its_program_ends_is_nobodys") {
            return;
        }
        let first = program();
        let inside = first.enter();
        assert_eq!(may_open(RANGE_BYTES, 4 * PIECE), Some(true));
        let slot = first.slot;
        assert_ne!(MARKED[slot].load(Ordering::Relaxed), 0);
        drop((inside, first));
        let second = program();
        assert_eq!(second.slot, slot);
        assert_eq!(MARKED[slot].load(Ordering::Relaxed), 0);
        assert!(close(RANGE_BYTES, 4 * PIECE));
        assert_eq!(MARKED[slot].load(Ordering::Relaxed), 0);
        assert_eq!(STEPS.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_program_leaves_room_for_an_isolate_that_begins() {
        if !is_alone("heap::tests::a_program_leaves_room_for_an_isolate_that_begins") {
            return;
        }
        STEPS.store(
            (((RANGE_BYTES - SPARE) / PIECE - 1) as u64) << 32,
            Ordering::Relaxed,
        );
        assert!(open_for_program(PIECE));
        assert!(!open_for_program(PIECE));
        assert_eq!(heap_range().1, PIECE);
    }

    #[test]
    fn a_run_that_makes_no_room_leaves_the_counts_as_they_were() {
        if !is_alone("heap::tests::a_run_that_makes_no_room_leaves_the_counts_as_they_were") {
            return;
        }
        let program = program();
        pretend_charged(4050 * MIB);
        let counts = || {
            (
                STEPS.load(Ordering::Relaxed),
                CHARGED.load(Ordering::Relaxed),
            )
        };
        let before = counts();
        let turn = Turn::wait(|| false).unwrap();
        assert!(Room::make(&program, || true).is_none(), "cancelled");
        assert_eq!(counts(), before);
        drop(turn);
        assert!(Room::make(&program, || true).is_none(), "the turn is free");
        leave(|| ());
        assert!(Room::make(&program, || false).is_none(), "leaving");
        assert_eq!(counts(), before);
    }

    #[test]
    fn what_a_new_isolate_has_opened_counts_once() {
        if !is_alone("heap::tests::what_a_new_isolate_has_opened_counts_once") {
            return;
        }
        let program = program();
        let _inside = program.enter();
        program.known_addresses.set(100 * PIECE);
        let room = Room::make(&program, || false);
        let all = open_or_promised(STEPS.load(Ordering::Relaxed));
        assert_eq!(all, NEW_ISOLATE + 100 * PIECE);
        assert_eq!(may_open(RANGE_BYTES, 60 * PIECE), Some(true));
        assert_eq!(open_or_promised(STEPS.load(Ordering::Relaxed)), all);
        // More than was promised.
        assert_eq!(may_open(RANGE_BYTES + 60 * PIECE, all), Some(true));
        assert_eq!(STEPS.load(Ordering::Relaxed), (all / PIECE + 60) as u64);
        drop(room);
        assert_eq!(STEPS.load(Ordering::Relaxed), (all / PIECE + 60) as u64);
    }

    #[test]
    fn an_isolate_no_run_waits_for_takes_room_from_nobody() {
        if !is_alone("heap::tests::an_isolate_no_run_waits_for_takes_room_from_nobody") {
            return;
        }
        let program = program();
        let others = ROOM - program.addresses - NEW_ISOLATE;
        STEPS.store((others / PIECE) as u64, Ordering::Relaxed);
        assert!(Room::ahead(1).is_none(), "less would be left beside it");
        let room = Room::ahead(0).unwrap();
        assert_eq!(nobodys(), others + NEW_ISOLATE);
        assert!(Room::ahead(0).is_none(), "it has the last");
        assert!(!program.hold(program.addresses + PIECE));
        drop(room);
        assert_eq!(nobodys(), others);
        let run = accepted(64 * MIB);
        assert!(Room::ahead(0).is_none(), "a run waits for that room");
        drop(run);
        assert!(program.hold(program.addresses + PIECE));
        assert!(Room::ahead(0).is_none(), "a program has some of it");
    }

    /// Loading a state cannot be broken off, so no run may have to wait for it.
    #[test]
    fn a_state_is_loaded_ahead_only_if_every_run_fits_beside_it() {
        if !is_alone("heap::tests::a_state_is_loaded_ahead_only_if_every_run_fits_beside_it") {
            return;
        }
        let program = program();
        assert_eq!(may_open(RANGE_BYTES, 100 * MIB), Some(true));
        let of = |addresses| Held {
            bytes: addresses,
            addresses,
        };
        let most = ROOM - SHARED_HEAP_BYTES - 100 * MIB - NEW_ISOLATE;
        assert!(Room::ahead_for_a_state(of(most + 1)).is_none());
        // Less than the shares leave, and still too little is left beside it.
        let full = accepted(SHARED_HEAP_BYTES - program.addresses);
        assert!(Room::ahead_for_a_state(of(most)).is_none());
        drop(full);
        let room = Room::ahead_for_a_state(of(most)).unwrap();
        assert_eq!(nobodys(), ROOM - SHARED_HEAP_BYTES);
        // All that can still be accepted begins at once: nothing that V8 keeps has to go for it.
        let rest = accepted(SHARED_HEAP_BYTES - program.addresses);
        let begins = rest.take(&Arc::default(), || false, || panic!("it needs more room"));
        assert!(begins.is_ok());
        drop(room);
    }

    /// As if so much were nobody's that no share fits beside it.
    pub(crate) fn fill_up() {
        STEPS.fetch_add((ROOM / PIECE) as u64, Ordering::Relaxed);
    }

    /// As if all of the range were open but its end, which has room for the largest object and `more`.
    pub(crate) fn leave_one_place(more: usize) {
        for block in &OPEN {
            block.store(u64::MAX, Ordering::SeqCst);
        }
        let free = (LARGEST_OBJECT + BLOCK + more).div_ceil(BLOCK);
        for block in &OPEN[OPEN.len() - free..] {
            block.store(0, Ordering::SeqCst);
        }
    }

    /// As if one step were open at each GiB of the range. V8 may run beside it: what it opens for small programs is not there.
    pub(crate) fn leave_no_large_piece() {
        for gib in 1..4 {
            let block = &OPEN[(gib << 30) / BLOCK];
            assert_eq!(block.fetch_or(1, Ordering::SeqCst) & 1, 0);
        }
    }

    #[test]
    fn a_place_is_there_only_in_one_piece() {
        if !is_alone("heap::tests::a_place_is_there_only_in_one_piece") {
            return;
        }
        START.store(RANGE_BYTES, Ordering::Relaxed);
        let open = |at, steps| mark_open(at..at + steps);
        let shut = |at: usize, steps| assert!(close(RANGE_BYTES + at * PIECE, steps * PIECE));
        // What a state says need not be true.
        assert!(!has_a_place(usize::MAX));
        assert!(can_have_a_place(800 * MIB));
        assert!(!can_have_a_place(OPEN.len() * BLOCK - LARGEST_OBJECT));
        // Four pieces are left in the end, and none of them has more than 1 GiB.
        for gib in 1..4 {
            assert!(has_a_place(0));
            open(gib * 4096 - 1, 2);
        }
        assert!(!has_a_place(0));
        STEPS.store(1 << 20, Ordering::Relaxed);
        shut(4096, 1);
        assert!(!has_a_place(0));
        shut(4095, 1);
        assert!(has_a_place(800 * MIB));
        assert!(!has_a_place(1024 * MIB));
        // Nothing, in the middle of a block.
        open(6000, 0);
        shut(6000, 0);
        assert!(has_a_place(800 * MIB));
        // Whole blocks, and the ends of two others.
        open(4000, 200);
        assert!(!has_a_place(0));
        shut(4001, 198);
        assert!(!has_a_place(0));
        shut(4000, 1);
        shut(4199, 1);
        assert!(has_a_place(800 * MIB));
        // It takes the last place away, although it ends in a block where something was open before.
        spare::tests::pretend_one();
        open(4096, 4095);
        assert!(spare::tests::has_to_go());
    }

    /// Without the marks a run would count too little for the large objects of its state.
    #[test]
    fn a_run_knows_what_was_opened_for_its_state_before_it_came() {
        if !is_alone("heap::tests::a_run_knows_what_was_opened_for_its_state_before_it_came") {
            return;
        }
        let of_nobody = &MARKED[NO_PROGRAMS_SLOT];
        let start = |at| RANGE_BYTES + at * PIECE;
        let program = program();
        assert_eq!(may_open(start(0), 2 * PIECE), Some(true));
        assert_eq!(of_nobody.load(Ordering::Relaxed), 0);
        let pieces = Pieces::note();
        assert_eq!(may_open(start(20), 3 * PIECE), Some(true));
        assert_eq!(may_open(start(10), PIECE), Some(true));
        // Of a large object with a step to itself, and one of three steps that ends in the first page of the last.
        let bytes = LARGE_OBJECT + 2 * PIECE + PAGE;
        assert_eq!(addresses_of(bytes, of_nobody), 4 * PIECE);
        let slot = program.slot;
        assert_ne!(addresses_of(bytes, &MARKED[slot]), 4 * PIECE);
        pieces.give_to(&program);
        assert_eq!(addresses_of(bytes, &MARKED[slot]), 4 * PIECE);
        assert_eq!(of_nobody.load(Ordering::Relaxed), 0);
        // They go with the program, and nothing more is marked for nobody.
        drop(program);
        assert_eq!(MARKED[slot].load(Ordering::Relaxed), 0);
        assert_eq!(may_open(start(40), 2 * PIECE), Some(true));
        assert_eq!(of_nobody.load(Ordering::Relaxed), 0);
        // One that no run has had.
        let pieces = Pieces::note();
        assert_eq!(may_open(start(50), 2 * PIECE), Some(true));
        assert_ne!(of_nobody.load(Ordering::Relaxed), 0);
        drop(pieces);
        assert_eq!(of_nobody.load(Ordering::Relaxed), 0);
    }

    /// V8 closes one on another thread, and another run opens a large object in its place. If its mark were lost, that run would be
    /// counted for too little.
    #[test]
    fn what_another_run_has_opened_meanwhile_stays_its_own() {
        if !is_alone("heap::tests::what_another_run_has_opened_meanwhile_stays_its_own") {
            return;
        }
        let start = |at| RANGE_BYTES + at * PIECE;
        let marked = |slot: usize| MARKED[slot].load(Ordering::Relaxed);
        let (program, other) = (program(), program());
        let of_two_steps = weight(mark(0, PIECE)) + weight(mark(0, 0));
        let pieces = Pieces::note();
        assert_eq!(may_open(start(10), PIECE), Some(true));
        assert_eq!(may_open(start(20), 2 * PIECE), Some(true));
        let opens = other.clone();
        MEANWHILE.set(Some(Box::new(move || {
            assert!(close(start(10), PIECE));
            let _inside = opens.enter();
            assert_eq!(may_open(start(10), 2 * PIECE), Some(true));
        })));
        pieces.give_to(&program);
        assert_eq!(marked(other.slot), of_two_steps);
        // The rest is there.
        assert_eq!(marked(program.slot), of_two_steps);
        assert_eq!(marked(NO_PROGRAMS_SLOT), 0);
        drop(program);
        assert_eq!(marked(other.slot), of_two_steps);
        assert!(close(start(10), 2 * PIECE));
        assert_eq!(marked(other.slot), 0);
    }

    /// A look that found no room has asked V8 for nothing, so the thread must not take that for the end of its work.
    #[test]
    fn the_thread_for_kept_pages_goes_on_while_there_is_no_room_for_a_look() {
        if !is_alone(
            "heap::tests::the_thread_for_kept_pages_goes_on_while_there_is_no_room_for_a_look",
        ) {
            return;
        }
        crate::engine::start(crate::engine::abort);
        kept_pages::look_after_kept_pages_every(Duration::from_millis(1));
        kept_pages::start().unwrap();
        // The range is V8's own here.
        let program = share(64 * MIB, Held::default());
        let all = ((ROOM - program.addresses) / PIECE) as u64;
        STEPS.fetch_add(all, Ordering::Relaxed);
        kept_pages::pages_were_left();
        // It looks many times meanwhile. If it did not, this would hold too, so no slow machine makes it red.
        for _ in 0..200 {
            assert!(kept_pages::is_looking_after_kept_pages());
            thread::sleep(Duration::from_millis(1));
        }
        STEPS.fetch_sub(all / 2, Ordering::Relaxed);
        while kept_pages::is_looking_after_kept_pages() {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(crate::counts().isolates, 1);
        assert_eq!(
            GIVEN_UP.load(Ordering::Relaxed),
            1,
            "runs that wait have to hear of it"
        );
    }

    /// Every step that is open is charged to one share or to nobody.
    #[test]
    fn each_step_is_charged_once() {
        if !is_alone("heap::tests::each_step_is_charged_once") {
            return;
        }
        let first = program();
        drop(Room::make(&first, || false));
        let inside = first.enter();
        // Before the program begins: as when a state has more than it says.
        let start = |at| RANGE_BYTES + at * PIECE;
        let base = NEW_ISOLATE / PIECE;
        assert_eq!(may_open(start(0), (base + 1) * PIECE), Some(true));
        assert_eq!(nobodys(), PIECE);
        first.has_begun.set(true);
        assert_eq!(may_open(start(100), 3 * PIECE), Some(true));
        assert_eq!(may_open(start(103), PIECE), Some(true));
        assert_eq!(nobodys(), PIECE);
        first.collecting();
        assert_eq!(may_open(start(104), PIECE), Some(true));
        assert_eq!(nobodys(), 2 * PIECE);
        drop((inside, first));
        assert_eq!(nobodys(), heap_range().1);
        assert_eq!(CHARGED.load(Ordering::Relaxed), 0);
    }

    /// Else a few programs that need little memory for it could bring the process to the mark at which all have to end.
    #[cfg(feature = "ptrcomp")]
    #[test]
    fn no_share_grows_when_mappings_are_short() {
        if !is_alone("heap::tests::no_share_grows_when_mappings_are_short") {
            return;
        }
        let program = share(64 * MIB, Held::default());
        let own = program.addresses;
        finds(&program, own);
        program.known_bytes.set(10 * MIB);
        assert!(program.may_open(64 * MIB));
        crate::bound_mappings(65_530);
        mappings::come(40_000);
        assert!(!program.may_open(PIECE));
        assert!(!program.account.is_over(), "some of it may be garbage");
        // What it has, it keeps, and what it had until V8 closed it can have again. And others find their shares.
        assert!(program.hold(0));
        program.since.set(program.since.get() - PIECE);
        assert!(program.may_open(PIECE));
        assert!(!program.may_open(PIECE));
        let other = share(64 * MIB, Held::default());
        finds(&other, other.addresses - PIECE);
        other.known_bytes.set(10 * MIB);
        assert!(other.may_open(PIECE));
        assert!(!other.may_open(PIECE));
        // V8 cannot go on without its last try, and that can be the first time that it asks. Its thread would be lost.
        to_stop::tests::has_the_turn_for_long(SLOTS - 1);
        other.refusal.last_try();
        assert!(other.may_open(20 * MIB));
        assert!(other.account.is_over());
    }

    /// Each of the two is reason enough, and none of them costs a thread.
    #[cfg(feature = "ptrcomp")]
    #[test]
    fn mappings_can_be_short_while_there_is_no_place() {
        if !is_alone("heap::tests::mappings_can_be_short_while_there_is_no_place") {
            return;
        }
        let [program, stopped] = [(); 2].map(|()| share(64 * MIB, Held::default()));
        for program in [&program, &stopped] {
            finds(program, program.addresses - PIECE);
            program.known_bytes.set(10 * MIB);
        }
        crate::bound_mappings(65_530);
        leaves_no_place();
        mappings::come(40_000);
        assert!(program.may_open(PIECE), "that is its own");
        assert!(!program.may_open(PIECE));
        // Mappings can come back, and the place stays away. And the other way round.
        mappings::go(40_000);
        assert!(!program.may_open(PIECE));
        let open: Vec<_> = (OPEN.iter())
            .map(|block| block.swap(0, Ordering::SeqCst))
            .collect();
        mappings::come(40_000);
        assert!(!program.may_open(PIECE));
        for (block, was) in OPEN.iter().zip(open) {
            block.store(was, Ordering::SeqCst);
        }
        assert!(!program.account.is_over());

        to_stop::tests::has_the_turn_for_long(SLOTS - 1);
        program.refusal.last_try();
        assert!(program.may_open(20 * MIB));
        assert!(program.account.is_over());
        // One that is told to stop before gets what it needs for that.
        stopped.account.stop();
        assert!(stopped.may_open(3 * PIECE));
    }

    /// Nobody begins or grows while that and what is nobody's do not fit together.
    #[test]
    fn a_share_grows_only_beside_what_is_nobodys() {
        if !is_alone("heap::tests::a_share_grows_only_beside_what_is_nobodys") {
            return;
        }
        let program = program();
        let left = (ROOM - program.addresses) / PIECE;
        STEPS.store(left as u64, Ordering::Relaxed);
        assert!(!program.hold(program.addresses + PIECE));
        STEPS.store(left as u64 - 1, Ordering::Relaxed);
        assert!(program.hold(program.addresses + PIECE));
        assert!(!lock().is_short(0));
        assert!(lock().is_short(PIECE));
    }

    /// 264 KiB have two steps of their own, and that is all they take. So have 512.
    #[test]
    fn a_large_object_counts_once() {
        let long = weight(mark(0, PIECE)) + weight(mark(0, 0));
        let addresses = |bytes, marked| addresses_of(bytes, &AtomicU64::new(marked));
        assert_eq!(addresses(264 * 1024, long), 2 * PIECE);
        assert_eq!(addresses(2 * PIECE, long), 2 * PIECE);
        // Which of these are pages for small objects we do not know.
        let singles = 3 * weight(single(0));
        assert_eq!(addresses(LARGE_OBJECT, singles), PIECE);
        assert_eq!(addresses(3 * PIECE, singles), 3 * PIECE);
        assert_eq!(addresses(3 * PIECE, long + singles), 5 * PIECE);
        // One object as large as the range.
        let steps = (RANGE_BYTES / PIECE) as u64;
        let all = (steps - 1) * weight(mark(0, PIECE)) + weight(mark(0, 0));
        assert_eq!(addresses(RANGE_BYTES - PIECE, all), RANGE_BYTES);
    }

    #[test]
    fn what_v8_opens_while_it_collects_is_no_large_object() {
        if !is_alone("heap::tests::what_v8_opens_while_it_collects_is_no_large_object") {
            return;
        }
        let program = program();
        let _inside = program.enter();
        let addresses = |bytes| addresses_of(bytes, &MARKED[program.slot]);
        // A large object was there before.
        assert_eq!(may_open(RANGE_BYTES, PIECE), Some(true));
        assert_eq!(addresses(PIECE), PIECE);
        program.collecting();
        assert_eq!(may_open(RANGE_BYTES, PIECE), Some(true));
        assert_eq!(addresses(PIECE), 0);
    }

    /// V8 gives back all but one page of an array that is cut short, and its step stays open.
    #[test]
    fn what_is_left_of_a_large_object_takes_its_whole_step() {
        if !is_alone("heap::tests::what_is_left_of_a_large_object_takes_its_whole_step") {
            return;
        }
        let program = program();
        let _inside = program.enter();
        let addresses = |bytes| addresses_of(bytes, &MARKED[program.slot]);
        // One looks like any page at first, one is long.
        assert_eq!(may_open(RANGE_BYTES, PIECE), Some(true));
        assert_eq!(may_open(RANGE_BYTES + PIECE, 3 * PIECE), Some(true));
        assert!(close(RANGE_BYTES + PAGE, PIECE - PAGE));
        assert!(close(RANGE_BYTES + PIECE + PAGE, 3 * PIECE - PAGE));
        assert_eq!(heap_range().1, 2 * PIECE);
        assert_eq!(addresses(2 * PAGE), 2 * PIECE);
        assert!(close(RANGE_BYTES, PIECE));
        assert!(close(RANGE_BYTES + PIECE, PIECE));
        assert_eq!((heap_range().1, addresses(0)), (0, 0));
    }

    /// The piece was closed and given to another program after its mark was read.
    #[test]
    fn a_program_that_goes_leaves_a_newer_mark_alone() {
        let first = AtomicU16::new(7);
        disown(&first, 5);
        assert_eq!(first.load(Ordering::Relaxed), 7);
    }

    /// A run is accepted that needs `addresses`, most of them for what its state wastes.
    fn accepted(addresses: usize) -> Claim {
        let wasted = addresses.saturating_sub(100 * MIB).min(MOST_WASTED);
        let held = Held {
            bytes: 0,
            addresses: wasted,
        };
        Claim::new(addresses - wasted - HEAP_CUSHION, held).unwrap()
    }

    /// It would have to wait for as long as that program lives.
    #[test]
    fn a_run_is_sent_away_if_a_program_has_its_room() {
        if !is_alone("heap::tests::a_run_is_sent_away_if_a_program_has_its_room") {
            return;
        }
        let (claim, program) = running(64 * MIB);
        assert!(program.hold(program.addresses + PIECE));
        let run = accepted(SHARED_HEAP_BYTES - program.addresses);
        assert_eq!(begins(&run), Err(Refused::NoRoom));
        // Nothing can come of a wait, so there was none.
        assert_eq!(counts::counts().waits_in_vain, 0);
        assert_eq!(lock().awaited, 0);
        run.release();
        claim.release();
        // Now the isolate of that program is on its way out, so the next one waits for it.
        assert!(is_half_free());
        let next = accepted(SHARED_HEAP_BYTES - program.addresses);
        assert!(!lock().has_running());
        assert!(!is_half_free(), "it needs the rest");
        drop(program);
        assert_eq!(begins(&next), Ok(()));
        drop(next);
        let heap = lock();
        assert_eq!((heap.awaited, heap.taken, heap.claimed), (0, 0, 0));
    }

    /// A run with this limit.
    fn limited_to(heap_bytes: usize) -> Claim {
        Claim::new(heap_bytes, Held::default()).unwrap()
    }

    /// Steps are open all over the range, with `free` bytes between two of them.
    fn leave_pieces_of(free: usize) {
        let mut at = READ_ONLY;
        while at < RANGE_BYTES {
            assert_eq!(may_open(RANGE_BYTES + at, PIECE), Some(true));
            at += PIECE + free;
        }
    }

    #[test]
    fn a_piece_is_free_only_as_a_whole() {
        if !is_alone("heap::tests::a_piece_is_free_only_as_a_whole") {
            return;
        }
        START.store(RANGE_BYTES, Ordering::Relaxed);
        let first = READ_ONLY / PIECE;
        let open = |at, steps| {
            assert_eq!(
                may_open(RANGE_BYTES + at * PIECE, steps * PIECE),
                Some(true)
            )
        };
        let shut = |at, steps| assert!(close(RANGE_BYTES + at * PIECE, steps * PIECE));
        let has = |steps| has_a_piece(steps * PIECE);
        // What V8 keeps for itself is no place.
        let all = OWNERS.len() - first;
        assert!(has(all) && !has(all + 1));
        // From the middle of a block to the middle of the third after it, with a last step at the end of the range.
        open(first, 10);
        open(first + 210, all - 211);
        assert!(has(200) && !has(201));
        // Inside of one block.
        open(first + 70, 140);
        assert!(has(60) && !has(61));
        open(first + 40, 1);
        assert!(has(30) && !has(31));
        shut(first + 40, 1);
        assert!(has(60) && !has(61));
        shut(first, OWNERS.len() - first - 1);
        assert!(has(all));
        // An object that grew inside of its last step.
        assert_eq!(
            may_open(RANGE_BYTES + first * PIECE + PAGE, PAGE),
            Some(true)
        );
        assert!(has(all));
    }

    /// There is room in all, but not in one piece.
    #[test]
    fn a_run_begins_only_where_its_largest_object_has_a_place() {
        if !is_alone("heap::tests::a_run_begins_only_where_its_largest_object_has_a_place") {
            return;
        }
        let (claim, program) = running(64 * MIB);
        leave_pieces_of(200 * MIB);
        assert_eq!(begins(&limited_to(200 * MIB)), Err(Refused::NoRoom));
        assert_eq!(begins(&limited_to(200 * MIB - PIECE)), Ok(()));
        // Nothing is gained elsewhere if nobody is here.
        claim.release();
        drop(program);
        assert_eq!(begins(&limited_to(200 * MIB)), Ok(()));
    }

    /// Programs keep the places they have, so nothing would come of it.
    #[test]
    fn a_run_waits_for_a_place_only_while_an_isolate_goes() {
        if !is_alone("heap::tests::a_run_waits_for_a_place_only_while_an_isolate_goes") {
            return;
        }
        let (_claim, _program) = running(64 * MIB);
        let (ends, isolate) = running(64 * MIB);
        leave_pieces_of(1000 * MIB);
        let waits = |run: Claim| {
            let before = counts::counts().waits_in_vain;
            assert_eq!(begins(&run), Err(Refused::NoRoom));
            counts::counts().waits_in_vain - before
        };
        assert_eq!(waits(limited_to(1024 * MIB)), 0);
        // That run ends after this one was accepted.
        let run = limited_to(1024 * MIB);
        ends.release();
        assert_eq!(waits(run), 0);
        drop(isolate);
        spare::tests::pretend_one();
        assert_eq!(waits(limited_to(1024 * MIB)), 1);
    }

    /// No object is larger than 1 GiB, whatever the limit is.
    #[test]
    fn a_run_needs_no_larger_place_than_any_object_has() {
        if !is_alone("heap::tests::a_run_needs_no_larger_place_than_any_object_has") {
            return;
        }
        let (_claim, _program) = running(64 * MIB);
        leave_pieces_of(1024 * MIB + PIECE);
        assert_eq!(begins(&limited_to(2048 * MIB)), Ok(()));
    }

    /// What V8 keeps of programs that have ended is no reason to go elsewhere.
    #[test]
    fn a_run_empties_the_store_for_a_place() {
        if !is_alone("heap::tests::a_run_empties_the_store_for_a_place") {
            return;
        }
        let (_claim, _program) = running(64 * MIB);
        leave_pieces_of(1000 * MIB);
        let before = counts::counts().isolates;
        let run = limited_to(1024 * MIB);
        assert_eq!(begins(&run), Err(Refused::NoRoom));
        assert_eq!(counts::counts().isolates - before, 1);
        drop(run);
        THEN.set(Some(Box::new(|| {
            assert!(close(RANGE_BYTES + READ_ONLY + 1000 * MIB + PIECE, PIECE));
        })));
        assert_eq!(begins(&limited_to(1024 * MIB)), Ok(()));
    }

    /// Its isolate goes just when the run has emptied the store, so V8 keeps its pages after that.
    #[test]
    fn a_run_empties_the_store_again_for_what_a_run_before_it_has_left() {
        if !is_alone("heap::tests::a_run_empties_the_store_again_for_what_a_run_before_it_has_left")
        {
            return;
        }
        let (_claim, _program) = running(64 * MIB);
        let (ended, isolate) = running(64 * MIB);
        ended.release();
        leave_pieces_of(1000 * MIB);
        THEN.set(Some(Box::new(move || {
            drop(isolate);
            THEN.set(Some(Box::new(|| {
                assert!(close(RANGE_BYTES + READ_ONLY + 1000 * MIB + PIECE, PIECE));
            })));
        })));
        assert_eq!(begins(&limited_to(1024 * MIB)), Ok(()));
    }

    /// Beside many short runs it would do so for as long as it may wait, and all others would pay for that.
    #[test]
    fn a_run_empties_the_store_for_a_place_twice_at_most() {
        if !is_alone("heap::tests::a_run_empties_the_store_for_a_place_twice_at_most") {
            return;
        }
        /// Each time the store is empty one more run comes and ends.
        fn one_more_ends() {
            let (claim, isolate) = running(Limits::MIN_HEAP_BYTES);
            claim.release();
            drop(isolate);
            THEN.set(Some(Box::new(one_more_ends)));
        }
        let (_claim, _program) = running(64 * MIB);
        leave_pieces_of(1000 * MIB);
        let sent_away = || {
            let before = counts::counts();
            assert_eq!(begins(&limited_to(1024 * MIB)), Err(Refused::NoRoom));
            let after = counts::counts();
            let waits = after.waits_in_vain - before.waits_in_vain;
            (after.isolates - before.isolates, waits)
        };
        one_more_ends();
        assert_eq!(sent_away(), (1, 0));
        // This one had ended before, so the run waits for it.
        let (ended, isolate) = running(64 * MIB);
        ended.release();
        THEN.set(Some(Box::new(|| {
            drop(isolate);
            one_more_ends();
        })));
        assert_eq!(sent_away(), (2, 0));
        /// As the thread does that has V8 close its pages.
        fn one_more_is_given_up() {
            give_up(());
            THEN.set(Some(Box::new(one_more_is_given_up)));
        }
        // Its time begins only when this one has gone, so it is not over before the store was emptied again.
        let (ended, isolate) = running(64 * MIB);
        ended.release();
        THEN.set(Some(Box::new(|| {
            drop(isolate);
            one_more_is_given_up();
        })));
        assert_eq!(sent_away(), (2, 0));
    }

    /// `run` waits, whatever `others` do, and empties the store once more only when what it waits for `goes`. Nothing may go on, so
    /// that it waits without a bound, but an isolate has to stay, so that it needs a piece.
    fn empties_the_store_again_only_after(run: Claim, others: impl FnOnce(), goes: impl FnOnce()) {
        assert!(!lock().has_running());
        let before = counts::counts().isolates;
        let looks = Arc::new(AtomicUsize::new(0));
        let look = {
            let looks = looks.clone();
            move || {
                looks.fetch_add(1, Ordering::Relaxed);
                false
            }
        };
        let run = thread::spawn(move || {
            THEN.set(Some(Box::new(|| {
                THEN.set(Some(Box::new(|| {
                    assert!(close(RANGE_BYTES + READ_ONLY + 1000 * MIB + PIECE, PIECE));
                })));
            })));
            run.take(&Arc::default(), look, || ()).map(drop)
        });
        let looks_again = || {
            let before = looks.load(Ordering::Relaxed);
            while looks.load(Ordering::Relaxed) < before + 3 {
                assert!(!run.is_finished(), "it has not waited");
                wake();
                thread::yield_now();
            }
        };
        while counts::counts().isolates == before {
            thread::yield_now();
        }
        looks_again();
        others();
        looks_again();
        assert_eq!(counts::counts().isolates - before, 1);
        goes();
        assert_eq!(run.join().unwrap(), Ok(()));
        assert_eq!(counts::counts().isolates - before, 2);
    }

    /// The thread that has V8 close its pages gives up an isolate of its own, and the run still waits for the one made ahead.
    #[test]
    fn a_run_empties_the_store_again_only_when_the_spare_isolate_has_gone() {
        if !is_alone(
            "heap::tests::a_run_empties_the_store_again_only_when_the_spare_isolate_has_gone",
        ) {
            return;
        }
        let (stays, _isolate) = running(64 * MIB);
        leave_pieces_of(1000 * MIB);
        let run = limited_to(1024 * MIB);
        stays.release();
        let spare = spare::tests::about_to_make_one();
        empties_the_store_again_only_after(run, || give_up(()), || drop(spare));
    }

    #[test]
    fn a_run_empties_the_store_again_only_when_those_before_it_have_gone() {
        if !is_alone(
            "heap::tests::a_run_empties_the_store_again_only_when_those_before_it_have_gone",
        ) {
            return;
        }
        let (stays, _isolate) = running(64 * MIB);
        let (ended, isolate) = running(64 * MIB);
        leave_pieces_of(1000 * MIB);
        ended.release();
        let run = limited_to(1024 * MIB);
        stays.release();
        empties_the_store_again_only_after(run, || give_up(()), || drop(isolate));
    }

    /// Or a run would wait for it as long as it may.
    #[test]
    fn runs_hear_of_a_spare_isolate_that_was_never_made() {
        if !is_alone("heap::tests::runs_hear_of_a_spare_isolate_that_was_never_made") {
            return;
        }
        let spare = spare::tests::about_to_make_one();
        spare::let_go();
        assert!(spare.make().is_none());
        assert!(!spare::is_going());
        assert_eq!(GIVEN_UP.load(Ordering::Relaxed), 1);
    }

    /// A thread is lost just when the run has emptied the store, and the isolate made ahead never goes. The run must not hear that
    /// there is no room while the service still thinks that this process takes runs, nor wait for that isolate.
    #[test]
    fn a_run_that_finds_no_place_has_not_begun_if_a_thread_is_lost() {
        if !is_alone("heap::tests::a_run_that_finds_no_place_has_not_begun_if_a_thread_is_lost") {
            return;
        }
        let (_claim, _program) = running(64 * MIB);
        leave_pieces_of(1000 * MIB);
        spare::tests::pretend_one();
        let looks = Arc::new(AtomicUsize::new(0));
        let look = {
            let looks = looks.clone();
            move || {
                looks.fetch_add(1, Ordering::Relaxed);
                false
            }
        };
        let (says, may_be_said) = std::sync::mpsc::channel::<()>();
        let run = thread::spawn(move || {
            THEN.set(Some(Box::new(|| {
                thread::spawn(|| leave_with_a_lost_thread(move || may_be_said.recv().unwrap()));
                while lock().leaving == Leaving::No {
                    thread::yield_now();
                }
            })));
            let run = limited_to(1024 * MIB);
            run.take(&Arc::default(), look, || ()).map(drop)
        });
        while lock().leaving == Leaving::No {
            assert!(!run.is_finished(), "no thread was lost");
            thread::yield_now();
        }
        // The first of these looks may have come before the loss, and it is awake for the others only because of us.
        let before = looks.load(Ordering::Relaxed);
        while looks.load(Ordering::Relaxed) < before + 3 {
            assert!(!run.is_finished(), "it did not wait for that");
            wake();
            thread::yield_now();
        }
        says.send(()).unwrap();
        assert_eq!(run.join().unwrap(), Err(Refused::NotBegun));
    }

    /// V8 closes what was in the way, and nothing else happens.
    #[test]
    fn a_run_that_waits_for_a_place_sleeps_until_there_is_one() {
        if !is_alone("heap::tests::a_run_that_waits_for_a_place_sleeps_until_there_is_one") {
            return;
        }
        let (ended, program) = running(64 * MIB);
        leave_pieces_of(1000 * MIB);
        let waits = limited_to(1024 * MIB);
        // Its isolate is still there, so the run waits without a bound.
        ended.release();
        let before = counts::counts().isolates;
        let (looks, is_over) = (AtomicUsize::new(0), AtomicBool::new(false));
        let look = || {
            looks.fetch_add(1, Ordering::Relaxed);
            is_over.load(Ordering::Relaxed)
        };
        /// Or the run would wait for ever if the test fails.
        struct Cancel<'a>(&'a AtomicBool);
        impl Drop for Cancel<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
                wake();
            }
        }
        thread::scope(|threads| {
            let _cancel = Cancel(&is_over);
            let run = threads.spawn(|| waits.take(&Arc::default(), look, || ()).map(drop));
            let sleeps = || {
                while ENOUGH_BELOW.load(Ordering::Relaxed) == 0 {
                    assert!(!run.is_finished(), "it has begun");
                    thread::yield_now();
                }
            };
            sleeps();
            // Not enough in one piece. It wakes the run all the same.
            assert!(close(RANGE_BYTES + READ_ONLY, PIECE));
            sleeps();
            for _ in 0..10_000 {
                thread::yield_now();
            }
            let looked = looks.load(Ordering::Relaxed);
            assert!(looked < 10, "{looked}");
            // It empties the store once: programs that go on close pieces all the time.
            assert_eq!(counts::counts().isolates - before, 1);
            assert!(close(RANGE_BYTES + READ_ONLY + 1000 * MIB + PIECE, PIECE));
            assert_eq!(run.join().unwrap(), Ok(()));
        });
        drop(program);
    }

    /// A state that another tenant chose may still be loading into it, and that takes as long as the machine makes it.
    #[test]
    fn a_run_waits_for_a_spare_isolate_for_a_moment_only() {
        if !is_alone("heap::tests::a_run_waits_for_a_spare_isolate_for_a_moment_only") {
            return;
        }
        let (_claim, program) = running(64 * MIB);
        let kept = ROOM - program.addresses - 1024 * MIB;
        assert_eq!(may_open(RANGE_BYTES, kept), Some(true));
        spare::tests::pretend_one();
        assert_eq!(begins(&accepted(1024 * MIB + PIECE)), Err(Refused::NoRoom));
        assert!(spare::tests::has_to_go());
        assert_eq!(counts::counts().waits_in_vain, 1);
    }

    /// Pages are open that belong to nobody, as far as we know. V8 may close them, or a program has them.
    #[test]
    fn a_run_waits_for_pages_for_a_moment_only_beside_a_program() {
        if !is_alone("heap::tests::a_run_waits_for_pages_for_a_moment_only_beside_a_program") {
            return;
        }
        let (_claim, program) = running(64 * MIB);
        let kept = ROOM - program.addresses - 1024 * MIB;
        assert_eq!(may_open(RANGE_BYTES, kept), Some(true));
        assert_eq!(begins(&accepted(1024 * MIB + PIECE)), Err(Refused::NoRoom));
        assert_eq!(counts::counts().waits_in_vain, 1);
        assert_eq!(begins(&accepted(1024 * MIB)), Ok(()));
        assert_eq!(counts::counts().waits_in_vain, 1);
    }

    #[test]
    fn a_process_that_leaves_keeps_no_spare_isolate() {
        if !is_alone("heap::tests::a_process_that_leaves_keeps_no_spare_isolate") {
            return;
        }
        spare::tests::pretend_one();
        leave(|| assert!(Room::ahead(ENOUGH_FOR_A_SPARE).is_none()));
        assert!(spare::tests::has_to_go());
        assert!(Room::ahead(ENOUGH_FOR_A_SPARE).is_none());
    }

    /// No run waits for a spare isolate, so what it takes must not be missing for a run or a program.
    #[test]
    fn a_spare_isolate_is_the_first_to_go() {
        if !is_alone("heap::tests::a_spare_isolate_is_the_first_to_go") {
            return;
        }
        let program = program();
        let kept = ROOM - program.addresses - ENOUGH_FOR_A_SPARE - NEW_ISOLATE;
        assert_eq!(may_open(RANGE_BYTES, kept), Some(true));
        let room = Room::ahead(ENOUGH_FOR_A_SPARE).expect("there is just enough");
        // What is promised to it nobody else gets.
        assert_eq!(nobodys(), kept + NEW_ISOLATE);
        assert!(Room::ahead(ENOUGH_FOR_A_SPARE).is_none());
        drop(room);
        assert_eq!(nobodys(), kept);
        assert_eq!(may_open(RANGE_BYTES + kept, PIECE), Some(true));
        assert!(Room::ahead(ENOUGH_FOR_A_SPARE).is_none());

        spare::tests::pretend_one();
        // There are 135 MiB and 3 pieces beside the program.
        assert!(program.hold(program.addresses + 71 * MIB));
        assert!(!spare::tests::has_to_go());
        assert!(program.hold(program.addresses + 72 * MIB));
        assert!(spare::tests::has_to_go());
        // Nobody had to do without.
        assert!(program.hold(program.addresses + 135 * MIB));
    }

    /// The other way in which the shares grow.
    #[test]
    fn a_spare_isolate_goes_when_a_run_that_begins_leaves_little() {
        if !is_alone("heap::tests::a_spare_isolate_goes_when_a_run_that_begins_leaves_little") {
            return;
        }
        let program = program();
        spare::tests::pretend_one();
        let begin = || accepted(200 * MIB).take(&Arc::default(), || false, || ());
        let kept = ROOM - program.addresses - 200 * MIB - ENOUGH_FOR_A_SPARE / 2;
        // Only counted. In the range itself so much would leave no place for a large object, and it would go for that.
        STEPS.store((kept / PIECE) as u64, Ordering::Relaxed);
        drop(begin());
        assert!(!spare::tests::has_to_go());
        assert_eq!(may_open(RANGE_BYTES + kept, PIECE), Some(true));
        assert!(!spare::tests::has_to_go());
        drop(begin());
        assert!(spare::tests::has_to_go());
    }

    /// V8 closes pages of ended programs on a thread of its own, a while after it has taken them out of its store.
    #[test]
    fn a_run_begins_when_v8_has_closed_enough_and_nothing_else_happens() {
        if !is_alone("heap::tests::a_run_begins_when_v8_has_closed_enough_and_nothing_else_happens")
        {
            return;
        }
        START.store(RANGE_BYTES, Ordering::Relaxed);
        let kept = ROOM - 2048 * MIB;
        assert_eq!(may_open(RANGE_BYTES, kept), Some(true));
        let waits = accepted(2048 * MIB + 2 * PIECE);
        thread::scope(|threads| {
            let run = threads.spawn(|| begins(&waits));
            // It has tried all it can.
            while ENOUGH_BELOW.load(Ordering::Relaxed) == 0 {
                thread::yield_now();
            }
            // Not yet enough.
            assert!(close(RANGE_BYTES, PIECE));
            assert_ne!(ENOUGH_BELOW.load(Ordering::Relaxed), 0);
            assert!(close(RANGE_BYTES + PIECE, PIECE));
            assert_eq!(run.join().unwrap(), Ok(()));
        });
    }

    /// While it waited no program was there that could have those pages, and then one begins.
    #[test]
    fn a_run_that_waits_for_pages_hears_that_a_program_has_begun() {
        if !is_alone("heap::tests::a_run_that_waits_for_pages_hears_that_a_program_has_begun") {
            return;
        }
        START.store(RANGE_BYTES, Ordering::Relaxed);
        assert_eq!(may_open(RANGE_BYTES, ROOM - 1024 * MIB), Some(true));
        let waits = accepted(1024 * MIB + PIECE);
        let small = accepted(128 * MIB);
        thread::scope(|threads| {
            let run = threads.spawn(|| begins(&waits));
            while ENOUGH_BELOW.load(Ordering::Relaxed) == 0 {
                thread::yield_now();
            }
            let program = small.take(&Arc::default(), || false, || ()).unwrap();
            assert_eq!(run.join().unwrap(), Err(Refused::NoRoom));
            drop(program);
        });
    }

    /// The first has far less than it is charged for. The other has more than its share, and that is not hidden.
    #[test]
    fn a_run_does_not_begin_in_the_room_of_a_program_past_its_share() {
        if !is_alone("heap::tests::a_run_does_not_begin_in_the_room_of_a_program_past_its_share") {
            return;
        }
        let first = share(1000 * MIB, Held::default());
        first.charge(first.addresses);
        let other = program();
        let waits = accepted(1000 * MIB);
        let room = ROOM - first.addresses - other.addresses - waits.addresses;
        other.charge(other.addresses + room + PIECE);
        STEPS.store(
            ((other.addresses + room) / PIECE + 1) as u64,
            Ordering::Relaxed,
        );
        thread::scope(|threads| {
            let run = threads.spawn(|| waits.take(&Arc::default(), || false, || ()).is_ok());
            while ENOUGH_BELOW.load(Ordering::Relaxed) == 0 {
                assert!(!run.is_finished(), "it has begun");
                thread::yield_now();
            }
            other.charge(other.addresses + room);
            wake();
            assert!(run.join().unwrap());
        });
    }

    /// A spare isolate, and a run that finds room only when V8 keeps nothing of it.
    fn spare_and_run_without_room() -> (spare::Spare, Claim) {
        empty_the_store();
        // This stays open always.
        let least = nobodys();
        let spare = spare::tests::ready_one();
        let run = accepted(200 * MIB);
        let others = ((ROOM - 200 * MIB - least) / PIECE) as u64;
        STEPS.fetch_add(others, Ordering::Relaxed);
        (spare, run)
    }

    /// How often the run of [`a_run_begins_when`] has looked whether it can begin.
    static LOOKS: AtomicUsize = AtomicUsize::new(0);

    /// `goes` is how the spare isolate goes, when the run has emptied V8's store and waits. V8 keeps some pages of it.
    fn a_run_begins_when(goes: impl FnOnce(spare::Spare)) {
        let (spare, waits) = spare_and_run_without_room();
        thread::scope(|threads| {
            let looks = || {
                LOOKS.fetch_add(1, Ordering::Relaxed);
                false
            };
            let run = threads.spawn(move || waits.take(&Arc::default(), looks, || ()).is_ok());
            // It has tried all it can.
            while ENOUGH_BELOW.load(Ordering::Relaxed) == 0 {
                thread::yield_now();
            }
            // Now it sleeps: it had the lock until then.
            drop(lock());
            LOOKS.store(0, Ordering::Relaxed);
            let before = crate::counts().isolates;
            goes(spare);
            assert!(run.join().unwrap());
            // It has emptied the store once more. V8 does so too, but many seconds later.
            assert_eq!(crate::counts().isolates - before, 1);
        });
    }

    #[test]
    fn a_run_begins_when_a_spare_isolate_is_gone_and_nothing_else_happens() {
        if !is_alone(
            "heap::tests::a_run_begins_when_a_spare_isolate_is_gone_and_nothing_else_happens",
        ) {
            return;
        }
        a_run_begins_when(|spare| assert!(spare.wait().is_none()));
    }

    #[test]
    fn a_run_begins_when_a_spare_isolate_goes_with_a_cancelled_run() {
        if !is_alone("heap::tests::a_run_begins_when_a_spare_isolate_goes_with_a_cancelled_run") {
            return;
        }
        // Such an end wakes nobody by itself.
        a_run_begins_when(crate::run::tests::cancelled_with);
    }

    /// It is gone after the run has emptied V8's store, and before it has looked what that gave.
    #[test]
    fn a_run_begins_if_a_spare_isolate_goes_while_it_makes_room() {
        if !is_alone("heap::tests::a_run_begins_if_a_spare_isolate_goes_while_it_makes_room") {
            return;
        }
        let (spare, run) = spare_and_run_without_room();
        THEN.set(Some(Box::new(|| assert!(spare.wait().is_none()))));
        let before = crate::counts().isolates;
        assert!(begins_without_sleep(&run));
        // It has emptied the store twice.
        assert_eq!(crate::counts().isolates - before, 2);
    }

    /// Says so to another thread of the test, also if the test fails on the way. Else that one would go on for ever.
    struct Over<'a>(&'a AtomicBool);

    impl Drop for Over<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    /// Whether it begins before it has to be woken. If it goes to sleep, it is cancelled.
    fn begins_without_sleep(run: &Claim) -> bool {
        let (is_over, sleeps) = (AtomicBool::new(false), AtomicBool::new(false));
        thread::scope(|threads| {
            let _over = Over(&is_over);
            threads.spawn(|| {
                while !is_over.load(Ordering::Relaxed) {
                    if ENOUGH_BELOW.load(Ordering::Relaxed) != 0 {
                        sleeps.store(true, Ordering::Relaxed);
                        wake();
                    }
                    thread::yield_now();
                }
            });
            let is_cancelled = || sleeps.load(Ordering::Relaxed);
            run.take(&Arc::default(), is_cancelled, || ()).is_ok()
        })
    }

    /// `then` is what happens to a run and its isolate when another run has emptied V8's store. The other one has room
    /// after that, but only if V8 keeps nothing. `ends`: 1 if the share goes, else 0.
    fn a_run_begins_if(
        then: impl FnOnce(v8::OwnedIsolate, Inside, Rc<Share>) + 'static,
        ends: usize,
    ) {
        crate::engine::start(crate::engine::abort);
        empty_the_store();
        // This stays open always.
        let least = nobodys();
        let other = share(Limits::MIN_HEAP_BYTES, Held::default());
        let inside = other.enter();
        let room = Room::make(&other, || false);
        let isolate = counts::isolate(v8::CreateParams::default());
        drop(room);
        let run = accepted(200 * MIB);
        let taken = lock().taken - ends * other.addresses;
        let others = ((ROOM - 200 * MIB - taken - least) / PIECE) as u64;
        // Too much is open at first, or the run would not empty the store at all. More than the other one is charged for its
        // isolate and has not opened.
        let too_much = (2 * NEW_ISOLATE / PIECE) as u64;
        STEPS.fetch_add(others + too_much, Ordering::Relaxed);
        THEN.set(Some(Box::new(move || {
            STEPS.fetch_sub(too_much, Ordering::Relaxed);
            then(isolate, inside, other);
        })));
        assert!(begins_without_sleep(&run));
        assert!(THEN.take().is_none(), "it has not emptied the store");
    }

    #[test]
    fn a_run_begins_if_another_ends_while_it_makes_room() {
        if !is_alone("heap::tests::a_run_begins_if_another_ends_while_it_makes_room") {
            return;
        }
        a_run_begins_if(
            |isolate, inside, share| {
                // In the order of a run.
                drop(isolate);
                drop(inside);
                drop(share);
            },
            1,
        );
    }

    /// As after a collection of garbage: V8 has pages of the program, and the share stays.
    #[test]
    fn a_run_begins_if_another_gives_pages_back_while_it_makes_room() {
        if !is_alone("heap::tests::a_run_begins_if_another_gives_pages_back_while_it_makes_room") {
            return;
        }
        a_run_begins_if(
            |isolate, inside, share| {
                drop(isolate);
                share.charge(0);
                // They stay until the test is over.
                std::mem::forget((inside, share));
            },
            0,
        );
    }

    /// Or each would find the store empty, and leave the pages of its own isolate beside those of the others.
    #[test]
    fn however_many_empty_the_store_v8_keeps_the_pages_of_one_isolate() {
        if !is_alone("heap::tests::however_many_empty_the_store_v8_keeps_the_pages_of_one_isolate")
        {
            return;
        }
        crate::engine::start(crate::engine::abort);
        empty_the_store();
        let least = nobodys();
        for is_worn_out in [false, true] {
            if is_worn_out {
                // Its programs may go on for long.
                leave(|| ());
            }
            for _ in 0..20 {
                thread::scope(|threads| {
                    for _ in 0..4 {
                        threads.spawn(empty_the_store);
                    }
                });
                assert_eq!(nobodys(), least, "worn out: {is_worn_out}");
            }
        }
    }

    /// How often somebody went to sleep in [`wait_until_it_is_said`].
    pub(crate) static WAIT_TO_BE_SAID: AtomicUsize = AtomicUsize::new(0);

    /// How often somebody went to sleep in [`Emptying::begin`].
    pub(super) static WAIT_TO_EMPTY: AtomicUsize = AtomicUsize::new(0);

    /// The same in [`InPlace::begin`].
    pub(super) static WAIT_TO_COLLECT: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn who_waits_to_empty_the_store_goes_on_when_a_thread_is_lost() {
        if !is_alone("heap::tests::who_waits_to_empty_the_store_goes_on_when_a_thread_is_lost") {
            return;
        }
        // A lost thread keeps it.
        std::mem::forget(Emptying::begin());
        let waits = thread::spawn(|| drop(Emptying::begin()));
        while WAIT_TO_EMPTY.load(Ordering::Relaxed) == 0 {
            assert!(!waits.is_finished(), "it has not waited");
            thread::yield_now();
        }
        leave_with_a_lost_thread(|| ());
        waits.join().unwrap();
    }

    /// `begins` is a run that needs V8's store empty to begin, and says whether it could. A thread is lost while it waits to
    /// empty it. It must stay out of V8 then, where it could wait for a lock of that thread, and must not end before the
    /// service knows that the process is leaving.
    fn has_not_begun_if_a_thread_is_lost(
        begins: impl FnOnce(&dyn Fn() -> bool) -> bool + Send + 'static,
    ) {
        // A lost thread keeps it.
        std::mem::forget(Emptying::begin());
        let before = counts::counts().isolates;
        let looks = Arc::new(AtomicUsize::new(0));
        let look = {
            let looks = looks.clone();
            move || {
                looks.fetch_add(1, Ordering::Relaxed);
                false
            }
        };
        let run = thread::spawn(move || begins(&look));
        while WAIT_TO_EMPTY.load(Ordering::Relaxed) == 0 {
            assert!(!run.is_finished(), "it did not need that");
            thread::yield_now();
        }
        let (says, may_be_said) = std::sync::mpsc::channel::<()>();
        thread::spawn(|| leave_with_a_lost_thread(move || may_be_said.recv().unwrap()));
        while lock().leaving == Leaving::No {
            thread::yield_now();
        }
        // The first of these looks may have come before the loss.
        let looked = looks.load(Ordering::Relaxed);
        while looks.load(Ordering::Relaxed) < looked + 3 {
            assert!(!run.is_finished(), "it did not wait for that");
            wake();
            thread::yield_now();
        }
        says.send(()).unwrap();
        assert!(!run.join().unwrap(), "it has begun");
        assert_eq!(counts::counts().isolates, before);
    }

    #[test]
    fn a_run_without_a_place_stays_out_of_v8_once_a_thread_is_lost() {
        if !is_alone("heap::tests::a_run_without_a_place_stays_out_of_v8_once_a_thread_is_lost") {
            return;
        }
        let (_claim, _program) = running(64 * MIB);
        leave_pieces_of(1000 * MIB);
        has_not_begun_if_a_thread_is_lost(|look| {
            let run = limited_to(1024 * MIB);
            let begun = run.take(&Arc::default(), look, || ()).map(drop);
            assert_ne!(begun, Err(Refused::NoRoom));
            begun.is_ok()
        });
    }

    /// It has its share, and only the range is too full for its isolate.
    #[test]
    fn a_run_without_an_isolate_stays_out_of_v8_once_a_thread_is_lost() {
        if !is_alone("heap::tests::a_run_without_an_isolate_stays_out_of_v8_once_a_thread_is_lost")
        {
            return;
        }
        has_not_begun_if_a_thread_is_lost(|look| {
            let share = share(64 * MIB, Held::default());
            pretend_charged(4050 * MIB);
            let counted = || {
                let steps = STEPS.load(Ordering::Relaxed);
                (steps, CHARGED.load(Ordering::Relaxed))
            };
            let before = counted();
            let has_begun = Room::make(&share, look).is_some();
            assert_eq!(counted(), before);
            has_begun
        });
    }

    /// The program could be the lost one, and keep the lock that whoever asks it needs.
    #[test]
    fn a_run_without_room_asks_no_program_once_a_thread_is_lost() {
        if !is_alone("heap::tests::a_run_without_room_asks_no_program_once_a_thread_is_lost") {
            return;
        }
        let program = share(64 * MIB, Held::default());
        let mut isolate = counts::isolate(v8::CreateParams::default());
        program.run(&mut isolate);
        pretend_open(3900 * MIB);
        has_not_begun_if_a_thread_is_lost(|look| {
            let begun = limited_to(64 * MIB).take(&Arc::default(), look, || ());
            begun.is_ok()
        });
        assert!(lock().is_short(64 * MIB));
        assert_eq!(lock().asked, [0; 2]);
        drop(isolate);
    }

    /// It has an isolate made ahead. To take that down it goes into V8, where it could wait for a lock of a lost thread, and then
    /// nobody would hear that it has not begun.
    #[test]
    fn a_run_keeps_what_it_has_while_the_process_leaves() {
        if !is_alone("heap::tests::a_run_keeps_what_it_has_while_the_process_leaves") {
            return;
        }
        let (says, may_be_said) = std::sync::mpsc::channel::<()>();
        thread::spawn(|| leave(move || may_be_said.recv().unwrap()));
        while lock().leaving == Leaving::No {
            thread::yield_now();
        }
        let run = accepted(100 * MIB);
        let (looks, has_let_go) = (AtomicUsize::new(0), AtomicBool::new(false));
        let look = || {
            looks.fetch_add(1, Ordering::Relaxed);
            false
        };
        let let_go = || has_let_go.store(true, Ordering::Relaxed);
        thread::scope(|threads| {
            let begins = threads.spawn(|| run.take(&Arc::default(), look, let_go).map(drop));
            while looks.load(Ordering::Relaxed) < 3 {
                assert!(!begins.is_finished(), "it did not wait for that");
                wake();
                thread::yield_now();
            }
            says.send(()).unwrap();
            assert_eq!(begins.join().unwrap(), Err(Refused::NotBegun));
        });
        assert!(!has_let_go.into_inner());
    }

    /// The thread that [`is_freed`] looks at. 0: none.
    static WATCHED: AtomicUsize = AtomicUsize::new(0);
    static FREED_UNDER_THE_LOCK: AtomicUsize = AtomicUsize::new(0);

    fn this_thread() -> usize {
        // SAFETY: it has no conditions. It takes no memory, unlike a `thread_local` on macOS.
        unsafe { libc::pthread_self() as usize }
    }

    /// `free` was called on this thread.
    pub(crate) fn is_freed() {
        if WATCHED.load(Ordering::Relaxed) == this_thread() && HEAP.try_lock().is_err() {
            FREED_UNDER_THE_LOCK.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Or a lost thread that keeps the lock of `malloc` could keep this one too, see [`lock`]. The run was stopped before its code
    /// began, so nobody else has the handle of its isolate.
    #[test]
    fn a_share_gives_no_memory_back_under_the_lock() {
        if !is_alone("heap::tests::a_share_gives_no_memory_back_under_the_lock") {
            return;
        }
        let share = share(64 * MIB, Held::default());
        let mut isolate = counts::isolate(v8::CreateParams::default());
        share.run(&mut isolate);
        drop(isolate);
        WATCHED.store(this_thread(), Ordering::Relaxed);
        // It does see it.
        let heap = lock();
        drop(std::hint::black_box(Box::new(0)));
        drop(heap);
        assert_eq!(FREED_UNDER_THE_LOCK.swap(0, Ordering::Relaxed), 1);
        drop(share);
        assert_eq!(FREED_UNDER_THE_LOCK.load(Ordering::Relaxed), 0);
    }

    /// Whether nobody waits any more for what a lost thread may have.
    pub(crate) fn has_lost_a_thread() -> bool {
        lock().has_lost_a_thread
    }

    /// Whoever needs the room cannot ask a run for it that has the isolate and waits.
    #[test]
    fn a_run_lets_go_of_what_it_has_before_it_waits() {
        if !is_alone("heap::tests::a_run_lets_go_of_what_it_has_before_it_waits") {
            return;
        }
        let _hold = Hold::new();
        let run = accepted(100 * MIB);
        let (looks, has_let_go) = (AtomicUsize::new(0), AtomicBool::new(false));
        let is_over = AtomicBool::new(false);
        thread::scope(|threads| {
            let _over = Over(&is_over);
            // It cannot begin. The third time it looks it is cancelled.
            threads.spawn(|| {
                while !is_over.load(Ordering::Relaxed) {
                    wake();
                    thread::yield_now();
                }
            });
            let is_cancelled = || looks.fetch_add(1, Ordering::Relaxed) == 2;
            let let_go = || has_let_go.store(true, Ordering::Relaxed);
            let begun = run.take(&Arc::default(), is_cancelled, let_go).map(drop);
            assert_eq!(begun, Err(Refused::NotBegun));
        });
        assert!(has_let_go.into_inner());
    }

    /// Lost while it holds the lock, a program would keep it. This can fail on macOS only.
    #[test]
    fn a_program_that_wakes_the_runs_that_wait_takes_no_memory() {
        if !is_alone("heap::tests::a_program_that_wakes_the_runs_that_wait_takes_no_memory") {
            return;
        }
        // Its first use takes memory there too, but nobody has it then.
        drop(lock());
        // No run has waited yet.
        malloc::without_room(&Arc::default(), wake);
    }

    /// The one that was promised room does not close anything if V8 had pages for it.
    #[test]
    fn a_run_begins_when_an_isolate_no_run_waits_for_needs_its_room_no_more() {
        if !is_alone(
            "heap::tests::a_run_begins_when_an_isolate_no_run_waits_for_needs_its_room_no_more",
        ) {
            return;
        }
        START.store(RANGE_BYTES, Ordering::Relaxed);
        assert_eq!(may_open(RANGE_BYTES, ROOM - 2048 * MIB), Some(true));
        let room = Room::ahead(0).unwrap();
        let waits = accepted(2048 * MIB);
        thread::scope(|threads| {
            let run = threads.spawn(|| begins(&waits));
            while ENOUGH_BELOW.load(Ordering::Relaxed) == 0 {
                thread::yield_now();
            }
            drop(room);
            assert_eq!(run.join().unwrap(), Ok(()));
        });
    }

    /// It had more than its share, and what is nobody's was as much without that. So the sum does not show that V8 keeps these
    /// pages now.
    #[test]
    fn a_run_that_waits_hears_of_what_a_program_gives_back() {
        if !is_alone("heap::tests::a_run_that_waits_hears_of_what_a_program_gives_back") {
            return;
        }
        empty_the_store();
        let least = nobodys();
        let other = share(64 * MIB, Held::default());
        let neighbour = share(64 * MIB, Held::default());
        neighbour.charge(10 * PIECE);
        // One piece too many for the run.
        let waits = accepted(2048 * MIB);
        let beyond = ROOM - other.addresses - neighbour.addresses - 2048 * MIB + PIECE;
        other.charge(other.addresses + beyond);
        let more = other.addresses + 10 * PIECE + beyond - least;
        STEPS.fetch_add((more / PIECE) as u64, Ordering::Relaxed);
        assert_eq!(nobodys(), beyond);
        thread::scope(|threads| {
            let looks = || {
                LOOKS.fetch_add(1, Ordering::Relaxed);
                false
            };
            let run = threads.spawn(move || waits.take(&Arc::default(), looks, || ()).is_ok());
            while ENOUGH_BELOW.load(Ordering::Relaxed) == 0 {
                thread::yield_now();
            }
            // Now it sleeps: it had the lock until then.
            drop(lock());
            let before = counts::counts().isolates;
            let looks_again = || {
                assert_eq!(nobodys(), beyond);
                LOOKS.store(0, Ordering::Relaxed);
                wake();
                while LOOKS.load(Ordering::Relaxed) == 0 {
                    thread::yield_now();
                }
                // It has looked, and either sleeps again or empties the store.
                drop(lock());
            };
            // V8 has closed what this one gave back, as it does with large objects. So the store has nothing more. Without that a
            // neighbour could keep the run busy with each of its collections.
            neighbour.charge(9 * PIECE);
            STEPS.fetch_sub(1, Ordering::Relaxed);
            looks_again();
            assert_eq!(counts::counts().isolates, before);
            other.charge(other.addresses + beyond - PIECE);
            looks_again();
            STEPS.fetch_sub(1, Ordering::Relaxed);
            wake();
            assert!(run.join().unwrap());
            assert_eq!(counts::counts().isolates - before, 1);
        });
    }

    /// V8 had opened pages for the program that nobody had counted yet. So as much is nobody's before its end as after it, but now V8
    /// keeps them, and nobody else is there who could make it close them.
    #[test]
    fn a_run_that_waits_hears_that_an_isolate_is_gone() {
        if !is_alone("heap::tests::a_run_that_waits_hears_that_an_isolate_is_gone") {
            return;
        }
        let (claim, program) = running(64 * MIB);
        program.charge(10 * PIECE);
        claim.release();
        let waits = accepted(2048 * MIB);
        // One piece too many for the run, also without the program.
        let open = ROOM - 2048 * MIB + PIECE;
        STEPS.store((open / PIECE + 10) as u64, Ordering::Relaxed);
        thread::scope(|threads| {
            let looks = || {
                LOOKS.fetch_add(1, Ordering::Relaxed);
                false
            };
            let run = threads.spawn(move || waits.take(&Arc::default(), looks, || ()).is_ok());
            while ENOUGH_BELOW.load(Ordering::Relaxed) == 0 {
                thread::yield_now();
            }
            // Now it sleeps: it had the lock until then.
            drop(lock());
            let before = counts::counts().isolates;
            LOOKS.store(0, Ordering::Relaxed);
            STEPS.fetch_sub(10, Ordering::Relaxed);
            drop(program);
            let left = nobodys();
            while LOOKS.load(Ordering::Relaxed) == 0 {
                thread::yield_now();
            }
            // It has looked, and either sleeps again or empties the store.
            drop(lock());
            STEPS.fetch_sub(1, Ordering::Relaxed);
            wake();
            assert!(run.join().unwrap());
            assert_eq!(left, open);
            assert_eq!(counts::counts().isolates - before, 1);
        });
    }

    /// Each time there would be an isolate for nothing beside a program that goes on.
    #[test]
    fn a_run_that_waits_does_not_try_again_whenever_others_come_and_go() {
        if !is_alone("heap::tests::a_run_that_waits_does_not_try_again_whenever_others_come_and_go")
        {
            return;
        }
        empty_the_store();
        let waits = accepted(2048 * MIB);
        let others = [(); 2].map(|()| accepted(64 * MIB));
        // One piece too many for the one that waits.
        let open = ROOM - 2048 * MIB + PIECE;
        STEPS.store((open / PIECE) as u64, Ordering::Relaxed);
        thread::scope(|threads| {
            let run = threads.spawn(move || {
                let taken = waits.take(&Arc::default(), || false, || ());
                taken.map(drop)
            });
            while ENOUGH_BELOW.load(Ordering::Relaxed) == 0 {
                thread::yield_now();
            }
            // Now it sleeps: it had the lock until then.
            drop(lock());
            let before = counts::counts().isolates;
            let begin = |claim: &Claim| claim.take(&Arc::default(), || false, || ()).unwrap();
            let stays = begin(&others[0]);
            drop(begin(&others[1]));
            let left = nobodys();
            // It was woken each time, and has waited beside the one that stays for as long as it may.
            assert_eq!(run.join().unwrap(), Err(Refused::NoRoom));
            assert_eq!((left, counts::counts().isolates), (open, before));
            drop(stays);
        });
    }

    /// It could wait for ever for those that end after it has come, one after another.
    #[test]
    fn a_run_waits_only_for_isolates_of_runs_that_had_ended_before() {
        if !is_alone("heap::tests::a_run_waits_only_for_isolates_of_runs_that_had_ended_before") {
            return;
        }
        let (_goes_on, program) = running(64 * MIB);
        let (first, ended_before) = running(1024 * MIB);
        first.release();
        let run = accepted(2560 * MIB);
        thread::scope(|threads| {
            let run = threads.spawn(|| begins(&run));
            for _ in 0..10_000 {
                assert!(!run.is_finished());
                thread::yield_now();
            }
            drop(ended_before);
            assert_eq!(run.join().unwrap(), Ok(()));
        });
        drop(run);
        let (second, ends_later) = running(1024 * MIB);
        let left = SHARED_HEAP_BYTES - program.addresses - ends_later.addresses;
        assert!(program.hold(program.addresses + PIECE));
        let run = accepted(left);
        second.release();
        assert_eq!(begins(&run), Err(Refused::NoRoom));
        assert_eq!(counts::counts().waits_in_vain, 1);
    }

    /// Else a run would be sent away for what a program took after it had come.
    #[test]
    fn what_a_run_waits_for_goes_to_no_program() {
        if !is_alone("heap::tests::what_a_run_waits_for_goes_to_no_program") {
            return;
        }
        let first = program();
        let (_claim, second) = running(64 * MIB);
        let left = SHARED_HEAP_BYTES - 2 * first.addresses;
        assert!(first.hold(first.addresses + 2 * PIECE));
        let waits = accepted(left);
        assert!(!second.hold(second.addresses + PIECE));
        // One that is being stopped gets it. Else its thread would be lost.
        second.account.stop();
        assert!(second.hold(second.addresses + PIECE));
        assert!(second.hold(second.addresses - PIECE));
        drop(first);
        assert_eq!(begins(&waits), Ok(()));
        // Now the rest goes to whoever needs it.
        let third = program();
        assert!(third.hold(third.addresses + PIECE));
        drop((second, third));
        let heap = lock();
        assert_eq!((heap.awaited, heap.taken), (0, 0));
    }

    /// The thread of an ended run is still busy. If it does not come back, the process has to end, and whoever had begun
    /// would be lost with it.
    #[test]
    fn a_run_waits_for_the_busy_thread_of_one_that_ended_before() {
        if !is_alone("heap::tests::a_run_waits_for_the_busy_thread_of_one_that_ended_before") {
            return;
        }
        let hold = Hold::new();
        let (first, second) = (accepted(100 * MIB), accepted(100 * MIB));
        assert!(lock().is_held(first.turn));
        // One that is cancelled need not wait.
        let cancelled = first.take(&Arc::default(), || true, || ()).map(drop);
        assert_eq!(cancelled, Err(Refused::NotBegun));
        thread::scope(|threads| {
            let run = threads.spawn(|| begins(&second));
            for _ in 0..10_000 {
                assert!(!run.is_finished());
                thread::yield_now();
            }
            drop(hold);
            assert_eq!(run.join().unwrap(), Ok(()));
        });
        // The process ends because of a third one.
        let (_hold, third) = (Hold::new(), accepted(100 * MIB));
        leave(|| {});
        assert_eq!(begins(&third), Err(Refused::NotBegun));
    }

    #[test]
    fn a_run_does_not_wait_for_those_accepted_after_it() {
        if !is_alone("heap::tests::a_run_does_not_wait_for_those_accepted_after_it") {
            return;
        }
        let run = accepted(100 * MIB);
        let _later = Hold::new();
        assert_eq!(begins(&run), Ok(()));
    }

    #[test]
    fn a_run_that_never_began_keeps_no_place() {
        if !is_alone("heap::tests::a_run_that_never_began_keeps_no_place") {
            return;
        }
        let large = || Claim::new(2048 * MIB, Held::default()).unwrap();
        // It got no thread.
        drop(large());
        // Its limits were too small, and somebody still has its `Run`.
        let refused = large();
        refused.release();
        // Else those who run would go on leaving room for a run that is not to come.
        {
            let heap = lock();
            assert_eq!((heap.awaited, heap.claimed), (0, 0));
        }
        assert_eq!(begins(&large()), Ok(()));
    }

    /// V8 can be refused more room in place, and then find by itself that a new piece does not fit either.
    /// What it announces after that is about the heap.
    #[test]
    fn a_piece_v8_no_longer_asks_for_is_forgotten() {
        if !is_alone("heap::tests::a_piece_v8_no_longer_asks_for_is_forgotten") {
            return;
        }
        let program = program();
        assert!(!program.may_open(200 * MIB));
        program.collecting();
        assert!(!program.is_last_try());
    }

    /// The range is full of pages that belong to nobody. V8 finds no place there, does not ask us, and lets those
    /// pages go only at the end. The program is far from its limit.
    #[test]
    fn a_piece_that_finds_no_place_is_not_about_the_heap() {
        if !is_alone("heap::tests::a_piece_that_finds_no_place_is_not_about_the_heap") {
            return;
        }
        let program = program();
        program.known_bytes.set(20 * MIB);
        assert!(!program.is_full(60 * MIB));
        // Nor the next time.
        assert!(!program.is_full(60 * MIB));
        // A small object that does not fit is about the heap, the first time too.
        drop(program);
        let other = self::program();
        other.known_bytes.set(60 * MIB - PIECE);
        assert!(other.is_full(60 * MIB));
    }

    /// V8 announces its end before it says for what. It has no other try, so a refusal would cost the thread.
    #[test]
    fn a_piece_past_the_limit_at_the_end_stops_the_program_and_is_there() {
        if !is_alone(
            "heap::tests::a_piece_past_the_limit_at_the_end_stops_the_program_and_is_there",
        ) {
            return;
        }
        let program = program();
        assert!(!program.may_open(200 * MIB));
        assert!(!program.is_full(56 * MIB));
        assert!(program.may_open(200 * MIB));
        assert!(program.account.is_over());
    }

    /// As if a count had found that the program has so much.
    fn finds(program: &Share, addresses: usize) {
        program.known_bytes.set(addresses);
        program.known_addresses.set(addresses);
        program.since.set(0);
        program.charge(addresses);
        program.hold(0);
    }

    /// As if so much were open beside what the shares are charged for that they leave `left` free.
    fn leave_free(left: usize) {
        let open = CHARGED.load(Ordering::Relaxed) + ROOM - lock().taken - left;
        STEPS.store((open / PIECE) as u64, Ordering::Relaxed);
    }

    /// Two programs that are stopped at the end of their shares. The other shares take the rest.
    fn two_that_stop() -> ([Rc<Share>; 2], Rc<Share>) {
        let (both, rest) = two_that_run();
        both.iter().for_each(|program| program.account.stop());
        (both, rest)
    }

    /// The same, and nobody has told them to stop.
    fn two_that_run() -> ([Rc<Share>; 2], Rc<Share>) {
        let both = [(); 2].map(|()| share(128 * MIB, Held::default()));
        let rest = SHARED_HEAP_BYTES - 2 * both[0].addresses - HEAP_CUSHION;
        let rest = share(rest, Held::default());
        for program in &both {
            finds(program, program.addresses);
        }
        (both, rest)
    }

    /// The few steps that it gets whoever has the room.
    fn takes_its_few_steps(program: &Share) -> bool {
        (0..4).all(|_| program.may_open(PIECE)) && !asks(program, PIECE)
    }

    /// As V8 does: if it is refused it collects all garbage and asks a last time.
    fn asks(program: &Share, len: usize) -> bool {
        program.may_open(len) || {
            program.refusal.last_try();
            program.may_open(len)
        }
    }

    /// What it needs may be there once V8 has collected all garbage. Nobody else has to do with less for it then.
    #[test]
    fn room_to_stop_is_only_for_the_last_try() {
        if !is_alone("heap::tests::room_to_stop_is_only_for_the_last_try") {
            return;
        }
        let (both, _rest) = two_that_stop();
        let program = &both[0];
        for _ in 0..2 {
            for _ in 0..3 {
                assert!(!program.may_open(2 * PIECE));
            }
            assert!(asks(program, 2 * PIECE));
        }
    }

    /// V8 makes an object longer in place, and the new end is in the step that it has.
    #[test]
    fn what_opens_nothing_costs_a_stopped_program_none_of_its_few_steps() {
        if !is_alone(
            "heap::tests::what_opens_nothing_costs_a_stopped_program_none_of_its_few_steps",
        ) {
            return;
        }
        let (both, _rest) = two_that_stop();
        let program = &both[0];
        finds(program, program.addresses + PIECE);
        // Not even the range has room.
        leave_free(0);
        STEPS.fetch_add(1, Ordering::Relaxed);
        assert!((0..10).all(|_| program.may_open(0)));
        leave_free(LEFT_BY_THE_STOPPED);
        assert!(takes_its_few_steps(program));
    }

    #[test]
    fn a_step_that_the_range_has_no_room_for_is_none_of_the_few() {
        if !is_alone("heap::tests::a_step_that_the_range_has_no_room_for_is_none_of_the_few") {
            return;
        }
        let (both, _rest) = two_that_stop();
        let program = &both[0];
        STEPS.store((ROOM / PIECE) as u64, Ordering::Relaxed);
        assert!((0..10).all(|_| !program.may_open(PIECE)));
        leave_free(LEFT_BY_THE_STOPPED);
        assert!(takes_its_few_steps(program));
    }

    /// V8 asks several times for each piece, and only [`AFTER_STOP`] is left for pages.
    #[test]
    fn what_a_stopped_program_is_refused_counts_for_nothing() {
        if !is_alone("heap::tests::what_a_stopped_program_is_refused_counts_for_nothing") {
            return;
        }
        let (both, _rest) = two_that_stop();
        let program = &both[0];
        STEPS.store((ROOM / PIECE) as u64, Ordering::Relaxed);
        assert!((0..=AFTER_STOP / PIECE).all(|_| !program.may_open(PIECE)));
        assert!(program.may_open(0));
        leave_free(LEFT_BY_THE_STOPPED);
        assert!(takes_its_few_steps(program));
    }

    /// What it has freed it does not get again: its thread may go on for long inside of one call.
    #[test]
    fn a_stopped_program_gets_room_to_stop_once() {
        if !is_alone("heap::tests::a_stopped_program_gets_room_to_stop_once") {
            return;
        }
        let (both, _rest) = two_that_stop();
        let program = &both[0];
        let has = program.addresses;
        // With a megabyte left of its share, which does not count.
        finds(program, has - MIB);
        assert!(!asks(program, TO_STOP + MIB + PIECE), "too much");
        assert!(asks(program, MIB + 5 * MIB));
        assert!(!asks(program, 12 * MIB));
        assert!(asks(program, 11 * MIB));
        assert!(!asks(program, 2 * PIECE), "that was all");
        assert!(takes_its_few_steps(program));
        for _ in 0..3 {
            finds(program, 0);
            assert!(program.may_open(has));
            assert!(!asks(program, PIECE));
        }
    }

    #[test]
    fn only_a_stopped_program_gets_room_to_stop() {
        if !is_alone("heap::tests::only_a_stopped_program_gets_room_to_stop") {
            return;
        }
        let program = program();
        let _rest = share(
            SHARED_HEAP_BYTES - program.addresses - HEAP_CUSHION,
            Held::default(),
        );
        finds(&program, program.addresses);
        // It has garbage enough to be far from its limit.
        program.known_bytes.set(0);
        let tenth = program.addresses / 10 / PIECE * PIECE;
        assert!(!asks(&program, PIECE));
        program.account.stop();
        assert!(!asks(&program, tenth + PIECE), "its share is small");
        assert!(asks(&program, tenth));
    }

    #[test]
    fn room_to_stop_is_only_what_the_shares_leave_free() {
        if !is_alone("heap::tests::room_to_stop_is_only_what_the_shares_leave_free") {
            return;
        }
        let (both, _rest) = two_that_stop();
        // It has a megabyte left of its share, and that does not count.
        finds(&both[0], both[0].addresses - MIB);
        leave_free(LEFT_BY_THE_STOPPED + TO_STOP - PIECE);
        assert!(!asks(&both[0], MIB + TO_STOP));
        assert!(asks(&both[0], MIB + TO_STOP - PIECE));
        assert!(!asks(&both[1], 2 * PIECE), "that was all");
        assert!(takes_its_few_steps(&both[1]));
    }

    /// As V8 does when it has come to its limit: it announces its last try before it asks.
    fn asks_in_its_turn(program: &Share, len: usize) -> bool {
        program.gets_room_to_stop(0, false);
        asks(program, len)
    }

    /// It gets all that no share needs, and the next one has to wait until it is gone. A neighbour finds its whole share meanwhile.
    #[test]
    fn one_at_a_time_gets_far_more_than_its_share_to_stop() {
        if !is_alone("heap::tests::one_at_a_time_gets_far_more_than_its_share_to_stop") {
            return;
        }
        let (both, rest) = two_that_stop();
        let [first, second] = both;
        STEPS.store(
            (CHARGED.load(Ordering::Relaxed) / PIECE) as u64,
            Ordering::Relaxed,
        );
        second.time_to_wait_to_stop.set(Duration::ZERO);
        assert!(!asks_in_its_turn(&first, TO_STOP_ALONE + PIECE), "too much");
        // In pieces too, and small ones count.
        assert!(asks_in_its_turn(&first, PIECE));
        assert!(asks_in_its_turn(&first, TO_STOP_ALONE - 11 * PIECE));
        assert!(!asks_in_its_turn(&second, 11 * PIECE), "not its turn");
        assert!(asks_in_its_turn(&first, 10 * PIECE));
        assert!(!asks_in_its_turn(&first, 5 * PIECE), "that was all");
        assert!((0..rest.addresses / PIECE).all(|_| rest.may_open(PIECE)));

        // The isolate of the first is gone, and what it had is closed.
        STEPS.fetch_sub(
            ((first.addresses + TO_STOP_ALONE) / PIECE) as u64,
            Ordering::Relaxed,
        );
        drop(first);
        assert!(asks_in_its_turn(&second, TO_STOP_ALONE));
    }

    /// Its turn is over, and what it has is still there. So the next one has the turn, and no room.
    #[test]
    fn a_lost_thread_keeps_the_room_and_not_the_turn() {
        if !is_alone("heap::tests::a_lost_thread_keeps_the_room_and_not_the_turn") {
            return;
        }
        let ([first, second], rest) = two_that_stop();
        STEPS.store(
            (CHARGED.load(Ordering::Relaxed) / PIECE) as u64,
            Ordering::Relaxed,
        );
        assert!(asks_in_its_turn(&first, TO_STOP_ALONE));
        let inside = first.enter();
        this_thread_is_lost();
        drop(inside);
        second.gets_room_to_stop(0, false);
        assert!(to_stop::has_the_turn(second.slot));
        assert!(!asks(&second, 5 * PIECE));
        assert!((0..rest.addresses / PIECE).all(|_| rest.may_open(PIECE)));
    }

    /// Another one has the turn, and does not give it back.
    #[test]
    fn nobody_waits_for_a_turn_that_it_may_not_need() {
        if !is_alone("heap::tests::nobody_waits_for_a_turn_that_it_may_not_need") {
            return;
        }
        let waits = |program: &Share, limit, knows_how_much| {
            program.time_to_wait_to_stop.set(Duration::ZERO);
            let before = counts::counts().waits_to_stop;
            program.gets_room_to_stop(limit, knows_how_much);
            counts::counts().waits_to_stop > before
        };
        to_stop::tests::has_the_turn_for_long(SLOTS - 1);
        let program = share(128 * MIB, Held::default());
        finds(&program, program.addresses - 20 * MIB);
        let needs = |mib: usize| {
            program.refused.set(mib * MIB);
            waits(&program, 0, true)
        };
        assert!(!needs(20), "that is within its share");
        assert!(needs(21) && needs(36) && needs(276));

        // V8 does not say for how much.
        assert!(waits(&program, 0, false));
        HAS_THE_TURN.set(true);
        assert!(!waits(&program, 0, false), "others wait for it");
        HAS_THE_TURN.set(false);
        let other = share(64 * MIB, Held::default());
        other.account.javascript.fill_to_the_mark_for_tests();
        assert!(
            waits(&program, RANGE_BYTES, false),
            "there is room for code"
        );
        other.account.javascript.fill_for_tests();
        assert!(!waits(&program, RANGE_BYTES, false), "it may be for code");
        to_stop::is_over(SLOTS - 1);
        program.gets_room_to_stop(RANGE_BYTES, false);
        assert!(!to_stop::has_the_turn(program.slot), "nor does it take one");
        to_stop::tests::has_the_turn_for_long(SLOTS - 1);
        assert!(waits(&program, 0, false), "its heap is full");
        program.account.stop();
        assert!(!waits(&program, 0, false), "its time to stop runs");
    }

    /// However much the shares leave: other runs can take that before the program asks for it.
    #[test]
    fn a_large_isolate_ahead_goes_for_every_turn() {
        if !is_alone("heap::tests::a_large_isolate_ahead_goes_for_every_turn") {
            return;
        }
        spare::keep_a_spare(|_| {});
        let ahead = spare::reserve_for_the_first().unwrap();
        spare::tests::its_state_is_large();
        let program = share(128 * MIB, Held::default());
        finds(&program, program.addresses);
        let open = CHARGED.load(Ordering::Relaxed) + 160 * MIB;
        STEPS.store((open / PIECE) as u64, Ordering::Relaxed);
        let has_returned = AtomicBool::new(false);
        thread::scope(|threads| {
            threads.spawn(|| {
                // If it goes before that, there is nothing to wait for.
                while spare::tests::WAITS.load(Ordering::Relaxed) == 0 {
                    assert!(!has_returned.load(Ordering::Relaxed), "it did not wait");
                    thread::yield_now();
                }
                STEPS.fetch_sub((160 * MIB / PIECE) as u64, Ordering::Relaxed);
                drop(ahead);
            });
            program.gets_room_to_stop(0, false);
            has_returned.store(true, Ordering::Relaxed);
        });
        let rest = SHARED_HEAP_BYTES - lock().taken - HEAP_CUSHION;
        let _rest = share(rest, Held::default());
        program.account.stop();
        assert!(asks(&program, 200 * MIB));
    }

    /// Else every program that fills its heap would cost the next run its isolate.
    #[test]
    fn a_small_isolate_ahead_is_made_and_stays_in_the_turn_of_a_program() {
        if !is_alone(
            "heap::tests::a_small_isolate_ahead_is_made_and_stays_in_the_turn_of_a_program",
        ) {
            return;
        }
        spare::keep_a_spare(|_| {});
        let _ahead = spare::reserve_for_the_first().unwrap();
        let ([program, _], _rest) = two_that_stop();
        program.gets_room_to_stop(0, false);
        assert!(to_stop::has_the_turn(program.slot));
        assert!(!spare::is_going());
        let ahead = |addresses| {
            let _room = Room::ahead_if(steps_for_isolate(addresses), 0, |_| true)?;
            Some(())
        };
        for (addresses, is_large) in [(0, false), (16 * MIB, false), (16 * MIB + PIECE, true)] {
            let state = Held {
                bytes: 0,
                addresses,
            };
            assert_eq!(is_large_ahead(state), is_large);
            assert_eq!(ahead(addresses).is_none(), is_large);
        }
        // Between two turns too: the next program would wait until all of it is loaded.
        to_stop::tests::waits_in_line(SLOTS - 1);
        to_stop::is_over(program.slot);
        assert!(ahead(16 * MIB).is_some() && ahead(16 * MIB + PIECE).is_none());
    }

    /// V8 can have given them pages that it had kept, which nobody has counted as theirs since. They can be past their shares with these, and that
    /// is no reason to stop them as long as nobody is short of room.
    #[test]
    fn neighbours_are_counted_for_a_program_that_may_not_find_enough() {
        if !is_alone("heap::tests::neighbours_are_counted_for_a_program_that_may_not_find_enough") {
            return;
        }
        let ([stops, _], neighbour) = two_that_stop();
        let _inside = neighbour.enter();
        let mut isolate = counts::isolate(v8::CreateParams::default());
        v8::scope!(let scope, &mut isolate);
        let context = counts::context(scope);
        neighbour.run(scope);
        let _scope = &mut v8::ContextScope::new(scope, context);
        let is_counted = |nobodys: usize| {
            let open = CHARGED.load(Ordering::Relaxed) + nobodys;
            STEPS.store((open / PIECE) as u64, Ordering::Relaxed);
            stops.gets_room_to_stop(0, false);
            let asked = lock().asked;
            assert_eq!(asked[Question::Count as usize], 0);
            asked[Question::Look as usize] == 1 << neighbour.slot
        };
        // V8 always has a little for itself, and a small isolate made ahead stays.
        assert!(!is_counted(LEFT_OPEN));
        assert!(is_counted(LEFT_OPEN + PIECE));
    }

    /// V8 empties its store when the last collections begin, and neighbours that collect meanwhile fill it again: also where all have room, that is
    /// room which the program may need now.
    #[test]
    fn the_store_is_emptied_once_more_before_the_last_try_of_a_turn() {
        if !is_alone("heap::tests::the_store_is_emptied_once_more_before_the_last_try_of_a_turn") {
            return;
        }
        let program = program();
        let _inside = program.enter();
        let mut isolate = counts::isolate(v8::CreateParams::default());
        v8::scope!(let scope, &mut isolate);
        let context = counts::context(scope);
        program.run(scope);
        let scope = &mut v8::ContextScope::new(scope, context);
        let is_emptied_after = |scope: &mut v8::Isolate, nobodys: usize, is_full: bool| {
            let open = CHARGED.load(Ordering::Relaxed) + nobodys;
            STEPS.store((open / PIECE) as u64, Ordering::Relaxed);
            let is_empty = Rc::new(Cell::new(false));
            let then = is_empty.clone();
            when_the_store_is_empty(move || then.set(true));
            let before = counts::counts().isolates;
            program.count(scope, is_full);
            // It takes an isolate each time.
            assert_eq!(
                counts::counts().isolates - before,
                u64::from(is_empty.get()) as _
            );
            is_empty.get()
        };
        let is_emptied = |scope: &mut v8::Isolate, nobodys| is_emptied_after(scope, nobodys, true);
        assert!(!is_emptied(scope, 100 * MIB));
        program.refusal.last_try();
        assert!(!is_emptied(scope, 100 * MIB), "it has no turn");
        program.gets_room_to_stop(0, false);
        assert!(!is_emptied(scope, LEFT_OPEN));
        assert!(is_emptied(scope, LEFT_OPEN + PIECE));
        // V8 has not collected all garbage for the last try yet.
        assert!(!is_emptied_after(scope, 100 * MIB, false));
        // Nor twice if all are short of room.
        assert!(is_emptied(scope, ROOM));

        // What programs have past their shares is nobody's too, and no reason to empty the store after each of its collections.
        let taken = std::mem::replace(&mut lock().taken, SHARED_HEAP_BYTES);
        finds(&program, program.addresses + 100 * MIB);
        lock().taken = taken;
        assert_eq!(program.beyond.get(), 100 * MIB);
        let is_too_much = |others: usize| {
            let open = CHARGED.load(Ordering::Relaxed) + 100 * MIB + others;
            STEPS.store((open / PIECE) as u64, Ordering::Relaxed);
            program.is_too_much_nobodys()
        };
        assert!(!is_too_much(LEFT_OPEN));
        assert!(is_too_much(LEFT_OPEN + PIECE));
        BEYOND.fetch_add(40 * MIB, Ordering::Relaxed);
        assert!(!is_too_much(40 * MIB + LEFT_OPEN));
        BEYOND.fetch_sub(40 * MIB, Ordering::Relaxed);
    }

    /// Others can need the turn to take machine code in the time that this one waits for another turn.
    #[test]
    fn whoever_waits_to_go_past_its_share_keeps_nobody_from_machine_code() {
        if !is_alone(
            "heap::tests::whoever_waits_to_go_past_its_share_keeps_nobody_from_machine_code",
        ) {
            return;
        }
        let [program, other] = [(); 2].map(|()| share(64 * MIB, Held::default()));
        other.account.javascript.fill_to_the_mark_for_tests();
        let takes = |share: &Share| code::wait_for_room(share.slot, &Cell::new(Duration::ZERO));
        assert!(takes(&program) && !takes(&other));
        to_stop::tests::has_the_turn_for_long(SLOTS - 1);
        program.time_to_wait_to_stop.set(Duration::ZERO);
        program.gets_room_to_stop(0, false);
        assert!(takes(&other));
    }

    /// V8 collects garbage before it asks, and a run can end by then. The next isolate for its state waits for the end of the turn.
    #[test]
    fn no_isolate_is_made_ahead_in_the_room_of_a_turn() {
        if !is_alone("heap::tests::no_isolate_is_made_ahead_in_the_room_of_a_turn") {
            return;
        }
        let ([program, _], _rest) = two_that_stop();
        STEPS.store(
            (CHARGED.load(Ordering::Relaxed) / PIECE) as u64,
            Ordering::Relaxed,
        );
        let ahead = || {
            Room::ahead_for_a_state(Held {
                bytes: 0,
                addresses: 64 * MIB,
            })
        };
        assert!(ahead().is_some());
        program.gets_room_to_stop(0, false);
        assert!(ahead().is_none());
        assert!(asks(&program, 200 * MIB));
        drop(program);
        STEPS.store(
            (CHARGED.load(Ordering::Relaxed) / PIECE) as u64,
            Ordering::Relaxed,
        );
        assert!(ahead().is_some());
    }

    /// The service hears first that nothing begins any more, and that can take a while. Until then the program has its share, but not its turn.
    #[test]
    fn a_turn_is_over_when_the_isolate_is_gone() {
        if !is_alone("heap::tests::a_turn_is_over_when_the_isolate_is_gone") {
            return;
        }
        let program = program();
        program.gets_room_to_stop(0, false);
        assert!(to_stop::has_the_turn(program.slot));
        program.has_no_isolate_any_more();
        assert!(!to_stop::has_the_turn(program.slot));
        drop(program);

        let ([first, second], _rest) = two_that_stop();
        STEPS.store(
            (CHARGED.load(Ordering::Relaxed) / PIECE) as u64,
            Ordering::Relaxed,
        );
        assert!(asks_in_its_turn(&first, 200 * MIB));
        STEPS.fetch_sub(
            ((first.addresses + 200 * MIB) / PIECE) as u64,
            Ordering::Relaxed,
        );
        first.has_no_isolate_any_more();
        assert!(
            asks_in_its_turn(&second, 200 * MIB),
            "it has no use of its turn"
        );
    }

    /// V8 empties its store for the program, and what is opened for that is not the program's.
    #[test]
    fn a_thread_that_is_lost_while_it_empties_the_store_loses_its_turn() {
        if !is_alone("heap::tests::a_thread_that_is_lost_while_it_empties_the_store_loses_its_turn")
        {
            return;
        }
        let program = program();
        let inside = program.enter();
        program.gets_room_to_stop(0, false);
        assert!(to_stop::has_the_turn(program.slot));
        let share = INSIDE.replace(ptr::null());
        this_thread_is_lost();
        INSIDE.set(share);
        assert!(!to_stop::has_the_turn(program.slot));
        drop(inside);
    }

    /// V8 has what it asked for, and what it does with that can take long.
    #[test]
    fn whoever_goes_on_with_a_piece_gives_back_its_turn_before_the_call_is_over() {
        if !is_alone(
            "heap::tests::whoever_goes_on_with_a_piece_gives_back_its_turn_before_the_call_is_over",
        ) {
            return;
        }
        let program = program();
        program.gets_room_to_stop(0, false);
        assert!(to_stop::has_the_turn(program.slot));
        assert!(program.may_open(20 * MIB));
        assert!(!to_stop::has_the_turn(program.slot));

        // V8 can be at its limit for want of room for machine code too.
        let code = code::tests::nearly_full();
        let inside = program.enter();
        program.gets_room_to_stop(0, false);
        assert!(code_opened(code, PIECE));
        assert!(!to_stop::has_the_turn(program.slot));
        drop(inside);

        program.gets_room_to_stop(0, false);
        program.account.stop();
        assert!(program.may_open(20 * MIB));
        assert!(
            to_stop::has_the_turn(program.slot),
            "it has not stopped yet"
        );
    }

    /// The program goes on, so others need not wait for it.
    #[test]
    fn whoever_goes_on_gives_back_its_turn() {
        if !is_alone("heap::tests::whoever_goes_on_gives_back_its_turn") {
            return;
        }
        let program = program();
        program.gets_room_to_stop(0, false);
        assert!(to_stop::has_the_turn(program.slot));
        program.account.stop();
        program.lowered();
        assert!(
            to_stop::has_the_turn(program.slot),
            "it has not stopped yet"
        );
        let goes_on = share(64 * MIB, Held::default());
        drop(program);
        goes_on.gets_room_to_stop(0, false);
        assert!(to_stop::has_the_turn(goes_on.slot));
        goes_on.lowered();
        assert!(!to_stop::has_the_turn(goes_on.slot));
    }

    #[test]
    fn a_neighbour_has_its_whole_share_beside_many_that_stop() {
        if !is_alone("heap::tests::a_neighbour_has_its_whole_share_beside_many_that_stop") {
            return;
        }
        // It sleeps, and nobody can take back what it has past its share.
        let sleeps = share(8 * MIB, Held::default());
        sleeps.charge(sleeps.addresses + 200 * MIB);
        let near = [(); 19].map(|()| share(128 * MIB, Held::default()));
        let rest = SHARED_HEAP_BYTES - lock().taken - HEAP_CUSHION;
        let neighbour = share(rest, Held::default());
        for program in &near {
            finds(program, program.addresses);
            program.account.stop();
        }
        let open = CHARGED.load(Ordering::Relaxed) + BEYOND.load(Ordering::Relaxed);
        STEPS.store((open / PIECE) as u64, Ordering::Relaxed);
        let got = near.iter().filter(|it| asks(it, TO_STOP)).count();
        assert_eq!(
            got,
            (ROOM - lock().taken - 200 * MIB - LEFT_BY_THE_STOPPED) / TO_STOP
        );
        assert!(got < near.len());
        assert!((0..neighbour.addresses / PIECE).all(|_| neighbour.may_open(PIECE)));
    }

    /// They take all they can get, one step each in turn, and the few that nobody is refused first.
    #[test]
    fn as_many_as_there_can_be_stop_and_leave_a_neighbour_its_share() {
        if !is_alone("heap::tests::as_many_as_there_can_be_stop_and_leave_a_neighbour_its_share") {
            return;
        }
        let near = [(); SLOTS - 1].map(|()| share(8 * MIB, Held::default()));
        let rest = SHARED_HEAP_BYTES - lock().taken - HEAP_CUSHION;
        let neighbour = share(rest, Held::default());
        for program in &near {
            finds(program, program.addresses);
            program.account.stop();
        }
        STEPS.store(
            (CHARGED.load(Ordering::Relaxed) / PIECE) as u64,
            Ordering::Relaxed,
        );
        while near.iter().filter(|it| asks(it, PIECE)).count() > 0 {}
        assert!((0..neighbour.addresses / PIECE).all(|_| neighbour.may_open(PIECE)));
    }

    /// Some of the shares is still free when they stop, but too little for what each asks for. A program that goes on takes that
    /// before they come to their few steps.
    #[test]
    fn room_to_stop_is_not_what_other_shares_can_still_get() {
        if !is_alone("heap::tests::room_to_stop_is_not_what_other_shares_can_still_get") {
            return;
        }
        const FREE: usize = 5 * MIB;
        let near = [(); SLOTS - 4].map(|()| share(8 * MIB, Held::default()));
        let neighbour = share(8 * MIB, Held::default());
        let rest = SHARED_HEAP_BYTES - lock().taken - HEAP_CUSHION - FREE;
        let grows = share(rest, Held::default());
        finds(&grows, grows.addresses);
        // They hold little, so it is far from its limit.
        grows.known_bytes.set(0);
        for program in &near {
            finds(program, program.addresses);
            program.account.stop();
        }
        STEPS.store(
            (CHARGED.load(Ordering::Relaxed) / PIECE) as u64,
            Ordering::Relaxed,
        );
        for program in &near {
            asks(program, FREE + 2 * PIECE);
        }
        // Beside all shares, and not only beside those taken yet.
        assert!(nobodys() <= ROOM - SHARED_HEAP_BYTES - LEFT_BY_THE_STOPPED);
        while grows.may_open(PIECE) {}
        assert_eq!(grows.more.get(), FREE);
        while near.iter().filter(|it| asks(it, PIECE)).count() > 0 {}
        assert!((0..neighbour.addresses / PIECE).all(|_| neighbour.may_open(PIECE)));
    }

    /// Nor for the few steps of others that got some too, as long as nothing counts twice: see [`LEFT_BY_THE_STOPPED`].
    #[test]
    fn many_that_stop_do_not_lose_each_other() {
        if !is_alone("heap::tests::many_that_stop_do_not_lose_each_other") {
            return;
        }
        let near = [(); 20].map(|()| share(112 * MIB, Held::default()));
        // Only its few steps are left when it asks.
        let last = share(128 * MIB, Held::default());
        let rest = SHARED_HEAP_BYTES - lock().taken - HEAP_CUSHION;
        let _neighbour = share(rest, Held::default());
        let all = || near.iter().chain([&last]);
        for program in all() {
            finds(program, program.addresses);
            program.account.stop();
            assert!(!program.goes_on_taking());
        }
        STEPS.store(
            (CHARGED.load(Ordering::Relaxed) / PIECE) as u64,
            Ordering::Relaxed,
        );
        let got = near.iter().filter(|it| asks(it, TO_STOP)).count();
        assert!(got > 1, "only {got} got room to stop");
        while near.iter().filter(|it| asks(it, PIECE)).count() > 0 {}
        assert!(last.may_open(PIECE));
        for program in all() {
            finds(program, program.known_addresses.get() + program.since.get());
        }
        assert_eq!(all().filter(|it| it.goes_on_taking()).count(), 0);
    }

    /// Whichever is there first. A stopped program can keep what it got for some seconds, while other runs end and begin.
    #[test]
    fn a_loaded_state_and_room_to_stop_leave_every_run_its_share() {
        if !is_alone("heap::tests::a_loaded_state_and_room_to_stop_leave_every_run_its_share") {
            return;
        }
        let loads = |addresses| {
            let state = Held {
                bytes: 0,
                addresses,
            };
            Room::ahead_for_a_state(state)
        };
        for is_loaded_first in [false, true] {
            let (both, rest) = two_that_stop();
            let own = CHARGED.load(Ordering::Relaxed) + READ_ONLY;
            STEPS.store((own / PIECE) as u64, Ordering::Relaxed);
            let bytes = rest.heap_bytes;
            let _loaded = if is_loaded_first {
                drop(rest);
                loads(MOST_AHEAD).unwrap()
            } else {
                assert!(asks(&both[0], TO_STOP));
                drop(rest);
                assert!(loads(MOST_AHEAD).is_none());
                loads(MOST_AHEAD - TO_STOP).unwrap()
            };
            // Another run begins, and all shares are taken again.
            let run = share(bytes, Held::default());
            assert_eq!(lock().taken, SHARED_HEAP_BYTES);
            assert!(!asks(&both[1], TO_STOP));
            assert!((0..run.addresses / PIECE).all(|_| run.may_open(PIECE)));
            STEPS.fetch_sub(
                STEPS.load(Ordering::Relaxed) & 0xffff_ffff,
                Ordering::Relaxed,
            );
        }
    }

    /// Nobody has taken anything since.
    #[test]
    fn who_gets_room_to_stop_is_not_lost_for_that() {
        if !is_alone("heap::tests::who_gets_room_to_stop_is_not_lost_for_that") {
            return;
        }
        let mut got = 0;
        for left in (0..160 * MIB).step_by(PIECE) {
            let (both, _rest) = two_that_stop();
            let program = &both[0];
            assert!(!program.goes_on_taking());
            leave_free(left);
            if asks(program, TO_STOP) {
                got += 1;
                finds(program, program.addresses + TO_STOP);
                assert!(!program.goes_on_taking(), "{} KiB were free", left / 1024);
            }
            // Else the next shares wait for room.
            STEPS.store(0, Ordering::Relaxed);
        }
        assert!(got > 0);
    }

    /// What is nobody's shows only in [`BEYOND`] here: a share is charged for more than is open.
    #[test]
    fn what_one_has_taken_to_stop_is_not_free_for_another() {
        if !is_alone("heap::tests::what_one_has_taken_to_stop_is_not_free_for_another") {
            return;
        }
        let (both, rest) = two_that_stop();
        rest.charge(rest.addresses + ROOM - SHARED_HEAP_BYTES - TO_STOP - LEFT_BY_THE_STOPPED);
        STEPS.store(0, Ordering::Relaxed);
        assert!(asks(&both[0], TO_STOP));
        assert!(!asks(&both[1], 2 * PIECE));
    }

    /// Each time there is room for one.
    #[test]
    fn two_that_ask_at_once_do_not_get_the_same_room() {
        if !is_alone("heap::tests::two_that_ask_at_once_do_not_get_the_same_room") {
            return;
        }
        let rest = share(
            SHARED_HEAP_BYTES - 2 * (128 * MIB + HEAP_CUSHION) - HEAP_CUSHION,
            Held::default(),
        );
        rest.charge(rest.addresses + ROOM - SHARED_HEAP_BYTES - TO_STOP - LEFT_BY_THE_STOPPED);
        const ROUNDS: usize = 200;
        let (here, got) = (AtomicUsize::new(0), AtomicUsize::new(0));
        // Both leave this in the same moment. One that slept would come late.
        let meet = |times: usize| {
            here.fetch_add(1, Ordering::SeqCst);
            while here.load(Ordering::SeqCst) < 2 * times {
                thread::yield_now();
            }
        };
        let ask = || {
            let program = share(128 * MIB, Held::default());
            program.account.stop();
            for round in 0..ROUNDS {
                finds(&program, program.addresses);
                program.left_to_stop.set(TO_STOP);
                STEPS.store(0, Ordering::Relaxed);
                program.refusal.last_try();
                meet(3 * round + 1);
                got.fetch_add(program.may_open(TO_STOP).into(), Ordering::Relaxed);
                meet(3 * round + 2);
                assert_eq!(got.load(Ordering::Relaxed), round + 1);
                meet(3 * round + 3);
            }
        };
        thread::scope(|threads| {
            [(); 2]
                .map(|()| threads.spawn(ask))
                .map(|it| it.join().unwrap())
        });
    }

    #[test]
    fn only_a_stopped_program_that_goes_on_past_its_share_is_lost_for_the_others() {
        if !is_alone(
            "heap::tests::only_a_stopped_program_that_goes_on_past_its_share_is_lost_for_the_others",
        ) {
            return;
        }
        let program = program();
        let share = program.addresses;
        // Whether it is lost if it has `own` now, and the others have opened all but `left` of what is not its share.
        let is_lost = |own: usize, left: usize| {
            program.known_addresses.set(own);
            program.charge(own);
            let open = own.min(share) + ROOM - share - left;
            STEPS.store((open / PIECE) as u64, Ordering::Relaxed);
            program.goes_on_taking()
        };
        let (enough, short) = (HEAP_CUSHION, HEAP_CUSHION - PIECE);
        assert!(!is_lost(share + PIECE, short));
        assert!(!is_lost(share + 2 * PIECE, short), "nobody has stopped it");
        program.account.stop();
        assert!(!is_lost(share + PIECE, short), "it may be about to stop");
        assert!(!is_lost(share + PIECE, short), "it takes no more");
        assert!(
            !is_lost(share + 2 * PIECE, enough),
            "the others have theirs"
        );
        assert!(is_lost(share + 2 * PIECE, short));

        STEPS.store(0, Ordering::Relaxed);
        let program = self::program();
        program.account.stop();
        program.known_addresses.set(PIECE);
        assert!(!program.goes_on_taking());
        program.known_addresses.set(program.addresses);
        STEPS.store((RANGE_BYTES / PIECE) as u64, Ordering::Relaxed);
        assert!(!program.goes_on_taking(), "it has no more than its share");
    }

    /// 61 MiB more that stay alive.
    fn fill(scope: &mut v8::PinScope<'_, '_>) {
        run(
            scope,
            "globalThis.all ??= [];
            for (let i = 0; i < 8000; i++) all.push(new Array(1000).fill(1.5));",
        );
    }

    fn run(scope: &mut v8::PinScope<'_, '_>, source: &str) {
        let source = v8::String::new(scope, source).unwrap();
        let name = v8::String::empty(scope).into();
        let origin =
            v8::ScriptOrigin::new(scope, name, 0, 0, false, 0, None, false, false, false, None);
        let script = counts::script(scope, source, &origin).unwrap();
        script.run(scope).unwrap();
    }

    #[test]
    fn a_stopped_program_in_a_long_call_does_not_get_back_what_it_had() {
        if !is_alone("heap::tests::a_stopped_program_in_a_long_call_does_not_get_back_what_it_had")
        {
            return;
        }
        let mut isolate = counts::isolate(v8::CreateParams::default());
        v8::scope!(let scope, &mut isolate);
        let context = counts::context(scope);
        let scope = &mut v8::ContextScope::new(scope, context);
        fill(scope);
        let [program, stopped_later] = [(); 2].map(|()| share(8 * MIB, Held::default()));
        program.has_begun.set(true);
        stopped_later.has_begun.set(true);
        STEPS.fetch_add((RANGE_BYTES / PIECE) as u64, Ordering::Relaxed);
        program.account.stop();
        // It had far more when it was stopped, and most of that was garbage.
        program.had_after_stop.set(Some(1000 * MIB));
        assert_eq!(program.collected(scope, false), After::CollectAll);
        assert_eq!(program.collected(scope, false), After::CollectAllNow);
        assert_eq!(program.collected_now(scope), After::Stop);
        assert_eq!(
            program.collected_now(scope),
            After::Stop,
            "it takes no more"
        );
        assert_eq!(program.collected(scope, false), After::Enough, "once");
        fill(scope);
        assert_eq!(program.collected(scope, false), After::Lose);

        let program = stopped_later;
        assert_eq!(program.collected(scope, false), After::CollectAll);
        assert_eq!(program.collected(scope, false), After::CollectAllNow);
        program.account.stop();
        assert_eq!(
            program.collected_now(scope),
            After::Stop,
            "stopped meanwhile"
        );
        fill(scope);
        assert_eq!(program.collected(scope, false), After::Lose);
    }

    /// A small collection leaves old objects alone, also once nobody has them any more.
    #[test]
    fn a_stopped_program_is_not_lost_for_garbage() {
        if !is_alone("heap::tests::a_stopped_program_is_not_lost_for_garbage") {
            return;
        }
        let mut isolate = counts::isolate(v8::CreateParams::default());
        v8::scope!(let scope, &mut isolate);
        let context = counts::context(scope);
        let scope = &mut v8::ContextScope::new(scope, context);
        let program = share(8 * MIB, Held::default());
        program.has_begun.set(true);
        STEPS.fetch_add((RANGE_BYTES / PIECE) as u64, Ordering::Relaxed);
        program.account.stop();
        program.collected(scope, false);
        fill(scope);
        run(scope, "all = [];");
        assert_eq!(program.collected(scope, false), After::CollectAllNow);
        scope.low_memory_notification();
        let after = program.collected_now(scope);
        assert!(!program.goes_on_taking());
        assert_ne!(after, After::Lose);
        // Once: a call that makes garbage without end would have all of it collected again and again.
        fill(scope);
        run(scope, "all = [];");
        assert_eq!(program.collected(scope, false), After::Lose);
    }

    /// What it had when it was stopped was garbage, and others may have that room now. So it may not have it again.
    #[test]
    fn what_was_collected_in_place_of_its_thread_a_stopped_program_does_not_get_back() {
        if !is_alone(
            "heap::tests::what_was_collected_in_place_of_its_thread_a_stopped_program_does_not_get_back",
        ) {
            return;
        }
        let mut isolate = counts::isolate(v8::CreateParams::default());
        v8::scope!(let scope, &mut isolate);
        let context = counts::context(scope);
        let scope = &mut v8::ContextScope::new(scope, context);
        let [has_enough, has_too_much] = [(); 2].map(|()| share(8 * MIB, Held::default()));
        STEPS.fetch_add((RANGE_BYTES / PIECE) as u64, Ordering::Relaxed);
        for (program, after) in [(&has_enough, After::Enough), (&has_too_much, After::Stop)] {
            program.has_begun.set(true);
            program.account.stop();
            (0..3).for_each(|_| fill(scope));
            program.collected(scope, false);
            let had = program.had_after_stop.get().unwrap();
            fill(scope);
            assert_eq!(program.collected(scope, false), After::CollectAllNow);
            run(
                scope,
                if after == After::Stop {
                    "all.length = 8000;"
                } else {
                    "all = [];"
                },
            );
            scope.low_memory_notification();
            assert_eq!(program.collected_now(scope), after);
            fill(scope);
            assert!(program.held(scope).addresses < had);
            assert_eq!(program.collected(scope, false), After::Lose);
            run(scope, "all = [];");
            scope.low_memory_notification();
        }
    }

    /// Others have closed something meanwhile, so it takes nothing from them just then. It still has more than when it was stopped.
    #[test]
    fn a_stopped_program_may_not_keep_what_it_has_taken_since() {
        if !is_alone("heap::tests::a_stopped_program_may_not_keep_what_it_has_taken_since") {
            return;
        }
        let mut isolate = counts::isolate(v8::CreateParams::default());
        v8::scope!(let scope, &mut isolate);
        let context = counts::context(scope);
        let scope = &mut v8::ContextScope::new(scope, context);
        let program = share(8 * MIB, Held::default());
        let _rest = share(
            SHARED_HEAP_BYTES - program.addresses - HEAP_CUSHION,
            Held::default(),
        );
        program.has_begun.set(true);
        let others = (RANGE_BYTES / PIECE) as u64;
        STEPS.fetch_add(others, Ordering::Relaxed);
        program.account.stop();
        program.collected(scope, false);
        fill(scope);
        fill(scope);
        assert_eq!(program.collected(scope, false), After::CollectAllNow);
        STEPS.fetch_sub(others, Ordering::Relaxed);
        assert_eq!(program.collected_now(scope), After::Stop);
        STEPS.fetch_add(others, Ordering::Relaxed);
        assert_eq!(program.collected(scope, false), After::Lose);
    }

    /// All its garbage has just been collected, so what it has is what it takes.
    #[test]
    fn a_stopped_program_that_goes_on_taking_is_lost_after_a_full_collection() {
        if !is_alone(
            "heap::tests::a_stopped_program_that_goes_on_taking_is_lost_after_a_full_collection",
        ) {
            return;
        }
        let mut isolate = counts::isolate(v8::CreateParams::default());
        v8::scope!(let scope, &mut isolate);
        let context = counts::context(scope);
        let scope = &mut v8::ContextScope::new(scope, context);
        let [asked, by_itself] = [(); 2].map(|()| share(8 * MIB, Held::default()));
        STEPS.fetch_add((RANGE_BYTES / PIECE) as u64, Ordering::Relaxed);
        for program in [&asked, &by_itself] {
            program.has_begun.set(true);
            program.account.stop();
            program.collected(scope, false);
        }
        fill(scope);
        assert_eq!(asked.collected(scope, false), After::CollectAllNow);
        scope.low_memory_notification();
        assert_eq!(asked.collected_now(scope), After::Lose);
        assert_eq!(by_itself.collected(scope, true), After::Lose);
    }

    /// A stopped program that has taken more than its share, and so much that others may be short of room if `others` is open too.
    fn about_to_be_lost(scope: &mut v8::PinScope, others: usize) -> Rc<Share> {
        let program = share(8 * MIB, Held::default());
        program.has_begun.set(true);
        STEPS.fetch_add((others / PIECE) as u64, Ordering::Relaxed);
        program.account.stop();
        program.collected(scope, false);
        fill(scope);
        fill(scope);
        assert_eq!(program.collected(scope, false), After::CollectAllNow);
        program
    }

    /// V8 opens pages for each of them, and nobody can refuse those: all together would take the room of the programs beside them.
    #[test]
    fn stopped_programs_have_their_garbage_collected_one_after_another() {
        if !is_alone("heap::tests::stopped_programs_have_their_garbage_collected_one_after_another")
        {
            return;
        }
        // All of the range is given away, and this much is open that is nobody's.
        const OTHERS: usize = 512 * MIB;
        let _rest = share(
            SHARED_HEAP_BYTES - 8 * MIB - 2 * HEAP_CUSHION,
            Held::default(),
        );
        let waits = || {
            thread::spawn(|| {
                let mut isolate = counts::isolate(v8::CreateParams::default());
                v8::scope!(let scope, &mut isolate);
                let context = counts::context(scope);
                let scope = &mut v8::ContextScope::new(scope, context);
                let program = about_to_be_lost(scope, OTHERS);
                let after = program.may_collect_now().map(|_turn| ());
                (after, program.is_collected_now.get())
            })
        };
        // A thread can wake for no reason, and then it goes to sleep once more.
        let sleeps = || WAIT_TO_COLLECT.load(Ordering::Relaxed);
        let wait_for = |waits: &thread::JoinHandle<_>, before| {
            while sleeps() == before {
                assert!(!waits.is_finished(), "it has not waited");
                thread::yield_now();
            }
        };
        let gone = || STEPS.fetch_sub((OTHERS / PIECE) as u64, Ordering::Relaxed);

        let turn = InPlace::begin(true).unwrap();
        let before = sleeps();
        let program = waits();
        wait_for(&program, before);
        drop(turn);
        assert_eq!(program.join().unwrap(), (Ok(()), true));
        gone();

        // The one before it has given back enough. Then nothing is collected, and it still can be later.
        let turn = InPlace::begin(true).unwrap();
        let before = sleeps();
        let program = waits();
        wait_for(&program, before);
        gone();
        drop(turn);
        assert_eq!(program.join().unwrap(), (Err(After::Enough), false));

        // The one before it is lost, and may have the turn for ever.
        let _turn = InPlace::begin(true).unwrap();
        let before = sleeps();
        let program = waits();
        wait_for(&program, before);
        leave_with_a_lost_thread(|| ());
        assert_eq!(program.join().unwrap().0, Err(After::Lose));
    }

    /// Nor can anybody refuse what V8 opens for one that nobody has stopped.
    #[test]
    fn programs_that_are_not_stopped_take_turns_with_the_others() {
        if !is_alone("heap::tests::programs_that_are_not_stopped_take_turns_with_the_others") {
            return;
        }
        const OTHERS: usize = 512 * MIB;
        let _rest = share(
            SHARED_HEAP_BYTES - 8 * MIB - 2 * HEAP_CUSHION,
            Held::default(),
        );
        let waits = || {
            thread::spawn(|| {
                let mut isolate = counts::isolate(v8::CreateParams::default());
                v8::scope!(let scope, &mut isolate);
                let context = counts::context(scope);
                let scope = &mut v8::ContextScope::new(scope, context);
                let program = share(8 * MIB, Held::default());
                program.has_begun.set(true);
                STEPS.fetch_add((OTHERS / PIECE) as u64, Ordering::Relaxed);
                fill(scope);
                fill(scope);
                assert_eq!(program.collected(scope, false), After::CollectAll);
                assert_eq!(program.collected(scope, false), After::CollectAllNow);
                program.may_collect_now().map(|_turn| ())
            })
        };
        let sleeps = || WAIT_TO_COLLECT.load(Ordering::Relaxed);
        let wait_for = |waits: &thread::JoinHandle<_>, before| {
            while sleeps() == before {
                assert!(!waits.is_finished(), "it has not waited");
                thread::yield_now();
            }
        };
        let gone = || STEPS.fetch_sub((OTHERS / PIECE) as u64, Ordering::Relaxed);

        let turn = InPlace::begin(false).unwrap();
        let before = sleeps();
        let program = waits();
        wait_for(&program, before);
        drop(turn);
        assert_eq!(program.join().unwrap(), Ok(()));
        gone();
    }

    /// What a lost thread has does not come back, and all that wait hear of the loss at once.
    #[test]
    fn programs_that_are_not_stopped_go_on_taking_turns_after_a_loss() {
        if !is_alone("heap::tests::programs_that_are_not_stopped_go_on_taking_turns_after_a_loss") {
            return;
        }
        let program = program();
        let may_collect = || program.may_collect_now().map(|_turn| ());
        STEPS.store(((ROOM - MOVES) / PIECE + 1) as u64, Ordering::Relaxed);
        assert_eq!(may_collect(), Ok(()));
        thread::scope(|scope| {
            let turn = InPlace::begin(false).unwrap();
            let waits = scope.spawn(|| InPlace::begin(false).is_some());
            let sleeps = |more_than| {
                while WAIT_TO_COLLECT.load(Ordering::Relaxed) <= more_than {
                    assert!(!waits.is_finished(), "it has not waited");
                    thread::yield_now();
                }
            };
            sleeps(0);
            let before = WAIT_TO_COLLECT.load(Ordering::Relaxed);
            leave_with_a_lost_thread(|| ());
            // It has looked, and waits again. One that is stopped does not.
            sleeps(before);
            assert!(InPlace::begin(true).is_none());
            drop(turn);
            assert!(waits.join().unwrap());
        });
        assert_eq!(may_collect(), Err(After::Lose), "too little room");
        STEPS.store(((ROOM - MOVES) / PIECE) as u64, Ordering::Relaxed);
        assert_eq!(may_collect(), Ok(()));

        // The turn of this thread was over before it is lost, and another one has it now.
        let other = thread::spawn(|| std::mem::forget(InPlace::begin(false)));
        other.join().unwrap();
        this_thread_is_lost();
        leave_with_a_lost_thread(|| ());
        assert!(lock().is_collecting_in_place);
    }

    /// It never gets its turn, and its end is said all the same.
    #[test]
    fn whoever_waits_for_its_turn_can_be_cancelled() {
        if !is_alone("heap::tests::whoever_waits_for_its_turn_can_be_cancelled") {
            return;
        }
        struct Says(mpsc::Sender<u8>);
        impl crate::Outlet for Says {
            fn call(&self, _: u32, _: &mut Vec<u8>) {
                // From now on others are short of room if it takes more than its share.
                STEPS.fetch_add((512 * MIB / PIECE) as u64, Ordering::Relaxed);
            }
            fn leaving(&self, _: crate::Lost) {}
            fn worn_out(&self, _: u32) {}
            fn ended(&self, body: Vec<u8>) {
                _ = self.0.send(body[0]);
            }
            fn broken(&self, violation: isotape_protocol::Violation) -> ! {
                panic!("{violation}")
            }
        }
        let _turn = InPlace::begin(true).unwrap();
        let _rest = share(
            SHARED_HEAP_BYTES - 64 * MIB - 2 * HEAP_CUSHION,
            Held::default(),
        );
        let program = crate::Program::new(
            "export default (_, host) => {
                const all = [];
                for (let i = 0; i < 300; i++) {
                    all.push(new Array(16_800).fill(1.5));
                    all[i].length = 1;
                }
                const text = 'a'.repeat(131_056); text.indexOf('b');
                host.go();
                return new Array(1000).fill(text).map(Function.prototype.call, String.prototype.toUpperCase);
            }",
        );
        let limits = crate::Limits {
            heap_bytes: 64 * MIB,
            cpu_time: Duration::MAX,
            wall_time: Duration::MAX,
            ..crate::Limits::default()
        };
        let (says, ended) = mpsc::channel();
        let run = crate::start(
            program.host_function("go").limits(limits).among_strangers(),
            Says(says),
        );
        let run = run.unwrap();
        while WAIT_TO_COLLECT.load(Ordering::Relaxed) == 0 {
            if let Ok(outcome) = ended.try_recv() {
                panic!("it did not wait: {outcome}");
            }
            thread::yield_now();
        }
        run.cancel();
        const CANCELLED: u8 = 3;
        assert_eq!(ended.recv().unwrap(), CANCELLED);
    }

    #[derive(Debug, PartialEq)]
    enum Heard {
        Lost(crate::Lost),
        Ended(u8),
        WornOut,
    }

    struct Says(mpsc::Sender<Heard>);

    impl crate::Outlet for Says {
        fn call(&self, _: u32, _: &mut Vec<u8>) {}
        fn leaving(&self, why: crate::Lost) {
            _ = self.0.send(Heard::Lost(why));
        }
        fn worn_out(&self, _: u32) {
            _ = self.0.send(Heard::WornOut);
        }
        fn ended(&self, body: Vec<u8>) {
            _ = self.0.send(Heard::Ended(body[0]));
        }
        fn broken(&self, violation: isotape_protocol::Violation) -> ! {
            panic!("{violation}")
        }
    }

    /// A `Map` that grows far past its share, and waits for its turn: another one has that for long. The other shares leave room for one small run.
    fn grows_and_waits() -> (crate::Run, mpsc::Receiver<Heard>, Rc<Share>) {
        to_stop::tests::has_the_turn_for_long(SLOTS - 1);
        let rest = share(
            SHARED_HEAP_BYTES - 72 * MIB - 3 * HEAP_CUSHION,
            Held::default(),
        );
        let grows = crate::Program::new(
            "export default () => { const map = new Map(); for (let i = 0;; i++) map.set(i, i) }",
        );
        let limits = crate::Limits {
            heap_bytes: 64 * MIB,
            cpu_time: Duration::MAX,
            wall_time: Duration::MAX,
            ..crate::Limits::default()
        };
        let (says, hears) = mpsc::channel();
        let run = crate::start(grows.limits(limits).among_strangers(), Says(says)).unwrap();
        while counts::counts().waits_to_stop == 0 {
            if let Ok(heard) = hears.try_recv() {
                panic!("it did not wait: {heard:?}");
            }
            thread::yield_now();
        }
        (run, hears, rest)
    }

    /// It never gets its turn to grow, and its end is said all the same. V8 cannot go on without what it asked for, so its thread is lost,
    /// as it would be without a wait.
    #[test]
    fn whoever_waits_to_go_past_its_share_can_be_cancelled() {
        if !is_alone("heap::tests::whoever_waits_to_go_past_its_share_can_be_cancelled") {
            return;
        }
        let (run, hears, _rest) = grows_and_waits();
        run.cancel();
        const CANCELLED: u8 = 3;
        let heard = [(); 2].map(|()| hears.recv().unwrap());
        assert!(heard.contains(&Heard::Ended(CANCELLED)), "{heard:?}");
        let lost = Heard::Lost(crate::Lost::OutOfMemory);
        assert!(heard.contains(&lost), "{heard:?}");
    }

    /// Ended programs have left so much that nothing begins any more. That is no end for those that run: this one still gets its turn, and V8 stops it.
    #[test]
    fn whoever_waits_to_go_past_its_share_gets_its_turn_when_nothing_begins_any_more() {
        if !is_alone(
            "heap::tests::whoever_waits_to_go_past_its_share_gets_its_turn_when_nothing_begins_any_more",
        ) {
            return;
        }
        let (run, hears, _rest) = grows_and_waits();
        // It goes on without this, and `hears` ends with it.
        drop(run);
        malloc::pretend_left(330 << 20);
        let (says, last) = mpsc::channel();
        let limits = crate::Limits {
            heap_bytes: 8 * MIB,
            ..crate::Limits::default()
        };
        let small = crate::Program::new("export default 1").limits(limits);
        crate::start(small.among_strangers(), Says(says)).unwrap();
        assert_eq!(
            last.iter().collect::<Vec<_>>(),
            [Heard::Ended(0), Heard::WornOut]
        );
        assert!(is_leaving());
        to_stop::is_over(SLOTS - 1);
        const LIMIT: u8 = 2;
        assert_eq!(hears.iter().collect::<Vec<_>>(), [Heard::Ended(LIMIT)]);
    }

    #[test]
    fn no_garbage_is_collected_in_place_of_a_thread_without_room_for_that() {
        if !is_alone(
            "heap::tests::no_garbage_is_collected_in_place_of_a_thread_without_room_for_that",
        ) {
            return;
        }
        let mut isolate = counts::isolate(v8::CreateParams::default());
        v8::scope!(let scope, &mut isolate);
        let context = counts::context(scope);
        let scope = &mut v8::ContextScope::new(scope, context);
        let program = about_to_be_lost(scope, ROOM);
        // V8 closes some pages by itself, so not to the last one.
        let opens_until = |open: usize| {
            let has = open_or_promised(STEPS.load(Ordering::Relaxed)) / PIECE;
            STEPS.fetch_add((open / PIECE) as u64, Ordering::Relaxed);
            STEPS.fetch_sub(has as u64, Ordering::Relaxed);
        };
        opens_until(ROOM - MOVES + 4 * MIB);
        assert!(matches!(program.may_collect_now(), Err(After::Lose)));
        opens_until(ROOM - MOVES - 4 * MIB);
        assert!(program.may_collect_now().is_ok());
        // One that nobody has stopped can have garbage, and is better off without it.
        opens_until(ROOM - MOVES + 4 * MIB);
        program.is_collected_now.set(false);
        assert!(program.may_collect_now().is_ok());
    }

    /// What V8 keeps of programs that have ended is not a reason to stop one after a loss.
    #[test]
    fn whoever_is_not_stopped_gets_the_room_of_kept_pages_after_a_loss() {
        // V8 closes nothing by itself meanwhile.
        if !crate::run::tests::is_alone_with_flag(
            "heap::tests::whoever_is_not_stopped_gets_the_room_of_kept_pages_after_a_loss",
            "--memory-pool-timeout=3600",
        ) {
            return;
        }
        let program = share(8 * MIB, Held::default());
        {
            let mut isolate = counts::isolate(v8::CreateParams::default());
            v8::scope!(let scope, &mut isolate);
            let context = counts::context(scope);
            fill(&mut v8::ContextScope::new(scope, context));
        }
        let open = || open_or_promised(STEPS.load(Ordering::Relaxed));
        let kept = open();
        assert!(kept > 40 * MIB, "V8 keeps {kept}");
        leave_with_a_lost_thread(|| ());
        STEPS.fetch_add(
            ((ROOM - MOVES + 8 * MIB - kept) / PIECE) as u64,
            Ordering::Relaxed,
        );
        assert!(program.may_collect_now().is_ok());
        // Without such pages it is as for the others.
        STEPS.fetch_add(
            ((ROOM - MOVES + 8 * MIB - open()) / PIECE) as u64,
            Ordering::Relaxed,
        );
        assert!(matches!(program.may_collect_now(), Err(After::Lose)));
    }

    /// Objects of 250 KiB have a step each, and we may take the pages beside them for more of these.
    #[test]
    fn what_a_program_may_not_have_does_not_hide_what_another_takes() {
        if !is_alone("heap::tests::what_a_program_may_not_have_does_not_hide_what_another_takes") {
            return;
        }
        let (waits, takes) = (
            share(128 * MIB, Held::default()),
            share(8 * MIB, Held::default()),
        );
        let _inside = waits.enter();
        let mut isolate = counts::isolate(v8::CreateParams::default());
        v8::scope!(let scope, &mut isolate);
        let context = counts::context(scope);
        waits.run(scope);
        let scope = &mut v8::ContextScope::new(scope, context);
        run(
            scope,
            "globalThis.large = Array.from({ length: 200 }, () => new Array(32_000).fill(1.5));
            globalThis.small = Array.from({ length: 5000 }, () => new Array(1000).fill(1.5));",
        );
        waits.measure(scope);
        let open = heap_range().1;
        let charged = CHARGED.load(Ordering::Relaxed);
        assert!(charged > open + 20 * MIB, "{charged} for {open}");

        let nobodys = ROOM - lock().taken - HEAP_CUSHION + 10 * MIB;
        takes.known_addresses.set(takes.addresses + nobodys);
        takes.charge(takes.addresses + nobodys);
        STEPS.fetch_add(
            ((takes.addresses + nobodys) / PIECE) as u64,
            Ordering::Relaxed,
        );
        assert!(takes.takes_from_others());
        waits.measure(scope);
        drop(takes);
    }

    /// Others may have less than they are charged for. That is no reason, as long as they keep to their shares.
    #[test]
    fn nobody_is_lost_for_what_others_have_within_their_shares() {
        if !is_alone("heap::tests::nobody_is_lost_for_what_others_have_within_their_shares") {
            return;
        }
        let takes = program();
        let waiting = [(); 2].map(|()| share(1600 * MIB, Held::default()));
        for program in &waiting {
            program.charge(program.addresses);
        }
        let shares = lock().taken;
        let takes_beside = |beyond: usize, open: usize| {
            takes.known_addresses.set(takes.addresses + beyond);
            takes.charge(takes.addresses + beyond);
            STEPS.store((open / PIECE) as u64, Ordering::Relaxed);
            takes.takes_from_others()
        };
        // They have all they are charged for, or far less.
        let room = ROOM - HEAP_CUSHION - shares;
        for open in [shares, shares - 800 * MIB] {
            assert!(!takes_beside(room, open + room));
            assert!(takes_beside(room + PIECE, open + room + PIECE));
        }
        // It gets that on top, so it is no longer beyond.
        assert!(!takes_beside(100 * MIB, 0));
        assert_eq!(BEYOND.load(Ordering::Relaxed), 100 * MIB);
        assert!(takes.hold(0));
        assert_eq!(BEYOND.load(Ordering::Relaxed), 0);
    }

    /// V8 gave it pages that it had kept, and we do not see that. When it is short, another may have taken that room already.
    #[test]
    fn programs_are_counted_before_it_is_short() {
        if !is_alone("heap::tests::programs_are_counted_before_it_is_short") {
            return;
        }
        let (has, takes) = (program(), program());
        let _inside = has.enter();
        let mut isolate = counts::isolate(v8::CreateParams::default());
        v8::scope!(let scope, &mut isolate);
        let context = counts::context(scope);
        has.run(scope);
        let scope = &mut v8::ContextScope::new(scope, context);
        // As if V8 had these pages from others.
        INSIDE.set(ptr::null());
        run(
            scope,
            "globalThis.all = Array.from({ length: 16_000 }, () => new Array(1000).fill(1.5));",
        );
        INSIDE.set(Rc::as_ptr(&has));
        let known = has.known_addresses.get();
        let taken = lock().taken;
        let takes_beside = |left: usize| {
            let beyond = ROOM - taken - left;
            takes.known_addresses.set(takes.addresses + beyond);
            takes.charge(takes.addresses + beyond);
            assert!(!takes.takes_from_others());
        };
        let steps = |scope: &mut v8::PinScope<'_, '_>| {
            let before = crate::counts().heaps_counted;
            run(scope, "for (let i = 0; i < 100_000; i++);");
            crate::counts().heaps_counted - before
        };
        // Not as long as there is much.
        takes_beside(SPARE);
        assert_eq!((steps(scope), has.known_addresses.get()), (0, known));
        takes_beside(SPARE - PIECE);
        assert_eq!(steps(scope), 1);
        assert!(has.known_addresses.get() > known + 100 * MIB);
        assert_eq!(lock().taken, taken, "it was only counted");
        // V8 may collect garbage of the other one all the time. It has to grow to ask again.
        for _ in 0..3 {
            takes_beside(SPARE);
            takes_beside(SPARE - PIECE);
        }
        assert_eq!(steps(scope), 0);
        // Whoever is inside a long call is asked once, and hears it after that.
        for more in 2..10 {
            takes_beside(SPARE - more * PIECE);
        }
        assert_eq!(steps(scope), 1);
        // It has given back much, so more may be gone again when it comes back.
        let has = takes.looked_at.replace(takes.looked_at.get() + AFTER_STOP);
        takes_beside(SPARE - 9 * PIECE);
        assert_eq!((steps(scope), takes.looked_at.get()), (1, has));
    }

    /// What it has past its share is known, and stays nobody's. If that is too much for the others, it is stopped.
    #[test]
    fn a_program_that_sleeps_takes_nothing_from_those_that_wait() {
        if !is_alone("heap::tests::a_program_that_sleeps_takes_nothing_from_those_that_wait") {
            return;
        }
        let program = program();
        let _inside = program.enter();
        let mut isolate = counts::isolate(v8::CreateParams::default());
        v8::scope!(let scope, &mut isolate);
        let context = counts::context(scope);
        program.run(scope);
        let scope = &mut v8::ContextScope::new(scope, context);
        // As if V8 had these pages from others.
        INSIDE.set(ptr::null());
        run(
            scope,
            "globalThis.all = Array.from({ length: 16_000 }, () => new Array(1000).fill(1.5));",
        );
        INSIDE.set(Rc::as_ptr(&program));
        let taken = lock().taken;
        assert_eq!(BEYOND.load(Ordering::Relaxed), 0);
        assert!(program.recount(scope, true));
        let beyond = BEYOND.load(Ordering::Relaxed);
        assert!(beyond > MIB, "{beyond}");
        assert_eq!(lock().taken, taken);

        let short_from = ((CHARGED.load(Ordering::Relaxed) + ROOM - taken) / PIECE) as u64;
        let open = STEPS.swap(short_from, Ordering::Relaxed);
        assert!(program.recount(scope, true));
        // What V8 keeps of others is not its fault.
        STEPS.store(short_from + 1, Ordering::Relaxed);
        THEN.set(Some(Box::new(move || {
            STEPS.store(short_from, Ordering::Relaxed);
        })));
        assert!(program.recount(scope, true));
        THEN.set(Some(Box::new(move || {
            STEPS.store(short_from + 1, Ordering::Relaxed);
        })));
        STEPS.store(short_from + 1, Ordering::Relaxed);
        assert!(!program.recount(scope, true));
        STEPS.store(open, Ordering::Relaxed);
    }

    /// What `judge` says while there is too little for all until an isolate that no run waits for is gone. `gone` happens right before that.
    pub(crate) fn short_until_the_spare_is_gone<R>(
        gone: impl FnOnce() + Send,
        judge: impl FnOnce() -> R,
    ) -> R {
        let open = STEPS.load(Ordering::Relaxed);
        let most = CHARGED.load(Ordering::Relaxed) + ROOM - lock().taken;
        let of_the_spare = ((most + 64 * MIB) / PIECE) as u64 - open;
        STEPS.fetch_add(of_the_spare, Ordering::Relaxed);
        spare::tests::with_one_that_goes(
            || {
                gone();
                STEPS.fetch_sub(of_the_spare, Ordering::Relaxed);
            },
            judge,
        )
    }

    /// It is asked to go when it is short, and until it is gone what it holds is nobody's.
    #[test]
    fn no_program_is_stopped_for_what_a_spare_isolate_holds() {
        if !is_alone("heap::tests::no_program_is_stopped_for_what_a_spare_isolate_holds") {
            return;
        }
        let program = program();
        let _inside = program.enter();
        let mut isolate = counts::isolate(v8::CreateParams::default());
        v8::scope!(let scope, &mut isolate);
        let context = counts::context(scope);
        program.run(scope);
        let scope = &mut v8::ContextScope::new(scope, context);
        // As if V8 had these pages from others.
        INSIDE.set(ptr::null());
        run(
            scope,
            "globalThis.all = Array.from({ length: 16_000 }, () => new Array(1000).fill(1.5));",
        );
        INSIDE.set(Rc::as_ptr(&program));
        assert!(program.recount(scope, true));
        assert!(BEYOND.load(Ordering::Relaxed) > MIB);

        let open = STEPS.load(Ordering::Relaxed);
        let of_the_spare = (64 * MIB / PIECE) as u64;
        // `left`: what is free when it is gone.
        let with_a_spare = |left: usize, judge: &mut dyn FnMut() -> bool| {
            let most = CHARGED.load(Ordering::Relaxed) + ROOM - lock().taken - left;
            STEPS.store((most / PIECE) as u64 + of_the_spare, Ordering::Relaxed);
            spare::tests::with_one_that_goes(
                || {
                    STEPS.fetch_sub(of_the_spare, Ordering::Relaxed);
                },
                judge,
            )
        };
        assert!(with_a_spare(0, &mut || program.recount(scope, true)));
        assert!(with_a_spare(HEAP_CUSHION, &mut || !program.takes_from_others()));
        STEPS.store(open, Ordering::Relaxed);
    }

    /// The question is the first thing its neighbour hears, and V8 takes memory for that under a lock of the neighbour. If whoever
    /// asks were lost there, nobody could stop the neighbour any more.
    #[test]
    fn whoever_asks_is_not_lost_with_a_lock_of_a_neighbour() {
        if !is_alone("heap::tests::whoever_asks_is_not_lost_with_a_lock_of_a_neighbour") {
            return;
        }
        let neighbour = program();
        let _inside = neighbour.enter();
        let mut isolate = counts::isolate(v8::CreateParams::default());
        v8::scope!(let scope, &mut isolate);
        let context = counts::context(scope);
        neighbour.run(scope);
        let _scope = &mut v8::ContextScope::new(scope, context);
        let is_back = Arc::new(AtomicBool::new(false));
        let is_over = is_back.clone();
        let hears = crate::run::tests::on_a_thread(move |running| {
            let account = running.control.memory.clone();
            malloc::without_room(&account, || ask_all(Question::Look));
            is_over.store(true, Ordering::Release);
        });
        while !is_back.load(Ordering::Acquire) {
            assert_ne!(hears.try_recv(), Ok("leaving"));
            thread::yield_now();
        }
        assert_eq!(lock().asked[Question::Look as usize], 1 << neighbour.slot);
    }

    #[test]
    fn the_next_program_in_a_slot_is_asked_too() {
        if !is_alone("heap::tests::the_next_program_in_a_slot_is_asked_too") {
            return;
        }
        let mut slots = Vec::new();
        for _ in 0..2 {
            let program = program();
            slots.push(program.slot);
            ask_all(Question::Look);
            assert_eq!(lock().asked, [0; 2], "it has not begun");
            let _inside = program.enter();
            let mut isolate = counts::isolate(v8::CreateParams::default());
            v8::scope!(let scope, &mut isolate);
            let context = counts::context(scope);
            program.run(scope);
            let _scope = &mut v8::ContextScope::new(scope, context);
            // It ends without an answer.
            ask_all(Question::Look);
            ask_all(Question::Count);
            assert_eq!(lock().asked, [1 << program.slot; 2]);
        }
        assert_eq!(slots[0], slots[1]);
        assert_eq!(lock().asked, [0; 2]);
    }

    #[test]
    fn nobody_is_lost_for_pages_that_v8_would_give_back() {
        if !is_alone("heap::tests::nobody_is_lost_for_pages_that_v8_would_give_back") {
            return;
        }
        {
            let mut isolate = counts::isolate(v8::CreateParams::default());
            v8::scope!(let scope, &mut isolate);
            let context = counts::context(scope);
            let scope = &mut v8::ContextScope::new(scope, context);
            fill(scope);
        }
        assert!(nobodys() > 20 * MIB, "V8 keeps the pages");
        let program = share(64 * MIB, Held::default());
        let share = program.addresses;
        program.account.stop();
        program.known_addresses.set(share);
        program.charge(share);
        assert!(!program.goes_on_taking());
        program.known_addresses.set(share + PIECE);
        // The others leave enough, but not beside what V8 keeps.
        let others = ROOM - share - HEAP_CUSHION - 10 * MIB;
        STEPS.fetch_add(((share + others) / PIECE) as u64, Ordering::Relaxed);
        assert!(lock().is_short(HEAP_CUSHION));
        assert!(!program.goes_on_taking());
        STEPS.fetch_add((11 * MIB / PIECE) as u64, Ordering::Relaxed);
        assert!(program.goes_on_taking());
    }

    /// V8 may find a place in the pages it has after its last collection, and not ask us again.
    #[test]
    fn a_last_try_that_never_comes_stops_nobody_later() {
        if !is_alone("heap::tests::a_last_try_that_never_comes_stops_nobody_later") {
            return;
        }
        let mut isolate = counts::isolate(v8::CreateParams::default());
        let share = share(64 * MIB, Held::default());
        let _inside = share.enter();
        share.run(&mut isolate);
        v8::scope!(let scope, &mut isolate);
        let context = counts::context(scope);
        let scope = &mut v8::ContextScope::new(scope, context);
        let source = v8::String::new(scope, "for (let i = 0; i < 1000; i++);").unwrap();
        let name = v8::String::empty(scope).into();
        let origin =
            v8::ScriptOrigin::new(scope, name, 0, 0, false, 0, None, false, false, false, None);
        let script = counts::script(scope, source, &origin).unwrap();
        // From here on V8 asks for nothing. A piece that it got would end the last try too.
        share.refusal.refused();
        assert!(share.is_last_try());
        assert!(share.refusal.is_last());
        script.run(scope).unwrap();
        assert!(!share.refusal.is_last());
    }

    /// V8 also announces its end for what does not come here, such as machine code. The next piece has its own tries.
    #[test]
    fn an_end_that_was_not_for_a_piece_stops_nobody_later() {
        if !is_alone("heap::tests::an_end_that_was_not_for_a_piece_stops_nobody_later") {
            return;
        }
        let program = program();
        assert!(!program.is_full(56 * MIB));
        program.lift(56 * MIB, 56 * MIB);
        program.lowered();
        assert!(!program.may_open(200 * MIB));
        assert!(!program.account.is_over());
    }

    /// The other one that waits goes on then. While V8 collects garbage it opens pages for what it moves, and that is not the piece.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_program_has_its_turn_until_it_has_its_piece_of_machine_code_or_needs_none() {
        if !is_alone(
            "heap::tests::a_program_has_its_turn_until_it_has_its_piece_of_machine_code_or_needs_none",
        ) {
            return;
        }
        let start = code::tests::nearly_full();
        let program = program();
        let has_its_turn = || code::tests::takes() == Some(program.slot);
        let _inside = program.enter();
        program.has_begun.set(true);
        // V8 collects twice.
        program.has_just_collected.set(true);
        program.collected_once_more(|| ());
        for i in 0..2 {
            program.collecting();
            assert!(code_opened(start + i * PIECE, PIECE));
            let page = RANGE_BYTES + i * PIECE;
            assert_eq!(may_open(page, PIECE), Some(true));
            assert_eq!(has_its_turn(), i > 0);
            program.is_collecting.set(false);
            program.wait_for_room_for_code();
            assert!(has_its_turn());
        }
        // Such as code of WebAssembly.
        assert!(!code_opened(start - 2 * PIECE, PIECE));
        assert!(has_its_turn());
        assert!(code_opened(start + 2 * PIECE, PIECE));
        assert!(!has_its_turn());
        // The next piece in the same call of V8.
        assert_eq!(program.waits_for_code.get(), None);
        program.collected_once_more(|| ());
        assert_eq!(program.waits_for_code.get(), None);
        program.collected_once_more(|| ());
        assert_eq!(program.waits_for_code.get(), Some(code::LONGEST_WAIT));
        program.wait_for_room_for_code();
        assert!(has_its_turn());
        // It was for an object after all.
        assert!(program.may_open(PIECE));
        assert!(!has_its_turn());
        // Also if V8 has only said that it collects a last time.
        program.may_need_room_for_code();
        program.wait_for_room_for_code();
        assert!(has_its_turn());
        assert!(!program.has_just_collected());
        assert!(program.may_open(PIECE));
        assert!(!has_its_turn());
        // Nor does it keep the others waiting while it waits for something else.
        program.may_need_room_for_code();
        program.wait_for_room_for_code();
        assert!(has_its_turn());
        empty_the_store_and_wait();
        assert!(!has_its_turn());
        program.wait_for_room_for_code();
        assert!(has_its_turn());
        program.lowered();
        assert!(!has_its_turn());
    }

    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_program_has_its_part_of_the_room_for_machine_code_from_the_beginning() {
        if !is_alone(
            "heap::tests::a_program_has_its_part_of_the_room_for_machine_code_from_the_beginning",
        ) {
            return;
        }
        let code = &program().account.javascript;
        assert!(code::tests::has_its_part(code, 64 * MIB));
    }

    /// V8 can collect more than twice for it.
    #[test]
    fn a_program_has_one_time_to_wait_for_a_piece_of_machine_code() {
        if !is_alone("heap::tests::a_program_has_one_time_to_wait_for_a_piece_of_machine_code") {
            return;
        }
        let (program, other) = (program(), program());
        let over = || {
            program.lowered();
        };
        program.collected_once_more(over);
        program.collected_once_more(over);
        assert_eq!(program.waits_for_code.get(), Some(code::LONGEST_WAIT));
        // It waits in vain, and V8 collects once more.
        other.account.javascript.fill_for_tests();
        program.waits_for_code.set(Some(Duration::from_millis(1)));
        program.wait_for_room_for_code();
        program.collected_once_more(over);
        assert_eq!(program.waits_for_code.get(), Some(Duration::ZERO));
        // Nor does it have more for the last ones.
        program.may_need_room_for_code();
        assert_eq!(program.waits_for_code.get(), Some(Duration::ZERO));
        program.lowered();
        assert_eq!(program.waits_for_code.get(), None);
    }

    /// It can need several pieces in one call of V8, and is lost if it does not come back from that in time.
    #[test]
    fn a_stopped_program_has_one_time_to_wait_for_all_its_machine_code() {
        if !is_alone("heap::tests::a_stopped_program_has_one_time_to_wait_for_all_its_machine_code")
        {
            return;
        }
        let start = code::tests::nearly_full();
        let (program, other) = (program(), program());
        other.account.javascript.fill_for_tests();
        let _inside = program.enter();
        let waits_in_vain = |step| {
            program.waits_for_code.set(Some(Duration::from_millis(1)));
            program.wait_for_room_for_code();
            // There is a piece all the same.
            assert!(code_opened(start + step * PIECE, PIECE));
            assert_eq!(program.waits_for_code.get(), None);
        };
        let time_for_the_next = || {
            program.may_need_room_for_code();
            let last = program.waits_for_code.take();
            program.collected_once_more(|| ());
            program.collected_once_more(|| ());
            assert_eq!(program.waits_for_code.get(), last);
            program.needs_no_room_for_code();
            last
        };
        waits_in_vain(0);
        assert_eq!(time_for_the_next(), Some(code::LONGEST_WAIT));
        program.account.stop();
        // It has waited for nothing since.
        assert_eq!(time_for_the_next(), Some(code::LONGEST_WAIT));
        waits_in_vain(1);
        assert_eq!(time_for_the_next(), Some(Duration::ZERO));
    }

    /// V8 collects all garbage twice in a row for a program that has filled its heap too. What it lets the old objects have is less
    /// than `heapMiB`.
    #[test]
    fn a_program_waits_after_the_second_collection_unless_its_heap_is_full() {
        if !is_alone(
            "heap::tests::a_program_waits_after_the_second_collection_unless_its_heap_is_full",
        ) {
            return;
        }
        let program = program();
        let over = || {
            program.lowered();
        };
        for (counted, waits) in [
            (56 * MIB - PIECE, None),
            (56 * MIB - 2 * PIECE, Some(code::LONGEST_WAIT)),
        ] {
            program.known_bytes.set(counted + 8 * MIB);
            program.known_new.set(8 * MIB);
            program.known_code.set(0);
            program.since.set(0);
            program.collected_once_more(over);
            assert_eq!(program.waits_for_code.get(), None);
            program.collected_once_more(over);
            assert_eq!(program.waits_for_code.get(), waits, "{counted}");
            // V8 goes on, and has not collected twice in a row the next time.
            over();
        }
        // The second one is for a piece of the range that was refused.
        program.known_bytes.set(MIB);
        program.known_new.set(0);
        program.collected_once_more(over);
        program.refusal.refused();
        program.collecting();
        program.collected_once_more(over);
        assert_eq!(program.waits_for_code.get(), None);
        over();
        // Nor are these two in a row: V8 has opened something in between.
        program.is_collecting.set(false);
        program.collected_once_more(over);
        assert!(program.may_open(PIECE));
        program.collected_once_more(over);
        assert_eq!(program.waits_for_code.get(), None);
        over();
        // What it has waited is gone also if V8 collects a third time.
        program.collected_once_more(over);
        program.collected_once_more(over);
        program.waits_for_code.set(Some(Duration::from_millis(1)));
        program.collected_once_more(over);
        assert_eq!(program.waits_for_code.get(), Some(Duration::from_millis(1)));
    }

    #[test]
    fn v8_has_no_limit_for_one_request_and_only_once_after_a_stop() {
        if !is_alone("heap::tests::v8_has_no_limit_for_one_request_and_only_once_after_a_stop") {
            return;
        }
        let program = program();
        let limit = 56 * MIB + HEAP_CUSHION;
        for _ in 0..2 {
            assert_eq!(program.lift(56 * MIB, 56 * MIB), RANGE_BYTES);
            assert_eq!(program.lowered(), Some(limit));
            assert_eq!(program.lowered(), None);
        }
        // V8 sets none below what there is and a quarter more. So it is told until there is less.
        program.lift(limit, 56 * MIB);
        program.known_bytes.set(limit - PIECE);
        assert_eq!(program.lowered(), Some(limit));
        program.known_bytes.set(limit / 2);
        assert_eq!(program.lowered(), Some(limit));
        assert_eq!(program.lowered(), None);

        program.account.stop();
        program.known_bytes.set(limit);
        assert_eq!(program.lift(limit, 56 * MIB), RANGE_BYTES);
        assert_eq!(program.lowered(), Some(limit + AFTER_STOP));
        let current = limit + AFTER_STOP;
        assert_eq!(program.lift(current, 56 * MIB), current);

        // In its turn it gets that again after each large object, and not after a page.
        let opens = |len| {
            assert!(program.may_open(len));
            program.lift(current, 56 * MIB)
        };
        assert_eq!(opens(2 * PIECE), current, "it has no turn");
        program.gets_room_to_stop(current, false);
        assert_eq!(opens(2 * PIECE), RANGE_BYTES);
        assert_eq!(program.lowered(), Some(limit + 4 * PIECE + AFTER_STOP));
        assert_eq!(opens(PIECE), current);
        assert_eq!(opens(2 * PIECE), RANGE_BYTES);
        // However much the shares leave, it is no more than its turn gives.
        let most = (program.addresses + TO_STOP_ALONE) / 5 * 4 / PIECE * PIECE;
        finds(&program, most - 2 * PIECE);
        assert_eq!(opens(2 * PIECE), RANGE_BYTES);
        assert_eq!(opens(2 * PIECE), current);
        // Nor if it came past that since V8 had its limit.
        finds(&program, most - 2 * PIECE);
        assert!(program.may_open(2 * PIECE));
        assert_eq!(opens(2 * PIECE), current);
    }

    /// What V8 has closed is not to hide what is nobody's from the program that has the turn next.
    #[test]
    fn whoever_has_no_isolate_any_more_is_charged_for_nothing() {
        if !is_alone("heap::tests::whoever_has_no_isolate_any_more_is_charged_for_nothing") {
            return;
        }
        let program = program();
        let before = CHARGED.load(Ordering::Relaxed);
        finds(&program, 60 * MIB);
        assert_eq!(CHARGED.load(Ordering::Relaxed), before + 60 * MIB);
        mappings::come_for(Some(program.slot), 100);
        program.has_no_isolate_any_more();
        assert_eq!(CHARGED.load(Ordering::Relaxed), before);
        // Else another tenant could stay for what is gone.
        #[cfg(feature = "ptrcomp")]
        assert_eq!(mappings::of_program(program.slot), 0);
    }

    /// What is free can be in pieces too small, also if it is enough in all. Without any it needs that rather than room on the heap.
    #[test]
    fn whoever_has_the_turn_waits_for_machine_code_too_and_gives_it_back_if_there_is_none() {
        if !is_alone(
            "heap::tests::whoever_has_the_turn_waits_for_machine_code_too_and_gives_it_back_if_there_is_none",
        ) {
            return;
        }
        let [program, other] = [(); 2].map(|()| share(64 * MIB, Held::default()));
        other.account.javascript.fill_to_the_mark_for_tests();
        assert!(code::wait_for_room(other.slot, &Cell::new(Duration::ZERO)));
        program.gets_room_to_stop(112 * MIB, false);
        assert!(to_stop::has_the_turn(program.slot));
        let waits = || {
            let before = counts::counts().waits_for_code;
            program.waits_for_code.set(Some(Duration::ZERO));
            program.wait_for_room_for_code();
            counts::counts().waits_for_code - before
        };
        assert_eq!(waits(), 1);
        assert!(to_stop::has_the_turn(program.slot));
        other.account.javascript.fill_for_tests();
        assert_eq!(waits(), 1);
        assert!(!to_stop::has_the_turn(program.slot));
    }

    /// Objects can take more addresses than bytes. So the heap is not full when the share is, nobody has told the program to stop, and V8 cannot
    /// go on without what it asks for.
    #[test]
    fn whoever_has_the_turn_is_stopped_with_what_its_last_try_gets_past_its_share() {
        if !is_alone(
            "heap::tests::whoever_has_the_turn_is_stopped_with_what_its_last_try_gets_past_its_share",
        ) {
            return;
        }
        let ([program, _other], _rest) = two_that_run();
        program.known_bytes.set(10 * MIB);
        program.gets_room_to_stop(0, false);
        assert!(!program.may_open(100 * MIB));
        assert!(!program.account.is_over(), "some of it may be garbage");
        program.refusal.last_try();
        // V8 can come back for less, or find a place: so nobody is stopped for nothing.
        let leave_nobodys = |bytes: usize| {
            let open = CHARGED.load(Ordering::Relaxed) + bytes;
            STEPS.store((open / PIECE) as u64, Ordering::Relaxed);
        };
        leave_nobodys(200 * MIB);
        assert!(!program.may_open(100 * MIB));
        assert!(!program.account.is_over());
        leave_nobodys(0);
        program.refusal.last_try();
        assert!(program.may_open(100 * MIB));
        assert!(program.account.is_over());
    }

    #[test]
    fn who_goes_past_its_share_leaves_a_place_for_what_a_turn_gives() {
        if !is_alone("heap::tests::who_goes_past_its_share_leaves_a_place_for_what_a_turn_gives") {
            return;
        }
        let [program, stopped] = [(); 2].map(|()| share(64 * MIB, Held::default()));
        let steps = TO_STOP_ALONE / PIECE;
        assert!(has_a_place_for(TO_STOP_ALONE));
        // Objects can take many addresses and few bytes.
        let has = |program: &Share, addresses| {
            finds(program, addresses);
            program.known_bytes.set(10 * MIB);
        };
        has(&program, program.addresses);
        assert!(program.may_open(PIECE), "nobody needs the rest");
        for at in (0..OWNERS.len()).step_by(steps) {
            mark_open(at..at + 1);
        }
        assert!(!has_a_place_for(TO_STOP_ALONE));
        assert!(!program.may_open(PIECE));
        assert!(!program.account.is_over(), "some of it may be garbage");
        // What it has already is no reason to stop it, also if V8 has opened that and asked nobody.
        has(&program, program.addresses + 2 * PIECE);
        assert!(program.leaves_a_place(0) && program.hold(0));

        // The other one has all of its share, and goes on past that if it is told to stop.
        has(&stopped, stopped.addresses - PIECE);
        assert!(stopped.may_open(PIECE));
        assert!(!stopped.may_open(PIECE));
        stopped.account.stop();
        // More than the few steps that it gets whoever has the room.
        assert!(stopped.may_open(2 * PIECE));

        // The turn is for the place itself.
        program.gets_room_to_stop(0, false);
        program.refusal.last_try();
        assert!(program.may_open(100 * MIB));
        assert!(program.account.is_over());
    }

    /// V8 can come to its limit, or find no place, and never ask before. And nobody waits for the turn for ever.
    #[test]
    fn who_finds_no_place_left_is_stopped_with_its_last_try_and_not_lost() {
        if !is_alone(
            "heap::tests::who_finds_no_place_left_is_stopped_with_its_last_try_and_not_lost",
        ) {
            return;
        }
        let program = share(64 * MIB, Held::default());
        finds(&program, program.addresses);
        program.known_bytes.set(10 * MIB);
        for at in (0..OWNERS.len()).step_by(TO_STOP_ALONE / PIECE) {
            mark_open(at..at + 1);
        }
        to_stop::tests::has_the_turn_for_long(SLOTS - 1);
        program.time_to_wait_to_stop.set(Duration::ZERO);
        program.gets_room_to_stop(64 * MIB, false);
        assert!(!program.is_full(64 * MIB), "nobody stops it before");
        let steps = STEPS.load(Ordering::Relaxed);
        assert!(program.may_open(20 * MIB));
        assert!(program.account.is_over());
        assert_eq!(
            STEPS.load(Ordering::Relaxed),
            steps + (20 * MIB / PIECE) as u64
        );
    }

    #[test]
    fn a_page_past_the_share_needs_no_more_than_the_place_beside_it() {
        if !is_alone("heap::tests::a_page_past_the_share_needs_no_more_than_the_place_beside_it") {
            return;
        }
        let program = share(64 * MIB, Held::default());
        finds(&program, program.addresses);
        program.known_bytes.set(10 * MIB);
        for block in &OPEN {
            block.store(1, Ordering::SeqCst);
        }
        for block in &OPEN[100..100 + blocks_for_a_place(TO_STOP_ALONE)] {
            block.store(0, Ordering::SeqCst);
        }
        assert!(program.may_open(PIECE));
        assert!(!program.may_open(2 * PIECE), "that is a large one");
    }

    /// Nothing that is given back could help then.
    #[test]
    fn nothing_is_emptied_for_a_place_if_the_shares_leave_no_room() {
        if !crate::run::tests::is_alone_with_flag(
            "heap::tests::nothing_is_emptied_for_a_place_if_the_shares_leave_no_room",
            "--memory-pool-timeout=3600",
        ) {
            return;
        }
        let mut isolate = counts::isolate(v8::CreateParams::default());
        let program = share(8 * MIB, Held::default());
        let rest = SHARED_HEAP_BYTES - program.addresses - HEAP_CUSHION;
        let _rest = share(rest, Held::default());
        assert_eq!(lock().taken, SHARED_HEAP_BYTES);
        let _inside = program.enter();
        program.run(&mut isolate);
        finds(&program, program.addresses);
        program.known_bytes.set(2 * MIB);
        finds_no_place_for(&program, 100 * MIB);
        assert!(!lock().is_short(100 * MIB));
        let before = counts::counts().isolates;
        assert!(!program.count(&mut isolate, true));
        program.gets_room_to_stop(0, true);
        assert!(to_stop::has_the_turn(program.slot));
        assert!(!program.count(&mut isolate, true));
        assert_eq!(counts::counts().isolates, before);
    }

    /// For a program that has entered and does not run yet, so nothing is refused. Many addresses and few bytes. The context has all of that.
    fn opens_many_steps(
        program: &Rc<Share>,
        isolate: &mut v8::Isolate,
        arrays: usize,
    ) -> v8::Global<v8::Context> {
        let context = {
            v8::scope!(let scope, isolate);
            let context = counts::context(scope);
            let scope = &mut v8::ContextScope::new(scope, context);
            let source = format!(
                "globalThis.all = [];
                for (let i = 0; i < {arrays}; i++) {{
                    const a = new Array(40_000).fill(1.5);
                    a.length = 10;
                    all.push(a);
                }}"
            );
            run(scope, &source);
            v8::Global::new(scope, context)
        };
        isolate.low_memory_notification();
        program.run(isolate);
        assert!(program.measure(isolate).addresses > program.addresses);
        context
    }

    fn goes_past_its_share(
        program: &Rc<Share>,
        isolate: &mut v8::Isolate,
    ) -> v8::Global<v8::Context> {
        let context = opens_many_steps(program, isolate, 240);
        assert!(program.hold(0));
        context
    }

    /// V8 can come to its limit, or find no place, and never ask before.
    fn goes_on_if_only_kept_pages_were_in_the_way(has_the_turn: bool) {
        let mut isolate = counts::isolate(v8::CreateParams::default());
        let program = share(8 * MIB, Held::default());
        let _inside = program.enter();
        let _context = goes_past_its_share(&program, &mut isolate);
        leaves_no_place();
        when_the_store_is_empty(|| {
            for block in &OPEN[100..120] {
                block.store(0, Ordering::SeqCst);
            }
        });
        if !has_the_turn {
            to_stop::tests::has_the_turn_for_long(SLOTS - 1);
            program.time_to_wait_to_stop.set(Duration::ZERO);
        }
        program.gets_room_to_stop(7 * MIB, false);
        assert_eq!(to_stop::has_the_turn(program.slot), has_the_turn);
        assert!(!program.is_full(7 * MIB));
        assert!(program.count(&mut isolate, true));
        assert!(program.may_open(PIECE));
        assert!(!program.account.is_over());
    }

    #[test]
    fn nobody_is_stopped_for_kept_pages_that_v8_did_not_ask_about() {
        if crate::run::tests::is_alone_with_flag(
            "heap::tests::nobody_is_stopped_for_kept_pages_that_v8_did_not_ask_about",
            "--memory-pool-timeout=3600",
        ) {
            goes_on_if_only_kept_pages_were_in_the_way(false);
        }
    }

    /// Nobody asked then, and V8 collects up to seven times in a row.
    #[test]
    fn the_store_is_emptied_once_for_a_place_in_each_last_try() {
        if !crate::run::tests::is_alone_with_flag(
            "heap::tests::the_store_is_emptied_once_for_a_place_in_each_last_try",
            "--memory-pool-timeout=3600",
        ) {
            return;
        }
        let mut isolate = counts::isolate(v8::CreateParams::default());
        let program = share(8 * MIB, Held::default());
        let _inside = program.enter();
        let _context = goes_past_its_share(&program, &mut isolate);
        leaves_no_place();
        let mut made = |is_full| {
            let before = counts::counts().isolates;
            assert!(program.count(&mut isolate, is_full), "it asks for nothing");
            counts::counts().isolates - before
        };
        assert_eq!(made(true), 0, "it is no last try");
        for _ in 0..2 {
            assert!(!program.is_full(7 * MIB));
            assert_eq!(made(false), 0, "all garbage is collected next");
            assert_eq!([(); 7].map(|()| made(true)), [1, 0, 0, 0, 0, 0, 0]);
        }
        // Nothing helps if the shares leave no room.
        let taken = std::mem::replace(&mut lock().taken, SHARED_HEAP_BYTES);
        assert!(!program.is_full(7 * MIB));
        assert!(!lock().is_short(PIECE));
        assert_eq!(made(true), 0);
        lock().taken = SHARED_HEAP_BYTES - PIECE;
        assert_eq!(made(true), 1, "there is room for a page");
        lock().taken = taken;
    }

    /// What was in the way of a place is still there after that.
    fn is_emptied_for_a_place_after_something_else(has_the_turn: bool) {
        let mut isolate = counts::isolate(v8::CreateParams::default());
        let program = share(8 * MIB, Held::default());
        let _inside = program.enter();
        let _context = goes_past_its_share(&program, &mut isolate);
        if has_the_turn {
            program.gets_room_to_stop(7 * MIB, false);
        }
        assert_eq!(to_stop::has_the_turn(program.slot), has_the_turn);
        let mut made_beside = |bytes: usize| {
            let steps = (bytes / PIECE) as u64;
            STEPS.fetch_add(steps, Ordering::Relaxed);
            let before = counts::counts().isolates;
            assert!(program.count(&mut isolate, true), "it asks for nothing");
            STEPS.fetch_sub(steps, Ordering::Relaxed);
            counts::counts().isolates - before
        };

        // For room, while there is a place.
        assert!(!program.is_full(7 * MIB));
        let too_much = if has_the_turn {
            LEFT_OPEN + PIECE
        } else {
            ROOM - lock().taken
        };
        assert_eq!(made_beside(too_much), 1);
        leaves_no_place();
        assert_eq!([(); 3].map(|()| made_beside(0)), [1, 0, 0]);

        // There was no room for the isolate that does it.
        assert!(!program.is_full(7 * MIB));
        assert_eq!(made_beside(RANGE_BYTES), 0);
        assert_eq!([(); 3].map(|()| made_beside(0)), [1, 0, 0]);
    }

    #[test]
    fn the_store_is_emptied_for_a_place_after_it_was_for_something_else() {
        if crate::run::tests::is_alone_with_flag(
            "heap::tests::the_store_is_emptied_for_a_place_after_it_was_for_something_else",
            "--memory-pool-timeout=3600",
        ) {
            is_emptied_for_a_place_after_something_else(false);
        }
    }

    #[test]
    fn the_store_is_emptied_for_a_place_in_a_turn_after_it_was_for_something_else() {
        if crate::run::tests::is_alone_with_flag(
            "heap::tests::the_store_is_emptied_for_a_place_in_a_turn_after_it_was_for_something_else",
            "--memory-pool-timeout=3600",
        ) {
            is_emptied_for_a_place_after_something_else(true);
        }
    }

    /// V8 gives a program pages that it has kept, and asks nobody. They count as nobody's already.
    #[test]
    fn pages_past_a_share_make_the_range_no_shorter_than_it_is() {
        if !crate::run::tests::is_alone_with_flag(
            "heap::tests::pages_past_a_share_make_the_range_no_shorter_than_it_is",
            "--memory-pool-timeout=3600",
        ) {
            return;
        }
        let mut isolate = counts::isolate(v8::CreateParams::default());
        let program = share(8 * MIB, Held::default());
        let _inside = program.enter();
        let _context = opens_many_steps(&program, &mut isolate, 480);
        assert!(program.beyond.get() > 40 * MIB && program.more.get() == 0);
        let _other = share(3100 * MIB, Held::default());
        let next = 40 * MIB;
        pretend_open(ROOM - lock().taken - next - 20 * MIB - nobodys());
        assert!(!lock().is_short(next));
        finds_no_place_for(&program, next);
        let mut made = |is_full| {
            let before = counts::counts().isolates;
            assert!(!program.count(&mut isolate, is_full));
            counts::counts().isolates - before
        };
        assert_eq!(made(false), 0);
        assert_eq!([(); 7].map(|()| made(true)), [1, 0, 0, 0, 0, 0, 0]);
    }

    /// It keeps what it has once had past its share, though that is promised to a run that waits.
    #[test]
    fn kept_pages_are_given_back_for_what_a_program_had_before() {
        if !crate::run::tests::is_alone_with_flag(
            "heap::tests::kept_pages_are_given_back_for_what_a_program_had_before",
            "--memory-pool-timeout=3600",
        ) {
            return;
        }
        let mut isolate = counts::isolate(v8::CreateParams::default());
        let program = share(8 * MIB, Held::default());
        let _inside = program.enter();
        let context = goes_past_its_share(&program, &mut isolate);
        {
            v8::scope!(let scope, &mut isolate);
            let context = v8::Local::new(scope, &context);
            run(
                &mut v8::ContextScope::new(scope, context),
                "all.length -= 10;",
            );
        }
        let had = program.more.get();
        isolate.low_memory_notification();
        let has = program.measure(&mut isolate).addresses;
        assert!(has > program.addresses && has + PIECE <= program.addresses + had);
        assert_eq!(program.more.get(), had);
        let awaited = SHARED_HEAP_BYTES - program.addresses - HEAP_CUSHION;
        let _awaited = Claim::new(awaited, Held::default()).unwrap();
        assert!(program.hold(PIECE));
        finds_no_place_for(&program, PIECE);
        when_the_store_is_empty(|| {
            for block in &OPEN[100..120] {
                block.store(0, Ordering::SeqCst);
            }
        });
        assert!(program.count(&mut isolate, true));
    }

    /// Another one takes the place as soon as it sees that somebody was charged for a piece in it.
    #[test]
    fn whoever_is_charged_for_a_piece_is_not_refused_it_after_that() {
        if !crate::run::tests::is_alone_with_flag(
            "heap::tests::whoever_is_charged_for_a_piece_is_not_refused_it_after_that",
            "--memory-pool-timeout=3600",
        ) {
            return;
        }
        let mut isolate = counts::isolate(v8::CreateParams::default());
        let program = share(8 * MIB, Held::default());
        let _inside = program.enter();
        let _context = goes_past_its_share(&program, &mut isolate);
        let (taken, more) = (lock().taken, program.more.get());
        for _ in 0..200 {
            finds_no_place_for(&program, 40 * MIB);
            when_the_store_is_empty(|| {
                for block in &OPEN[100..130] {
                    block.store(0, Ordering::SeqCst);
                }
            });
            let is_over = AtomicBool::new(false);
            let is_held = thread::scope(|threads| {
                threads.spawn(|| {
                    while !is_over.load(Ordering::Acquire) {
                        if lock().taken > taken {
                            leaves_no_place();
                            break;
                        }
                    }
                });
                let is_held = program.count(&mut isolate, true);
                is_over.store(true, Ordering::Release);
                is_held
            });
            assert!(is_held || (lock().taken, program.more.get()) == (taken, more));
            program.refusal.granted();
            assert!(program.count(&mut isolate, true));
            assert_eq!((lock().taken, program.more.get()), (taken, more));
        }
    }

    /// With the turn, while another thread makes a module: `is_made` returns when that is over. Only then can V8 give back what it keeps.
    pub(crate) fn has_kept_pages_given_back_after_a_module(is_made: impl FnOnce()) {
        let mut isolate = counts::isolate(v8::CreateParams::default());
        let program = share(8 * MIB, Held::default());
        let _inside = program.enter();
        let _context = goes_past_its_share(&program, &mut isolate);
        leaves_no_place();
        program.gets_room_to_stop(7 * MIB, false);
        assert!(to_stop::has_the_turn(program.slot));
        assert!(!program.is_full(7 * MIB));
        let before = counts::counts().isolates;
        assert!(program.count(&mut isolate, true));
        assert_eq!(counts::counts().isolates, before, "it did not wait");
        is_made();
        when_the_store_is_empty(|| {
            for block in &OPEN[100..120] {
                block.store(0, Ordering::SeqCst);
            }
        });
        assert!(program.count(&mut isolate, true));
        assert!(program.may_open(PIECE));
        assert!(!program.account.is_over());
    }

    /// Others would be refused what it does not get.
    #[test]
    fn nobody_is_charged_for_a_piece_that_leaves_no_place() {
        if !crate::run::tests::is_alone_with_flag(
            "heap::tests::nobody_is_charged_for_a_piece_that_leaves_no_place",
            "--memory-pool-timeout=3600",
        ) {
            return;
        }
        let mut isolate = counts::isolate(v8::CreateParams::default());
        let program = share(8 * MIB, Held::default());
        let _inside = program.enter();
        let _context = goes_past_its_share(&program, &mut isolate);
        let (taken, more) = (lock().taken, program.more.get());
        assert!(
            program.is_within_limit(40 * MIB),
            "it would be refused for that"
        );
        finds_no_place_for(&program, 40 * MIB);
        assert_eq!((lock().taken, program.more.get()), (taken, more));
        let meanwhile = Rc::new(Cell::new(0));
        let sees = meanwhile.clone();
        when_the_store_is_empty(move || sees.set(lock().taken));
        assert!(!program.count(&mut isolate, true));
        assert_eq!(meanwhile.get(), taken);
        assert_eq!((lock().taken, program.more.get()), (taken, more));
    }

    /// V8 collects several times for one last try. The program is charged for the piece the first time, and another one takes the place while the
    /// store is emptied after that.
    fn keeps_a_piece_that_it_is_charged_for(has_the_turn: bool) {
        let mut isolate = counts::isolate(v8::CreateParams::default());
        let program = share(8 * MIB, Held::default());
        let _inside = program.enter();
        let _context = goes_past_its_share(&program, &mut isolate);
        finds_no_place_for(&program, 40 * MIB);
        if has_the_turn {
            program.gets_room_to_stop(0, true);
        }
        assert_eq!(to_stop::has_the_turn(program.slot), has_the_turn);
        for block in &OPEN[100..130] {
            block.store(0, Ordering::SeqCst);
        }
        assert!(program.leaves_a_place(40 * MIB) && program.hold(40 * MIB));
        pretend_open(if has_the_turn {
            LEFT_OPEN + PIECE
        } else {
            ROOM - lock().taken
        });
        when_the_store_is_empty(leaves_no_place);
        let before = counts::counts().isolates;
        assert!(program.count(&mut isolate, true));
        assert_eq!(counts::counts().isolates, before + 1);
        assert!(!program.leaves_a_place(40 * MIB));
    }

    #[test]
    fn whoever_is_charged_for_a_piece_keeps_it_when_the_store_is_emptied() {
        if crate::run::tests::is_alone_with_flag(
            "heap::tests::whoever_is_charged_for_a_piece_keeps_it_when_the_store_is_emptied",
            "--memory-pool-timeout=3600",
        ) {
            keeps_a_piece_that_it_is_charged_for(false);
        }
    }

    #[test]
    fn whoever_is_charged_for_a_piece_keeps_it_when_the_store_is_emptied_in_a_turn() {
        if crate::run::tests::is_alone_with_flag(
            "heap::tests::whoever_is_charged_for_a_piece_keeps_it_when_the_store_is_emptied_in_a_turn",
            "--memory-pool-timeout=3600",
        ) {
            keeps_a_piece_that_it_is_charged_for(true);
        }
    }

    /// There is a place for a page all the time, and not for that beside it.
    fn gets_a_large_piece_if_only_kept_pages_were_in_the_way(has_the_turn: bool) {
        let mut isolate = counts::isolate(v8::CreateParams::default());
        let program = share(8 * MIB, Held::default());
        let _inside = program.enter();
        let _context = goes_past_its_share(&program, &mut isolate);
        for block in &OPEN {
            block.fetch_or(1, Ordering::SeqCst);
        }
        let open_a_place = |blocks| {
            for block in &OPEN[100..100 + blocks] {
                block.store(0, Ordering::SeqCst);
            }
        };
        open_a_place(blocks_for_a_place(TO_STOP_ALONE));
        assert!(!program.may_open(40 * MIB));
        assert!(program.is_last_try());
        if has_the_turn {
            program.gets_room_to_stop(0, true);
        }
        assert_eq!(to_stop::has_the_turn(program.slot), has_the_turn);
        when_the_store_is_empty(move || {
            open_a_place(blocks_for_a_place(TO_STOP_ALONE + 40 * MIB));
        });
        assert!(program.count(&mut isolate, true));
    }

    #[test]
    fn kept_pages_in_the_way_of_a_large_piece_are_given_back_too() {
        if crate::run::tests::is_alone_with_flag(
            "heap::tests::kept_pages_in_the_way_of_a_large_piece_are_given_back_too",
            "--memory-pool-timeout=3600",
        ) {
            gets_a_large_piece_if_only_kept_pages_were_in_the_way(false);
        }
    }

    #[test]
    fn kept_pages_in_the_way_of_a_large_piece_are_given_back_in_a_turn() {
        if crate::run::tests::is_alone_with_flag(
            "heap::tests::kept_pages_in_the_way_of_a_large_piece_are_given_back_in_a_turn",
            "--memory-pool-timeout=3600",
        ) {
            gets_a_large_piece_if_only_kept_pages_were_in_the_way(true);
        }
    }

    #[test]
    fn whoever_has_the_turn_is_not_stopped_for_kept_pages_either() {
        if crate::run::tests::is_alone_with_flag(
            "heap::tests::whoever_has_the_turn_is_not_stopped_for_kept_pages_either",
            "--memory-pool-timeout=3600",
        ) {
            goes_on_if_only_kept_pages_were_in_the_way(true);
        }
    }

    #[test]
    fn nobody_is_stopped_for_a_place_that_kept_pages_are_in() {
        if !crate::run::tests::is_alone_with_flag(
            "heap::tests::nobody_is_stopped_for_a_place_that_kept_pages_are_in",
            "--memory-pool-timeout=3600",
        ) {
            return;
        }
        let mut isolate = counts::isolate(v8::CreateParams::default());
        let program = share(8 * MIB, Held::default());
        // Before the program is entered: nothing is refused then, and this comes near to the end of its bytes.
        {
            v8::scope!(let scope, &mut isolate);
            let context = counts::context(scope);
            fill(&mut v8::ContextScope::new(scope, context));
        }
        let _inside = program.enter();
        program.run(&mut isolate);
        assert!(program.measure(&mut isolate).addresses > program.addresses);
        for at in (0..OWNERS.len()).step_by(TO_STOP_ALONE / PIECE) {
            mark_open(at..at + 1);
        }
        let asks_a_last_time = || {
            // For something else than before.
            program.refusal.granted();
            assert!(!program.may_open(PIECE));
            assert!(program.is_last_try());
        };
        asks_a_last_time();
        assert!(!lock().is_short(PIECE));
        assert!(!program.count(&mut isolate, true), "there is no place");
        when_the_store_is_empty(|| {
            for block in &OPEN[100..120] {
                block.store(0, Ordering::SeqCst);
            }
        });
        asks_a_last_time();
        assert!(program.count(&mut isolate, true));
        assert!(!program.account.is_over());
    }

    #[test]
    fn who_has_less_than_it_once_had_leaves_a_place_too() {
        if !is_alone("heap::tests::who_has_less_than_it_once_had_leaves_a_place_too") {
            return;
        }
        let program = share(64 * MIB, Held::default());
        finds(&program, program.addresses + 8 * PIECE);
        program.known_bytes.set(10 * MIB);
        // A collection gave that back, and what is counted for it past its share stays.
        program.known_addresses.set(program.addresses);
        assert!(program.hold(PIECE) && program.more.get() == 8 * PIECE);
        for at in (0..OWNERS.len()).step_by(TO_STOP_ALONE / PIECE) {
            mark_open(at..at + 1);
        }
        assert!(!program.may_open(PIECE));
    }

    #[test]
    fn a_large_piece_past_the_share_leaves_a_place_too() {
        if !is_alone("heap::tests::a_large_piece_past_the_share_leaves_a_place_too") {
            return;
        }
        let program = share(512 * MIB, Held::default());
        finds(&program, program.addresses);
        program.known_bytes.set(10 * MIB);
        // The only place has a step less than 512 MiB.
        for at in (0..OWNERS.len()).step_by(TO_STOP_ALONE / PIECE) {
            if at != 4 * TO_STOP_ALONE / PIECE {
                mark_open(at..at + 1);
            }
        }
        assert!(has_a_place_for(TO_STOP_ALONE + 200 * MIB));
        assert!(!program.may_open(300 * MIB));
        assert!(!program.account.is_over(), "some of it may be garbage");
        assert!(program.may_open(200 * MIB));
    }

    /// V8 has no limit for the request it has come to its own for.
    #[test]
    fn pages_count_against_the_limit() {
        if !is_alone("heap::tests::pages_count_against_the_limit") {
            return;
        }
        let program = program();
        let opens = |pages| (0..pages).all(|_| program.may_open(PIECE));
        assert!(opens((64 * MIB + HEAP_CUSHION) / PIECE));
        assert!(!opens(1));
        assert!(!program.account.is_over());
    }

    #[test]
    fn a_stopped_program_gets_a_few_more_pages() {
        if !is_alone("heap::tests::a_stopped_program_gets_a_few_more_pages") {
            return;
        }
        let program = program();
        let opens = |pages| (0..pages).all(|_| program.may_open(PIECE));
        // Stopped for its time, it may be far from its limit, inside a long call that ends soon.
        program.account.stop();
        assert!(opens((64 * MIB + HEAP_CUSHION) / PIECE));
        // And past that.
        assert!(opens(AFTER_STOP / PIECE));
        assert!(!opens(1));
    }

    #[test]
    fn a_stopped_program_gets_1_gib_of_large_objects() {
        if !is_alone("heap::tests::a_stopped_program_gets_1_gib_of_large_objects") {
            return;
        }
        let program = program();
        program.account.stop();
        let most = 64 * MIB + HEAP_CUSHION + LARGE_AFTER_STOP;
        assert!(program.may_open(most / 2));
        assert!(program.may_open(most / 2));
        assert!(!program.may_open(2 * PIECE));
    }
}
