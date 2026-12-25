//! The memory all heaps of the process share: 4 GiB of addresses.
//!
//! V8 ends the process if it finds no room there while it makes an isolate or collects garbage, and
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
//! | V8 opens a piece for a program: a page, or a large object | [`Share::may_open`] charges its share before. One that would pass it needs [`Share::hold`]. |
//! | V8 opens a piece while it collects garbage | Nobody's until the count after that. It cannot be refused, and [`SPARE`] is there for it. |
//! | An isolate is made, and its state loaded | [`Room::make`] charges its share before for what that takes: [`Held`]. |
//! | An isolate is made that no run waits for, and its state loaded | [`Room::ahead`]: nobody's, and only if there is room beside all shares. |
//! | V8 gives a program a page it kept, of this program or of another | V8 asks nobody. The page was nobody's, and stays that until the next count. It does so only with pages for small objects: `--no-large-page-pool` in [`V8_FLAGS`](crate::V8_FLAGS). |
//! | V8 collects garbage and keeps the pages | [`Share::count`]: they are nobody's from then on. If that is too much, V8 has to let go of them at once. |
//! | An isolate ends | Its share is free, and the pages V8 keeps are nobody's. |
//! | V8 closes a piece, on any thread | [`close`]. Its share is charged for it until the next count. |
//! | V8 closes the end of a large object that was cut short | Its last step stays open, and [`close`] remembers whose that is. |
//!
//! The shares grow in two places only, [`Claim::take`] and [`Share::hold`], and both look at the whole sum.
//!
//! Machine code is not in this range, see [`Claim`].
//!
//! **Not closed:** programs can leave the range full of holes, so that a neighbour finds no room for a
//! large object although there is enough in all: seen for 8 MiB, with 2.5 GiB open. That one is then lost, with the
//! limit `memory`. An isolate that no run waits for never has a part in that: see [`has_a_place`].
//!
//! The functions V8 calls here run under its locks. They allocate nothing, do not call V8, and hold our
//! lock for a few steps only.

use std::cell::Cell;
use std::ffi::c_void;
use std::ops::Range;
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicU16, AtomicU64, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::allocator::Refusal;
use crate::limits::HEAP_CUSHION;
use crate::malloc::{self, Account};
use crate::setup::MOST_IN_OBJECTS;
use crate::{Error, Limits, counts, kept_pages, spare};

const MIB: usize = 1024 * 1024;

const RANGE_BYTES: usize = 1 << 32;

/// What limits are checked against: the range that all heaps in one process have together when V8
/// compresses pointers, less room for what V8 itself keeps there.
const SHARED_HEAP_BYTES: usize = if cfg!(feature = "ptrcomp") {
    3584 * MIB
} else {
    // No limit, but less than a `Hold` needs.
    usize::MAX - 1
};

/// The end of the range that programs cannot take. It is for collecting garbage, and for the parts of a new
/// isolate that V8 does not take from the pages it keeps.
const SPARE: usize = 128 * MIB;

/// All that programs can have open.
const ROOM: usize = RANGE_BYTES - SPARE;

/// More than those parts of an isolate without a snapshot.
const NEW_ISOLATE: usize = 8 * MIB;

/// An isolate that no run waits for is made only if so much is left beside it, and goes when less than half of that is.
/// So it is gone before a program is short of what it has.
pub(crate) const ENOUGH_FOR_A_SPARE: usize = 128 * MIB;

/// V8 gives out the range in these steps. A page for small objects is one of them.
const PIECE: usize = 256 * 1024;

/// The least that V8 opens for an object with a piece to itself. The object has more than
/// `kMaxRegularHeapObjectSize`, half a piece, and V8 rounds up to pages of the system.
const LARGE_OBJECT: usize = PIECE / 2 + PAGE;

/// Of the system. Where it is larger than this we count too much, never too little.
const PAGE: usize = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    16 * 1024
} else {
    4096
};

struct Heap {
    /// Of the runs whose end was not said yet.
    claimed: usize,
    /// Of the isolates that exist, but not that of [`warm_up`](crate::warm_up), which is small and has no
    /// share. Can hold a run more than `claimed`: its end was said, but its isolate is still there.
    taken: usize,
    /// One bit for each [`Share`] that exists.
    slots: u64,
    /// By slot, the programs that run.
    programs: [Option<v8::IsolateHandle>; SLOTS],
    leaving: Leaving,
    /// In no order; each has its turn. Grows in [`with_a_place`] only.
    queue: Vec<Place>,
    next_turn: u64,
}

impl Heap {
    /// Whether the shares and what is nobody's leave no room for `more`.
    fn is_short(&self, more: usize) -> bool {
        cfg!(feature = "ptrcomp") && self.taken + more + nobodys() > ROOM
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

/// Runs begin in the order they were accepted, except that one may go before others if it leaves
/// them what they need. So a run waits only for those that were accepted before it: mostly for the isolates
/// of runs that had ended by then, but see `Claim::new` and [`Share::hold`].
#[derive(Clone, Copy)]
struct Place {
    turn: u64,
    needs: usize,
}

static HEAP: Mutex<Heap> = Mutex::new(Heap {
    claimed: 0,
    taken: 0,
    slots: 0,
    programs: [const { None }; SLOTS],
    leaving: Leaving::No,
    queue: Vec::new(),
    next_turn: 0,
});
static CHANGED: Condvar = Condvar::new();

/// A run that waits could begin if less than this were nobody's. 0: none waits for that. The most if several do.
///
/// V8 can close pages of its own accord, on a thread of its own, and nothing else may happen after that.
static ENOUGH_BELOW: AtomicUsize = AtomicUsize::new(0);

/// Whoever holds this waits for nothing, so a lost thread may take it. Not for `malloc` either: in a
/// build that does not count, a lost thread may keep its lock, and then nobody could say that the process
/// is leaving.
fn lock() -> MutexGuard<'static, Heap> {
    HEAP.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The lock, with room for one more in the queue.
fn with_a_place() -> MutexGuard<'static, Heap> {
    loop {
        let needed = {
            let heap = lock();
            if heap.queue.len() < heap.queue.capacity() {
                return heap;
            }
            2 * heap.queue.len() + 8
        };
        let mut larger = Vec::with_capacity(needed);
        let mut heap = lock();
        if heap.queue.capacity() < needed {
            larger.append(&mut heap.queue);
            std::mem::swap(&mut heap.queue, &mut larger);
        }
        // Before the smaller one is given back.
        drop(heap);
    }
}

impl Heap {
    fn queue(&mut self, needs: usize) -> Place {
        let turn = self.next_turn;
        self.next_turn += 1;
        let place = Place { turn, needs };
        self.queue.push(place);
        place
    }

    /// Whether it was there.
    fn unqueue(&mut self, place: Place) -> bool {
        let at = self.queue.iter().position(|it| it.turn == place.turn);
        at.map(|at| self.queue.swap_remove(at)).is_some()
    }

    /// What the runs need that wait or are about to.
    fn awaited(&self) -> usize {
        let runs = self.queue.iter().filter(|it| it.needs != HOLD);
        runs.map(|it| it.needs).sum()
    }

    /// Whether there is a share for it, whatever is open now.
    fn may_begin(&self, place: Place) -> bool {
        let up_to_it = self.queue.iter().filter(|it| it.turn <= place.turn);
        let needed = up_to_it.fold(0, |sum: usize, it| sum.saturating_add(it.needs));
        self.leaving == Leaving::No && needed <= SHARED_HEAP_BYTES - self.taken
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

/// Whether what live isolates may take, and what the runs need that wait, is no more than half of the heap. Then the
/// next run finds room for its share, unless many come at once or it asks for more than half.
pub(crate) fn is_half_free() -> bool {
    let heap = lock();
    heap.taken + heap.awaited() <= SHARED_HEAP_BYTES / 2
}

/// Runs that have their share: those whose isolate is being made or taken down too.
pub(crate) fn how_many_run() -> usize {
    lock().slots.count_ones() as usize
}

/// Call it before V8 starts. On macOS the first use of a `Condvar` takes memory, and [`wake`] is also called inside of V8:
/// for that memory a program could be lost with our lock. That can come before any run has waited: the first one that finds
/// too little room has the others counted before it does.
pub(crate) fn get_ready() {
    CHANGED.notify_all();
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
    GIVEN_UP.fetch_add(1, Ordering::Relaxed);
    wake();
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

// So a run waits for its share, but never for ever: it fits into an empty process, whatever its limit is.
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
/// Not shared out yet, see <https://github.com/rifty-labs/isotape/issues/3>: the 512 MiB that machine code has of
/// its own for all programs together. If they are full, a regular expression ends its program as if the
/// heap were full.
pub(crate) struct Claim {
    heap_bytes: usize,
    held: Held,
    /// What it claims, until the end was said.
    claimed: Mutex<Option<usize>>,
    place: Place,
}

impl Claim {
    /// The service counts the same, so it never asks for more than there is.
    pub(crate) fn new(heap_bytes: usize, held: Held) -> Result<Self, Error> {
        let asked = share_of(heap_bytes, held);
        let mut heap = with_a_place();
        let left = SHARED_HEAP_BYTES - heap.claimed;
        if asked > left {
            return Err(Error::NoHeapLeft { asked, left });
        }
        heap.claimed += asked;
        Ok(Self {
            heap_bytes,
            held,
            claimed: Mutex::new(Some(asked)),
            place: heap.queue(asked),
        })
    }

    /// Waits until runs that have ended gave back enough, and programs what they have beyond their shares.
    /// `None` if the process is about to end, or if `is_cancelled` says so; see [`wake`]. `let_go` gives back what the
    /// thread of the run has and can do without. It comes before all else that makes room, and before the run waits: others
    /// may need that room, and cannot ask for it.
    pub(crate) fn take(
        &self,
        account: &Arc<Account>,
        is_cancelled: impl Fn() -> bool,
        let_go: impl FnOnce(),
    ) -> Option<Rc<Share>> {
        let addresses = self.place.needs;
        let mut let_go = Some(let_go);
        // What was nobody's when the run had tried all it can to make that less, and `GIVEN_UP` before it did. `None` also if
        // it may have tried too early.
        // Known gap, for which there is no test: both numbers can be the same though the store is not empty. A program gets
        // pages from it and gives them back before it was counted. Or V8 opens as much for a collection of garbage as it leaves
        // after it, and the program is charged for the same as before. The run waits until one of the numbers changes.
        let mut tried = None;
        let mut heap = lock();
        loop {
            if heap.leaving == Leaving::Said || is_cancelled() {
                heap.unqueue(self.place);
                // `wake` wakes all at once. One behind this one may have looked first, found it still in the
                // queue and gone back to sleep. No test can force that order.
                CHANGED.notify_all();
                return None;
            }
            let may_begin = heap.may_begin(self.place);
            if may_begin && !heap.is_short(addresses) {
                break;
            }
            if let Some(let_go) = let_go.take() {
                drop(heap);
                let_go();
                heap = lock();
                continue;
            }
            if may_begin {
                let given_up = GIVEN_UP.load(Ordering::Relaxed);
                if tried != Some((nobodys(), given_up)) {
                    drop(heap);
                    let given_back = GIVEN_BACK.load(Ordering::Acquire);
                    make_room(addresses);
                    let left = nobodys();
                    // Read last: `charge` adds to it before `nobodys` can show what it gave back.
                    let is_all = GIVEN_BACK.load(Ordering::Relaxed) == given_back;
                    tried = is_all.then_some((left, given_up));
                    // Anything may have changed meanwhile.
                    heap = lock();
                    continue;
                }
                if !heap.is_short_until_closed(addresses) {
                    continue;
                }
            }
            heap = CHANGED.wait(heap).unwrap_or_else(PoisonError::into_inner);
        }
        heap.unqueue(self.place);
        heap.taken += addresses;
        // Without a range there can be more programs than slots, and nobody asks whose a piece is.
        let slot = (heap.slots.trailing_ones() as usize).min(SLOTS - 1);
        heap.slots |= 1 << slot;
        let is_tight = heap.is_tight();
        drop(heap);
        if is_tight {
            spare::let_go();
        }
        Some(Rc::new(Share {
            heap_bytes: self.heap_bytes,
            addresses,
            more: Cell::new(0),
            slot,
            // What a state says need not be true.
            known_bytes: Cell::new(self.held.bytes.min(self.heap_bytes)),
            known_code: Cell::new(0),
            known_addresses: Cell::new(self.held.addresses.min(addresses)),
            since: Cell::new(0),
            marked: Cell::default(),
            charged: Cell::new(0),
            has_begun: Cell::new(false),
            is_collecting: Cell::new(false),
            is_asked: Cell::new(false),
            is_past_limit: Cell::new(false),
            refused: Cell::new(0),
            steps_to_stop: Cell::new(4),
            refusal: Refusal::default(),
            account: account.clone(),
        }))
    }

    /// The end of the run is about to be said.
    pub(crate) fn release(&self) {
        let claimed = self
            .claimed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(claimed) = claimed else {
            return;
        };
        let mut heap = lock();
        heap.claimed -= claimed;
        // Still there if the run never got as far as to wait for its share.
        if heap.unqueue(self.place) {
            CHANGED.notify_all();
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.release();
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
    /// The machine code it held then. It is not in the range, and V8 counts it against the limit.
    known_code: Cell<usize>,
    known_addresses: Cell<usize>,
    /// Pieces opened since then.
    since: Cell<usize>,
    /// All its marks in [`OWNERS`] are within these steps.
    marked: Cell<Range<usize>>,
    /// Its part of [`CHARGED`]. Never more than `addresses` and `more` together.
    charged: Cell<usize>,
    /// Everything the program starts from is there.
    has_begun: Cell<bool>,
    /// V8 is collecting garbage.
    is_collecting: Cell<bool>,
    /// The addresses ran out after a small collection, and V8 was asked for a full one.
    is_asked: Cell<bool>,
    /// See [`is_full`](Self::is_full).
    is_past_limit: Cell<bool>,
    /// The size of the piece that was refused last.
    refused: Cell<usize>,
    /// See [`may_go_on_to_stop`](Self::may_go_on_to_stop). For all programs together less than a part of [`SPARE`].
    steps_to_stop: Cell<usize>,
    refusal: Refusal,
    account: Arc<Account>,
}

/// What has to happen after a collection of garbage.
#[derive(Debug, PartialEq)]
pub(crate) enum After {
    Enough,
    /// The addresses run out. Some of what the program has may be garbage that a small collection does not see.
    CollectAll,
    /// The program has more than there is for it.
    Stop,
}

impl Share {
    /// `addresses` are open for this program. What is beyond its share stays nobody's.
    fn charge(&self, addresses: usize) {
        let charged = addresses.min(self.addresses + self.more.get());
        let before = self.charged.replace(charged);
        // After what V8 has opened was counted, and `nobodys` reads in the other order. So a piece is nobody's for a
        // moment rather than missing.
        if charged >= before {
            CHARGED.fetch_add(charged - before, Ordering::Release);
        } else {
            // First, so that whoever finds less charged finds this too.
            GIVEN_BACK.fetch_add(1, Ordering::Release);
            CHARGED.fetch_sub(before - charged, Ordering::Release);
        }
    }

    /// From now on what is opened on this thread counts for this program, until the result is dropped.
    /// Nothing is refused before [`run`](Self::run).
    pub(crate) fn enter(self: &Rc<Self>) -> Inside {
        INSIDE.set(Rc::as_ptr(self));
        Inside(self.clone())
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
    pub(crate) fn run(&self, isolate: &v8::Isolate) {
        self.has_begun.set(true);
        if !cfg!(feature = "ptrcomp") {
            return;
        }
        let mut heap = lock();
        heap.programs[self.slot] = Some(isolate.thread_safe_handle());
        // Only if the state had more than it says.
        let is_short = heap.is_short(0);
        let is_awaited = heap.awaited() > 0;
        drop(heap);
        if is_short {
            make_room(0);
        } else if is_awaited {
            // Whoever waits could not have us counted while the state was loaded, and may wait for just that.
            isolate
                .thread_safe_handle()
                .request_interrupt(count_now, ptr::null_mut());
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
        self.refusal.collecting();
    }

    /// V8 has collected garbage, of the whole heap if `is_full`.
    pub(crate) fn collected(&self, isolate: &mut v8::Isolate, is_full: bool) -> After {
        let is_enough = self.count(isolate, is_full);
        self.is_collecting.set(false);
        match (is_enough, is_full) {
            (true, _) => {
                self.is_asked.set(false);
                After::Enough
            }
            (false, true) => After::Stop,
            (false, false) if self.is_asked.replace(true) => After::Enough,
            (false, false) => After::CollectAll,
        }
    }

    /// See [`Refusal::is_last_try`].
    pub(crate) fn is_last_try(&self) -> bool {
        self.refusal.is_last_try()
    }

    /// V8 cannot make an object and is about to collect garbage for it a last time. Whether that is because the
    /// heap is full. `limit`: what V8 lets the old objects have now.
    ///
    /// V8 announces it in the same way if it finds no place in the range, and does not always ask us before. It lets
    /// go of the pages of ended programs then, and there may be a place. If the program has far less than its limit,
    /// we cannot tell. Then it goes on, and is stopped if it has more than its limit later.
    pub(crate) fn is_full(&self, limit: usize) -> bool {
        if !cfg!(feature = "ptrcomp") {
            // There is no range, and nothing is counted.
            return true;
        }
        let known = self.known_bytes.get() + self.known_code.get() + self.since.get();
        let is_full = known + PIECE >= limit;
        if !is_full {
            self.is_past_limit.set(true);
        }
        is_full
    }

    /// The program is stopped for its heap. V8 may have a large object to make first, for which it collects no
    /// more garbage.
    pub(crate) fn stopped(&self) {
        self.account.stop();
    }

    /// The program asks for a piece of `len` bytes. Whether it gets it; then it is counted as open.
    fn may_open(&self, len: usize) -> bool {
        let is_granted = self.may_hold(len) && open_for_program(len);
        if is_granted {
            self.refusal.granted();
            self.since.set(self.since.get() + len);
            self.charge(self.known_addresses.get() + self.since.get());
        } else {
            self.refusal.refused();
            self.refused.set(len);
        }
        is_granted
    }

    fn may_hold(&self, len: usize) -> bool {
        let more = self.since.get() + len;
        // V8 keeps its limit for what fits into one step, but not for the step.
        if len <= PIECE {
            return self.hold(len) || self.may_go_on_to_stop();
        }
        if self.known_bytes.get() + more > self.heap_bytes + HEAP_CUSHION && !self.account.is_over()
        {
            if !self.refusal.is_last() {
                // Some of it may be garbage. V8 collects that and asks again.
                return false;
            }
            self.account.stop();
        }
        // Here it is the addresses that run out, and not the heap.
        self.hold(len)
    }

    /// A program that is stopped soon sees that, but it may need a few small objects until then. Without them its
    /// thread would be lost. One that is inside a long call of V8's own code goes on for longer, and is lost.
    fn may_go_on_to_stop(&self) -> bool {
        let left = self.steps_to_stop.get();
        let may = self.account.is_over() && left > 0;
        self.steps_to_stop.set(left - usize::from(may));
        may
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
        // Without that, programs could take turns with the rest, and a run would wait for ever. One that is
        // being stopped soon gives back what it gets, and a refusal would cost its thread.
        let awaited = if self.account.is_over() {
            0
        } else {
            heap.awaited()
        };
        // What the program has beyond its share is nobody's until now, and then no longer.
        let beyond = has - self.charged.get().min(has);
        if more > had
            && (more > (SHARED_HEAP_BYTES - others).saturating_sub(awaited)
                || heap.is_short((more - had).saturating_sub(beyond)))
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

    /// Asks V8 what is on the heap. `isolate` was made after [`enter`](Self::enter).
    pub(crate) fn held(&self, isolate: &mut v8::Isolate) -> Held {
        self.spaces(isolate).0
    }

    /// The same, and the bytes of machine code.
    fn spaces(&self, isolate: &mut v8::Isolate) -> (Held, usize) {
        let (mut bytes, mut large, mut code) = (0, 0, 0);
        for index in 0..isolate.number_of_heap_spaces() {
            let Some(space) = isolate.get_heap_space_statistics(index) else {
                continue;
            };
            match space.space_name().to_bytes() {
                // Not in this range.
                b"code_space" | b"code_large_object_space" => {
                    code += space.space_size();
                    continue;
                }
                // Shared by all.
                b"read_only_space" => continue,
                b"new_large_object_space"
                | b"large_object_space"
                | b"trusted_large_object_space" => {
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
        (held, code)
    }

    /// Finds out what the program has. Some of that can have been nobody's.
    fn measure(&self, isolate: &mut v8::Isolate) -> Held {
        let (held, code) = self.spaces(isolate);
        self.known_bytes.set(held.bytes);
        self.known_code.set(code);
        self.known_addresses.set(held.addresses);
        self.since.set(0);
        self.charge(held.addresses);
        held
    }

    /// After a collection of garbage. Whether the program has what it may.
    fn count(&self, isolate: &mut v8::Isolate, is_full: bool) -> bool {
        // While a state is loaded only a part of it is there. We know all of it from the snapshot.
        if !self.has_begun.get() {
            return true;
        }
        let held = self.measure(isolate);
        let bytes = held.bytes + self.known_code.get();
        let is_past = is_full && self.is_past_limit.get() && bytes > self.heap_bytes;
        // V8 asks for that once more now, and a program that is stopped first keeps its thread.
        let next = if self.refusal.is_last() {
            self.refused.get()
        } else {
            0
        };
        // Here too.
        let mut is_held = self.hold(next);
        let lacks = (held.addresses + next).saturating_sub(self.addresses + self.more.get());
        let heap = lock();
        let (is_short, is_awaited) = (heap.is_short(lacks), !heap.queue.is_empty());
        drop(heap);
        // The pages that V8 has just collected are nobody's now, and V8 would give them to any program.
        if is_short {
            // What it leaves goes with the rest.
            spare::let_go();
            spare::wait_until_it_is_gone();
            empty_the_store();
            is_held = self.hold(next);
            // One that has too much itself asks nobody. Two of them would keep each other counting for ever.
            if is_held && lock().is_short(0) {
                count_all();
            }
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
        let mut heap = lock();
        heap.programs[self.slot] = None;
        heap.taken -= self.addresses + self.more.get();
        heap.slots &= !(1 << self.slot);
        drop(heap);
        CHANGED.notify_all();
        kept_pages::pages_were_left();
    }
}

/// While this is there, no run begins that is accepted later. Its owner is a run whose end is said
/// though its thread is still busy. If it does not come back, the process has to end, and a run
/// that had begun meanwhile could be lost with it, through no fault of its own.
pub(crate) struct Hold(Place);

/// No run needs that much.
const HOLD: usize = usize::MAX;

impl Hold {
    pub(crate) fn new() -> Self {
        // Nobody can leave it that much.
        Self(with_a_place().queue(HOLD))
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        lock().unqueue(self.0);
        CHANGED.notify_all();
    }
}

/// The most addresses that large objects of `bytes` in all can take, for a program that has `marked`: see [`OWNERS`].
///
/// Those in one step each look like any page when V8 opens them. There are no more of them than steps that look so,
/// and each has at least [`LARGE_OBJECT`] of the bytes that are not in steps we know.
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

    /// They belong to the program with this share now. If V8 closes one on another thread meanwhile, its mark may stay. Then too
    /// much is counted, until V8 opens something there or the program is gone.
    pub(crate) fn give_to(self, share: &Share) {
        let steps = marked_ahead();
        for owner in &OWNERS[steps.clone()] {
            let mark = owner.load(Ordering::Relaxed);
            if slot_of(mark) == Some(NO_PROGRAMS_SLOT) {
                own(owner, mark & 0xff00 | (share.slot as u16 + 1));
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

/// See [`Share::enter`].
pub(crate) struct Inside(#[expect(dead_code, reason = "`INSIDE` points to it")] Rc<Share>);

impl Drop for Inside {
    fn drop(&mut self) {
        INSIDE.set(ptr::null());
    }
}

/// Where the range starts. 0 until V8 has reserved it.
static START: AtomicUsize = AtomicUsize::new(0);

/// How many steps of it are open, by whom and for whatever, plus 2^32 times those that isolates which are being
/// made may still open. One number, so that what such an isolate opens goes from one to the other at once.
static STEPS: AtomicU64 = AtomicU64::new(0);

/// What the shares are charged of the steps that are open, in bytes. All together, and never more than the shares have.
static CHARGED: AtomicUsize = AtomicUsize::new(0);

/// How often a program was charged for less than before: it is over or has collected garbage, and V8 has got pages of it.
/// If that comes while a run empties V8's store, it may be too late for that, and has to be done once more. Later the run sees
/// it by [`nobodys`].
static GIVEN_BACK: AtomicU64 = AtomicU64::new(0);

/// How often [`give_up`] was called. [`nobodys`] never shows that.
static GIVEN_UP: AtomicU64 = AtomicU64::new(0);

/// What is open, or promised to an isolate that is being made, and charged to no share. Mostly pages that V8 keeps when a program ends or has collected its
/// garbage, for whoever needs one next. For how long: [`kept_pages`]. If a share is charged for more than is still open, this is
/// too little by as much, and the share has that much less to come.
fn nobodys() -> usize {
    let charged = CHARGED.load(Ordering::Acquire);
    open_or_promised(STEPS.load(Ordering::Relaxed)).saturating_sub(charged)
}

/// Both together.
fn open_or_promised(steps: u64) -> usize {
    ((steps >> 32) + (steps & 0xffff_ffff)) as usize * PIECE
}

/// One bit for each step that is open, by whom and for whatever.
static OPEN: [AtomicU64; RANGE_BYTES / BLOCK] = [const { AtomicU64::new(0) }; RANGE_BYTES / BLOCK];

/// As many steps as a `u64` has bits.
const BLOCK: usize = 64 * PIECE;

/// More than the largest object that V8 can make: a text of 2^29 characters with 2 bytes each, or as many addresses in
/// an array.
const LARGEST_OBJECT: usize = (1 << 30) + BLOCK;

/// Whether the range has a place for the largest object there can be, and for `more` beside it.
///
/// Only then is there an isolate that no run waits for. So it is never in the only place for what a run needs, and nobody has
/// to find out that it is: V8 does not always ask us before it gives up. Small objects of a program do not matter here. V8
/// takes the smallest place that is large enough, so they fill up the holes.
pub(crate) fn has_a_place(more: usize) -> bool {
    let needed = (LARGEST_OBJECT + more).div_ceil(BLOCK);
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

/// These steps are open now. If that takes a place away, the isolate that no run waits for has to go.
fn mark_open(steps: Range<usize>) {
    let mut is_new = false;
    for (block, bits) in bits(steps) {
        // Of two threads that do this at the same time, the later one sees both.
        is_new |= block.fetch_or(bits, Ordering::SeqCst) == 0;
    }
    if is_new && !has_a_place(0) {
        spare::let_go();
    }
}

/// For each step of the range 0, or a mark: whose it was when it was opened, and what we know of it.
///
/// That a large object is there we know of a piece longer than one step, and of one whose end V8 has given back because
/// the object was cut short: see [`mark`]. A step that was opened alone is a [`single`]: a large object, or a page for
/// small ones. Such a page can have come to another program since. A large object cannot: `--no-large-page-pool`.
static OWNERS: [AtomicU16; RANGE_BYTES / PIECE] =
    [const { AtomicU16::new(0) }; RANGE_BYTES / PIECE];

/// For each slot what its program has in the steps that are marked, see [`weight`].
static MARKED: [AtomicU64; SLOTS + 1] = [const { AtomicU64::new(0) }; SLOTS + 1];

/// As many as a `u64` has bits, for [`Heap::slots`].
const SLOTS: usize = 64;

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

fn own(owner: &AtomicU16, mark: u16) {
    // The system can have refused a piece here after we have counted it.
    disown(owner, owner.load(Ordering::Relaxed));
    if let Some(slot) = slot_of(mark) {
        MARKED[slot].fetch_add(weight(mark), Ordering::Relaxed);
    }
    owner.store(mark, Ordering::Relaxed);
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

/// Where the range starts and how much of it is open. For tests.
#[doc(hidden)]
pub fn heap_range() -> (usize, usize) {
    let open = STEPS.load(Ordering::Relaxed) & 0xffff_ffff;
    (START.load(Ordering::Relaxed), open as usize * PIECE)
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
    for (block, bits) in bits(closed.clone()) {
        block.fetch_and(!bits, Ordering::SeqCst);
    }
    for owner in &OWNERS[closed] {
        disown(owner, owner.load(Ordering::Relaxed));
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
}

/// For an isolate whose state takes so many addresses.
fn steps_for_isolate(state: usize) -> u64 {
    (NEW_ISOLATE + state).div_ceil(PIECE) as u64
}

/// Room in the range for the isolate that is being made on this thread. V8 ends the process if it finds none.
pub(crate) struct Room(());

impl Room {
    /// For the isolate of `share`, which is charged for it from now on.
    pub(crate) fn make(share: &Share) -> Self {
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        // Programs keep off the whole of `SPARE`, isolates off half of it.
        let is_short = || {
            cfg!(feature = "ptrcomp")
                && open_or_promised(STEPS.load(Ordering::Relaxed)) > RANGE_BYTES - SPARE / 2
        };
        let steps = share.steps_at_first();
        STEPS.fetch_add(steps << 32, Ordering::Relaxed);
        share.has_isolate();
        if is_short() {
            let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
            if is_short() {
                empty_the_store();
            }
        }
        // Only now: what `empty_the_store` opens is not for this isolate.
        PROMISED.set(steps);
        Self(())
    }

    /// For an isolate that no run waits for: it is nobody's. `None` if less than `beside` would be left with it, or if
    /// the process is about to end.
    pub(crate) fn ahead(beside: usize) -> Option<Self> {
        Self::ahead_if(steps_for_isolate(0), beside, |_| true)
    }

    /// The same with a state, for [`spare`]. Loading it cannot be broken off, so it is begun only if every run that can still
    /// be accepted fits beside it: those have [`SHARED_HEAP_BYTES`] together.
    pub(crate) fn ahead_for_a_state(state: Held) -> Option<Self> {
        let steps = steps_for_isolate(state.addresses);
        Self::ahead_if(steps, ENOUGH_FOR_A_SPARE, |nobodys| {
            !cfg!(feature = "ptrcomp") || nobodys <= ROOM - SHARED_HEAP_BYTES
        })
    }

    /// `may_be`: whether so much may be nobody's with it.
    fn ahead_if(steps: u64, beside: usize, may_be: impl FnOnce(usize) -> bool) -> Option<Self> {
        let needs = steps as usize * PIECE;
        let heap = lock();
        if heap.leaving != Leaving::No
            || heap.is_short(heap.awaited() + needs + beside)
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
fn make_room(more: usize) {
    empty_the_store();
    if lock().is_short(more) {
        count_all();
    }
}

/// Finds out about what is nobody's although a program has it: V8 gave it pages that it had kept, or it came with more
/// than its state says.
fn count_all() {
    for slot in 0..SLOTS {
        // Not under the lock: V8 allocates for that.
        let program = lock().programs[slot].clone();
        if let Some(program) = program {
            program.request_interrupt(count_now, ptr::null_mut());
        }
    }
}

/// V8 calls this between two steps of a program. One that is inside a long call of V8's own code is not counted
/// before that is over, or has collected garbage.
unsafe extern "C" fn count_now(isolate: v8::UnsafeRawIsolatePtr, _: *mut c_void) {
    // SAFETY: V8 passes the isolate that calls, on its own thread, and lets it be asked for its figures here.
    let mut isolate = unsafe { v8::Isolate::from_raw_isolate_ptr(isolate) };
    // SAFETY: as in `may_open`.
    let Some(share) = (unsafe { INSIDE.get().as_ref() }) else {
        return;
    };
    let before = share.charged.get();
    share.measure(&mut isolate);
    let is_held = share.hold(0);
    if share.charged.get() != before {
        // Someone may wait for that. If nothing has changed nobody hears of it: they would ask again.
        wake();
    }
    if !is_held {
        // Some of it may be garbage. If not, the program is stopped after that.
        isolate.low_memory_notification();
    }
}

/// The shares fit into the range, so if it is short of room, V8 keeps pages of programs that have ended.
/// It lets go of them when an isolate hears that memory is short, and no other isolate is at hand.
///
/// V8 keeps some pages of that isolate too. It does not go through [`give_up`]: runs that wait would have each other empty
/// the store for ever.
pub(crate) fn empty_the_store() {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    // The first to go.
    spare::let_go();
    // What this isolate opens is not for the program on this thread, and must not be refused.
    let program = INSIDE.replace(ptr::null());
    malloc::uncounted(|| {
        // Or one could leave its pages after another has emptied the store, and that one would not hear of it.
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
        counts::isolate(v8::CreateParams::default())
            .memory_pressure_notification(v8::MemoryPressureLevel::Critical);
    });
    INSIDE.set(program);
    #[cfg(all(test, feature = "ptrcomp"))]
    tests::the_store_is_empty();
}

#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) mod tests {
    use std::sync::atomic::AtomicBool;
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::run::tests::is_alone;

    thread_local! {
        /// What happens on this thread when it has emptied V8's store the next time.
        static THEN: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
    }

    pub(super) fn the_store_is_empty() {
        if let Some(then) = THEN.take() {
            then();
        }
    }

    /// The share of a run that does not count as accepted any more.
    fn share(heap_bytes: usize, held: Held) -> Rc<Share> {
        let claim = Claim::new(heap_bytes, held).unwrap();
        claim.take(&Arc::default(), || false, || ()).unwrap()
    }

    /// A program in a range that is made up. V8 is not there, and nothing is really opened.
    fn program() -> Rc<Share> {
        START.store(RANGE_BYTES, Ordering::Relaxed);
        share(64 * MIB, Held::default())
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
    fn what_a_new_isolate_has_opened_counts_once() {
        if !is_alone("heap::tests::what_a_new_isolate_has_opened_counts_once") {
            return;
        }
        let program = program();
        let _inside = program.enter();
        program.known_addresses.set(100 * PIECE);
        let room = Room::make(&program);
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
        assert!(begins.is_some());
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
        let free = (LARGEST_OBJECT + more).div_ceil(BLOCK);
        for block in &OPEN[OPEN.len() - free..] {
            block.store(0, Ordering::SeqCst);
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
        drop(Room::make(&first));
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

    #[test]
    fn a_run_that_waits_is_overtaken_by_none_that_needs_its_room() {
        if !is_alone("heap::tests::a_run_that_waits_is_overtaken_by_none_that_needs_its_room") {
            return;
        }
        let first = program();
        let left = SHARED_HEAP_BYTES - first.addresses;
        // It lacks one piece, and the next one would fit.
        let (large, small) = (accepted(left + PIECE), accepted(100 * MIB));
        let is_cancelled = AtomicBool::new(false);
        let account = Arc::default();
        thread::scope(|threads| {
            let large_run = threads.spawn(|| {
                let is_cancelled = || is_cancelled.load(Ordering::Relaxed);
                large.take(&account, is_cancelled, || ()).is_some()
            });
            let small_run = threads.spawn(|| small.take(&account, || false, || ()).is_some());
            assert!(!lock().may_begin(small.place));
            // Once the large one is cancelled nothing holds the small one back.
            is_cancelled.store(true, Ordering::Relaxed);
            wake();
            assert!(!large_run.join().unwrap());
            assert!(small_run.join().unwrap());
        });
        drop(first);
        let heap = lock();
        assert_eq!((heap.awaited(), heap.taken), (0, 0));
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
            let run = threads.spawn(|| waits.take(&Arc::default(), || false, || ()).is_some());
            // It has tried all it can.
            while ENOUGH_BELOW.load(Ordering::Relaxed) == 0 {
                thread::yield_now();
            }
            // Not yet enough.
            assert!(close(RANGE_BYTES, PIECE));
            assert_ne!(ENOUGH_BELOW.load(Ordering::Relaxed), 0);
            assert!(close(RANGE_BYTES + PIECE, PIECE));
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
            let run = threads.spawn(move || waits.take(&Arc::default(), looks, || ()).is_some());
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
        a_run_begins_when(|spare| {
            crate::run::tests::cancelled_with(spare, || {
                // The end of a run that did not begin wakes the others too, and the isolate is still there then. If they
                // came late, they would find it gone by chance.
                while LOOKS.load(Ordering::Relaxed) == 0 {
                    thread::yield_now();
                }
                drop(lock());
            });
        });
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
            run.take(&Arc::default(), is_cancelled, || ()).is_some()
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
        let room = Room::make(&other);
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
        for _ in 0..20 {
            thread::scope(|threads| {
                for _ in 0..4 {
                    threads.spawn(empty_the_store);
                }
            });
            assert_eq!(nobodys(), least);
        }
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
            assert!(run.take(&Arc::default(), is_cancelled, let_go).is_none());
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
            let run = threads.spawn(|| waits.take(&Arc::default(), || false, || ()).is_some());
            while ENOUGH_BELOW.load(Ordering::Relaxed) == 0 {
                thread::yield_now();
            }
            drop(room);
            assert!(run.join().unwrap());
        });
    }

    /// Two programs could take turns with what no share needs, and a run that needs it would never begin.
    #[test]
    fn what_a_run_waits_for_goes_to_no_program() {
        if !is_alone("heap::tests::what_a_run_waits_for_goes_to_no_program") {
            return;
        }
        let first = program();
        let second = program();
        let left = SHARED_HEAP_BYTES - 2 * first.addresses;
        assert!(first.hold(first.addresses + 2 * PIECE));
        let waits = accepted(left);
        assert!(!second.hold(second.addresses + PIECE));
        // Nobody waits for this one, it only keeps others back.
        let hold = Hold::new();
        assert!(!lock().may_begin(waits.place));
        // One that is being stopped gets it. Else its thread would be lost.
        second.account.stop();
        assert!(second.hold(second.addresses + PIECE));
        drop((first, second));
        assert!(waits.take(&Arc::default(), || false, || ()).is_some());
        drop(hold);
        // Now the rest goes to whoever needs it.
        let third = program();
        assert!(third.hold(third.addresses + PIECE));
        drop(third);
        let heap = lock();
        assert_eq!((heap.awaited(), heap.taken), (0, 0));
    }

    #[test]
    fn a_run_does_not_wait_for_those_accepted_after_it() {
        if !is_alone("heap::tests::a_run_does_not_wait_for_those_accepted_after_it") {
            return;
        }
        let run = accepted(100 * MIB);
        let _later = Hold::new();
        assert!(run.take(&Arc::default(), || false, || ()).is_some());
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
        assert!(large().take(&Arc::default(), || false, || ()).is_some());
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
}
