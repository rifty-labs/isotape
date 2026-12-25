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
//! | An isolate is made that no run waits for | [`Room::ahead`]: nobody's, and only if there is room beside all shares. |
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
//! Machine code is not in this range, see [`Claim`].
//!
//! **Not closed:** programs can leave the range full of holes, so that a neighbour finds no room for a
//! large object although there is enough in all: seen for 8 MiB, with 2.5 GiB open. That one is then lost, with the
//! limit `memory`.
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
    // No limit.
    usize::MAX
};

/// The end of the range that programs cannot take. It is for collecting garbage, and for the parts of a new
/// isolate that V8 does not take from the pages it keeps. [`READ_ONLY`] is a part of it that nobody gets.
const SPARE: usize = 128 * MIB;

/// V8 keeps the first part of the range for the objects that all isolates share and nobody changes. They need less than
/// 2 MiB, which count as open. The rest does not, but V8 gives it to nobody.
const READ_ONLY: usize = 16 * MIB;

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

/// What a program that is stopped may still open in pages when it is past its limit and [`HEAP_CUSHION`].
const AFTER_STOP: usize = HEAP_CUSHION / 2;

/// The same in large objects, with the one that it was stopped for: as large as the largest V8 makes.
const LARGE_AFTER_STOP: usize = 1 << 30;

struct Heap {
    /// Of the runs whose end was not said yet.
    claimed: usize,
    /// Of the isolates that exist, but not that of [`warm_up`](crate::warm_up), which is small and has no
    /// share. Can hold a run more than `claimed`: its end was said, but its isolate is still there.
    taken: usize,
    /// Of the runs that were accepted and have no [`Share`] yet. No program grows into that.
    awaited: usize,
    /// By slot, the owners of the shares that exist.
    tenants: [Option<Tenant>; SLOTS],
    leaving: Leaving,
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
    taken: 0,
    awaited: 0,
    tenants: [const { None }; SLOTS],
    leaving: Leaving::No,
    holds: Vec::new(),
    next_turn: 0,
});
static CHANGED: Condvar = Condvar::new();

/// A run that waits could begin if less than this were nobody's. 0: none waits for that. The most if several do.
///
/// V8 can close pages of its own accord, on a thread of its own, and nothing else may happen after that.
static ENOUGH_BELOW: AtomicUsize = AtomicUsize::new(0);

/// For how long a run waits beside programs that go on, for memory that nobody needs any more: pages that V8 has yet to
/// close, or isolates of runs that have ended meanwhile. Far more than either takes. If it is not there by then, a
/// program may have it, which can last as long as that one. [`waits_in_vain`](crate::Counts::waits_in_vain) says how often
/// that was so. No test of this module depends on how long that is: there it is
/// over in a moment, and a wait that lost its bound would never be.
const FREED_WITHIN: Duration = Duration::from_millis(if cfg!(test) { 1 } else { 250 });

/// Whoever holds this waits for nothing, so a lost thread may take it. Not for `malloc` either: in a
/// build that does not count, a lost thread may keep its lock, and then nobody could say that the process
/// is leaving.
fn lock() -> MutexGuard<'static, Heap> {
    HEAP.lock().unwrap_or_else(PoisonError::into_inner)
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

/// Whether what live isolates may take, and what the runs need that wait, is no more than half of the heap. Then the
/// next run finds room for its share, unless many come at once or it asks for more than half.
pub(crate) fn is_half_free() -> bool {
    let heap = lock();
    heap.taken + heap.awaited <= SHARED_HEAP_BYTES / 2
}

/// Runs that have their share: those whose isolate is being made or taken down too.
pub(crate) fn how_many_run() -> usize {
    lock().tenants.iter().flatten().count()
}

/// A run was cancelled: if it waits here, it need not any more.
pub(crate) fn wake() {
    // With the lock, or it could come between the look of the run and its sleep.
    let heap = lock();
    CHANGED.notify_all();
    drop(heap);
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
///
/// Not shared out yet, see <https://github.com/rifty-labs/isotape/issues/3>: the 512 MiB that machine code has of
/// its own for all programs together. If they are full, a regular expression ends its program as if the
/// heap were full.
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
    /// Programs that go on have what it needs.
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
    /// `is_cancelled` ends all that, see [`wake`]. `let_go` gives back what the thread of the run has and can do without. It
    /// comes before all else that makes room, and so before the run is sent away for want of pages.
    pub(crate) fn take(
        &self,
        account: &Arc<Account>,
        is_cancelled: impl Fn() -> bool,
        mut let_go: impl FnMut(),
    ) -> Result<Rc<Share>, Refused> {
        let addresses = self.addresses;
        // What was nobody's when the run had tried all it can to make that less.
        let mut left = None;
        let mut until = None;
        let mut heap = lock();
        loop {
            if heap.leaving == Leaving::Said || is_cancelled() {
                self.is_no_longer_awaited(&mut heap);
                return Err(Refused::NotBegun);
            }
            let mut at_most = None;
            if heap.leaving == Leaving::No && !heap.is_held(self.turn) {
                let has_share = heap.taken + addresses <= SHARED_HEAP_BYTES;
                if has_share && !heap.is_short(addresses) {
                    break;
                }
                if !heap.has_ended(|turn| turn <= self.turn) && heap.has_running() {
                    // What programs have beyond their shares they may keep, so nothing can come of a wait.
                    if !has_share && !heap.has_ended(|_| true) {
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
                if has_share {
                    if left != Some(nobodys()) {
                        drop(heap);
                        let_go();
                        make_room(addresses);
                        left = Some(nobodys());
                        // Anything may have changed meanwhile.
                        heap = lock();
                        continue;
                    }
                    if !heap.is_short_until_closed(addresses) {
                        continue;
                    }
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
        if is_tight {
            spare::let_go();
        }
        Ok(Rc::new(Share {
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
            unsure: Cell::new(0),
            has_begun: Cell::new(false),
            is_collecting: Cell::new(false),
            is_asked: Cell::new(false),
            is_past_limit: Cell::new(false),
            pages_after_stop: Cell::new(0),
            had_after_stop: Cell::new(None),
            lifted: Cell::new(0),
            is_last_lift: Cell::new(false),
            refused: Cell::new(0),
            steps_to_stop: Cell::new(4),
            refusal: Refusal::default(),
            account: account.clone(),
        }))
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
    /// The machine code it held then. It is not in the range, and V8 counts it against the limit.
    known_code: Cell<usize>,
    known_addresses: Cell<usize>,
    /// Pieces opened since then.
    since: Cell<usize>,
    /// All its marks in [`OWNERS`] are within these steps.
    marked: Cell<Range<usize>>,
    /// Its part of [`CHARGED`]. Never more than `addresses` and `more` together.
    charged: Cell<usize>,
    /// Its part of [`UNSURE`].
    unsure: Cell<usize>,
    /// Everything the program starts from is there.
    has_begun: Cell<bool>,
    /// V8 is collecting garbage.
    is_collecting: Cell<bool>,
    /// The addresses ran out after a small collection, and V8 was asked for a full one.
    is_asked: Cell<bool>,
    /// See [`is_full`](Self::is_full).
    is_past_limit: Cell<bool>,
    pages_after_stop: Cell<usize>,
    /// The addresses it had when V8 first collected garbage after the stop, or later in
    /// [`collected_now`](Self::collected_now).
    had_after_stop: Cell<Option<usize>>,
    /// What V8's limit has to be again after [`lift`](Self::lift). 0 if it is.
    lifted: Cell<usize>,
    /// The program is stopped, and V8 gets no other limit.
    is_last_lift: Cell<bool>,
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
    /// The same, and the program does not come to it: it is inside one long call. V8 has to do it before the call goes
    /// on, see [`Share::collected_now`].
    CollectAllNow,
    /// The program has more than there is for it.
    Stop,
    /// It was told to stop and did not, and goes on taking what others may need. Its thread must not go on.
    Lose,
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
            CHARGED.fetch_sub(before - charged, Ordering::Release);
        }
    }

    fn set_unsure(&self, unsure: usize) {
        let before = self.unsure.replace(unsure);
        // Wraps if it is less, and so does the sum.
        UNSURE.fetch_add(unsure.wrapping_sub(before), Ordering::Relaxed);
    }

    /// From now on what is opened on this thread counts for this program, until the result is dropped.
    /// Nothing is refused before [`run`](Self::run).
    pub(crate) fn enter(self: &Rc<Self>) -> Inside {
        INSIDE.set(Rc::as_ptr(self));
        Inside(self.clone())
    }

    /// For its isolate, and what the state brings.
    fn steps_at_first(&self) -> u64 {
        (NEW_ISOLATE + self.known_addresses.get()).div_ceil(PIECE) as u64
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
        if self.goes_on_taking() {
            return After::Lose;
        }
        match (is_enough, is_full) {
            (true, _) => {
                self.is_asked.set(false);
                After::Enough
            }
            (false, true) => After::Stop,
            (false, false) if self.is_asked.replace(true) => {
                // V8 was asked to collect all, and does not come to that: the program is inside one long call.
                if self.takes_from_others() {
                    After::CollectAllNow
                } else {
                    After::Enough
                }
            }
            (false, false) => After::CollectAll,
        }
    }

    /// The garbage was collected as [`After::CollectAllNow`] says.
    pub(crate) fn collected_now(&self, isolate: &mut v8::Isolate) -> After {
        let after = self.collected(isolate, true);
        if after == After::Stop {
            // The call goes on, so the program gets nothing more while it may take from others. This also counts for
            // one that was stopped before and had more then: it could take that much again.
            self.had_after_stop.set(Some(self.known_addresses.get()));
        }
        after
    }

    /// See [`Refusal::is_last_try`].
    pub(crate) fn is_last_try(&self) -> bool {
        let is_last = self.refusal.is_last_try();
        if is_last {
            // V8 may find a place in the pages it has then, and not ask again. The next request has tries of its own.
            self.interrupt(count_now, ptr::null_mut());
        }
        is_last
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
        let known = self.known_bytes.get() + self.known_code.get() + self.since.get();
        let is_full = known + PIECE >= limit;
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
    /// Once the program is stopped, V8 gets that one time more. A call that does not stop when told would go on growing.
    pub(crate) fn lift(&self, current: usize, initial: usize) -> usize {
        let limit = initial + HEAP_CUSHION;
        if !cfg!(feature = "ptrcomp") {
            return limit;
        }
        if self.account.is_over() && self.is_last_lift.replace(true) {
            return current;
        }
        self.lifted.set(limit);
        RANGE_BYTES
    }

    /// The request that V8 announced its last collection for is over. The limit it has to get again, if it has another.
    pub(crate) fn lowered(&self) -> Option<usize> {
        self.refusal.last_try_is_over();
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
        let program = lock().tenants[self.slot]
            .as_ref()
            .and_then(|it| it.isolate.clone());
        if let Some(program) = program {
            program.request_interrupt(callback, data);
        }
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
        // Here it is the addresses that run out, and not the heap.
        self.hold(len) || (len <= PIECE && self.may_go_on_to_stop())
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
        // Without that, a run would find its share taken more often, and be sent away. One that is being stopped soon
        // gives back what it gets, and a refusal would cost its thread.
        let awaited = if self.account.is_over() {
            0
        } else {
            heap.awaited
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

    /// The same, the bytes of machine code, and the addresses it has at least.
    fn spaces(&self, isolate: &mut v8::Isolate) -> (Held, usize, usize) {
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
        let of_large = addresses_of(large, &MARKED[self.slot]);
        let held = Held {
            bytes,
            addresses: bytes - large + of_large.end,
        };
        (held, code, bytes - large + of_large.start)
    }

    /// Finds out what the program has. Some of that can have been nobody's.
    fn measure(&self, isolate: &mut v8::Isolate) -> Held {
        let (held, code, at_least) = self.spaces(isolate);
        self.known_bytes.set(held.bytes);
        self.known_code.set(code);
        self.known_addresses.set(held.addresses);
        self.since.set(0);
        self.charge(held.addresses);
        self.set_unsure(self.charged.get().saturating_sub(at_least));
        held
    }

    /// Whether the program has more than its share, and that leaves the others too little of theirs.
    ///
    /// V8 opens pages while it collects garbage, and nobody can refuse them. After [`lift`](Self::lift) it takes no limit
    /// below what is on the heap and a quarter more, also for a program that is stopped. With a large heap that is more than
    /// [`SPARE`]. [`HEAP_CUSHION`] is for what the others that do the same open until their next count.
    fn takes_from_others(&self) -> bool {
        // What others are charged for and may not have must not hide what this one has.
        let is_short = || lock().is_short(HEAP_CUSHION + UNSURE.load(Ordering::Relaxed));
        if self.known_addresses.get() <= self.addresses + self.more.get() || !is_short() {
            return false;
        }
        // That can be pages of programs that have ended, and nobody pays for those.
        empty_the_store();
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
        // Here too.
        let mut is_held = self.hold(next);
        let lacks = (held.addresses + next).saturating_sub(self.addresses + self.more.get());
        let heap = lock();
        let (is_short, is_awaited) = (heap.is_short(lacks), heap.awaited > 0);
        drop(heap);
        // The pages that V8 has just collected are nobody's now, and V8 would give them to any program.
        if is_short {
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
        self.set_unsure(0);
        let mut heap = lock();
        heap.tenants[self.slot] = None;
        heap.taken -= self.addresses + self.more.get();
        drop(heap);
        CHANGED.notify_all();
        kept_pages::pages_were_left();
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

/// The addresses that large objects of `bytes` in all can take, from the least to the most, for a program that has
/// `marked`: see [`OWNERS`].
///
/// Those in one step each look like any page when V8 opens them. There are no more of them than steps that look so,
/// and each has at least [`LARGE_OBJECT`] of the bytes that are not in steps we know, and at most a whole step.
fn addresses_of(bytes: usize, marked: &AtomicU64) -> Range<usize> {
    let marked = marked.load(Ordering::Relaxed);
    let count = |unit: u64| (marked / unit % (1 << 20)) as usize;
    let rest = bytes.saturating_sub(count(1) * PAGE);
    let most = (rest / LARGE_OBJECT).min(count(SINGLE));
    let least = rest.div_ceil(PIECE).min(most);
    (count(LARGE) + least) * PIECE..(count(LARGE) + most) * PIECE
}

thread_local! {
    // Constant and without a destructor, so that the hooks can read it at any time.
    /// The share of the program whose isolate lives on this thread, or null.
    static INSIDE: Cell<*const Share> = const { Cell::new(ptr::null()) };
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

/// How much of that the programs may not have. We cannot tell a page from a large object that has a step to itself, so a
/// share is charged for the most that its large objects can take: see [`addresses_of`].
static UNSURE: AtomicUsize = AtomicUsize::new(0);

/// What is open, or promised to an isolate that is being made, and charged to no share. Mostly pages that V8 keeps when a program ends or has collected its
/// garbage, for whoever needs one next. For how long: [`kept_pages`]. If a share is charged for more than is still open, this is
/// too little by as much until the next count of that share.
fn nobodys() -> usize {
    let charged = CHARGED.load(Ordering::Acquire);
    open_or_promised(STEPS.load(Ordering::Relaxed)).saturating_sub(charged)
}

/// Both together.
fn open_or_promised(steps: u64) -> usize {
    ((steps >> 32) + (steps & 0xffff_ffff)) as usize * PIECE
}

/// For each step of the range 0, or a mark: whose it was when it was opened, and what we know of it.
///
/// That a large object is there we know of a piece longer than one step, and of one whose end V8 has given back because
/// the object was cut short: see [`mark`]. A step that was opened alone is a [`single`]: a large object, or a page for
/// small ones. Such a page can have come to another program since. A large object cannot: `--no-large-page-pool`.
static OWNERS: [AtomicU16; RANGE_BYTES / PIECE] =
    [const { AtomicU16::new(0) }; RANGE_BYTES / PIECE];

/// For each slot what its program has in the steps that are marked, see [`weight`].
static MARKED: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];

/// For as many programs as there can be, see below.
const SLOTS: usize = 64;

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
    if let Some(share) = program {
        share.marks_steps(steps);
    }
    match (program, owners) {
        (Some(share), [owner]) => own(owner, single(share.slot)),
        (Some(share), [full @ .., last]) => {
            for owner in full {
                own(owner, mark(share.slot, PIECE));
            }
            // V8 has rounded `len` up to whole steps, so this one may hold next to nothing.
            own(last, mark(share.slot, 0));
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

/// Room in the range for the isolate that is being made on this thread. V8 ends the process if it finds none.
pub(crate) struct Room(());

impl Room {
    /// For the isolate of `share`, which is charged for it from now on.
    pub(crate) fn make(share: &Share) -> Self {
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        // Programs keep off the whole of `SPARE`, isolates off half of it.
        let is_short =
            |steps| cfg!(feature = "ptrcomp") && open_or_promised(steps) > RANGE_BYTES - SPARE / 2;
        let steps = share.steps_at_first();
        let promise = steps << 32;
        if is_short(STEPS.fetch_add(promise, Ordering::Relaxed) + promise) {
            // Not while it waits for its turn: `empty_the_store` would take it for an isolate that is being made, and
            // find no room for its own.
            STEPS.fetch_sub(promise, Ordering::Relaxed);
            let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
            if is_short(STEPS.load(Ordering::Relaxed) + promise) {
                empty_the_store();
            }
            STEPS.fetch_add(promise, Ordering::Relaxed);
        }
        share.has_isolate();
        // Only now: what `empty_the_store` opens is not for this isolate.
        PROMISED.set(steps);
        Self(())
    }

    /// For an isolate that no run waits for: it is nobody's. `None` if less than `beside` would be left with it, or if
    /// the process is about to end.
    pub(crate) fn ahead(beside: usize) -> Option<Self> {
        let steps = NEW_ISOLATE.div_ceil(PIECE) as u64;
        let heap = lock();
        if heap.leaving != Leaving::No || heap.is_short(heap.awaited + NEW_ISOLATE + beside) {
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
        let program = lock().tenants[slot]
            .as_ref()
            .and_then(|it| it.isolate.clone());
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
    share.refusal.last_try_is_over();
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
/// Not if the isolate for that may find no room itself: V8 would end the process. What the caller needs is not there then.
/// It is not promised here, unlike with [`Room`]: programs that keep to their share would be refused for it.
pub(crate) fn empty_the_store() {
    static AT_IT: AtomicUsize = AtomicUsize::new(0);
    // The first to go. That needs no room.
    spare::let_go();
    let all = (AT_IT.fetch_add(1, Ordering::Relaxed) + 1) * NEW_ISOLATE;
    if open_or_promised(STEPS.load(Ordering::Relaxed)) + all <= RANGE_BYTES - READ_ONLY {
        let_go_of_kept_pages();
    }
    AT_IT.fetch_sub(1, Ordering::Relaxed);
}

fn let_go_of_kept_pages() {
    // What this isolate opens is not for the program on this thread, and must not be refused.
    let program = INSIDE.replace(ptr::null());
    malloc::uncounted(|| {
        counts::isolate(v8::CreateParams::default())
            .memory_pressure_notification(v8::MemoryPressureLevel::Critical);
    });
    INSIDE.set(program);
}

#[cfg(all(test, feature = "ptrcomp"))]
mod tests {
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::run::tests::is_alone;

    /// The share of a run that does not count as accepted any more.
    fn share(heap_bytes: usize, held: Held) -> Rc<Share> {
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
        let _room = Room::make(&program);
        assert_eq!(counts::counts().isolates - before, 1);
        let all = open_or_promised(STEPS.load(Ordering::Relaxed));
        assert_eq!(all, ROOM + 400 * MIB + NEW_ISOLATE, "and it is promised");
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
        let run = accepted(64 * MIB);
        assert!(Room::ahead(0).is_none(), "a run waits for that room");
        drop(run);
        assert!(program.hold(program.addresses + PIECE));
        assert!(Room::ahead(0).is_none(), "a program has some of it");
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
        let addresses = |bytes, marked| addresses_of(bytes, &AtomicU64::new(marked)).end;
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
        let addresses = |bytes| addresses_of(bytes, &MARKED[program.slot]).end;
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
        assert_eq!(may_open(RANGE_BYTES, kept), Some(true));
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
        assert!(charged - UNSURE.load(Ordering::Relaxed) <= open);

        takes.known_addresses.set(takes.addresses + PIECE);
        takes.charge(takes.addresses + PIECE);
        let nobodys = ROOM - lock().taken - HEAP_CUSHION + 10 * MIB;
        STEPS.fetch_add(
            ((takes.addresses + nobodys) / PIECE) as u64,
            Ordering::Relaxed,
        );
        assert!(!lock().is_short(HEAP_CUSHION), "it is hidden");
        assert!(takes.takes_from_others());
        waits.measure(scope);
        drop(takes);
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
}
