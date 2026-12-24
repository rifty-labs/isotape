//! The memory all heaps of the process share: 4 GiB of addresses.
//!
//! V8 ends the process if it finds no room there while it makes an isolate or collects garbage, and
//! loses a program that gets none for an object. So programs that could need more than there is do not
//! run at the same time: each has a [`Share`]. V8 keeps its own limit for a heap well, except for four
//! things, and those are looked at here, where V8 opens and closes pieces of the range:
//!
//! - **One object of any size.** V8 lets the first large one among the new objects through, whatever the
//!   limit: a string of 1 GiB, or the table of a `Map` that grows. A program that passes its share by one
//!   when the garbage is gone is stopped. It gets the piece all the same if no share needs the room,
//!   because a refusal would cost its thread.
//! - **Addresses that nothing uses.** Pieces come in steps of 256 KiB, and an object of more than 128 KiB
//!   has one to itself. V8 counts only the bytes. What a program takes in this way beyond its share
//!   comes out of what no share needs; if there is nothing, the program is stopped. What the state of a
//!   snapshot wastes is known before, and part of the share.
//! - **Pages of programs that have ended.** V8 keeps them for the next one, up to 16 s. They belong to
//!   nobody. When the range gets short, V8 is made to let them go: a program is refused a piece, V8
//!   then empties this store and asks again. A new isolate cannot be refused anything, so the store is
//!   emptied before.
//! - **What a program takes after it is stopped.** V8 could need more to get to where it stops, so its own limit
//!   is lifted then. Pages are counted here instead. Some functions of V8 go on all the same; whoever grows on in
//!   one loses its thread.
//!
//! What goes on while V8 collects garbage is never refused, and [`SPARE`] is there for it.
//!
//! **Not closed:** programs can leave the range full of holes, so that a neighbour finds no room for one
//! very large object although there is enough in all. That one is then lost, with the limit `memory`.
//!
//! The functions V8 calls here run under its locks. They allocate nothing, do not call V8, and hold our
//! lock for a few steps only.

use std::cell::Cell;
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::allocator::Refusal;
use crate::control::Control;
use crate::limits::HEAP_CUSHION;
use crate::malloc::{self, Account};
use crate::{Error, Limits};

const MIB: usize = 1024 * 1024;

const RANGE_BYTES: usize = 1 << 32;

/// What limits are checked against: the range that all heaps in one process have together when V8
/// compresses pointers, less room for what V8 itself keeps there.
const SHARED_HEAP_BYTES: usize = if cfg!(feature = "ptrcomp") {
    3584 * MIB
} else {
    usize::MAX
};

/// The end of the range that programs cannot take. It is for collecting garbage, and for the parts of a new
/// isolate that V8 does not take from the pages it keeps.
const SPARE: usize = 128 * MIB;

/// More than those parts of an isolate without a snapshot.
const NEW_ISOLATE: usize = 8 * MIB;

/// V8 gives out the range in these steps. A page for small objects is one of them.
const PIECE: usize = 256 * 1024;

/// The least an object has that gets a piece to itself: `kMaxRegularHeapObjectSize`.
const LARGE_OBJECT: usize = PIECE / 2;

/// What a program that is stopped may still open in pages. [`HEAP_CUSHION`] has room for this and for what V8
/// passes the limit by before, see [`limit_for_v8`].
const AFTER_STOP: usize = HEAP_CUSHION / 2;

struct Heap {
    /// Of the runs whose end was not said yet.
    claimed: usize,
    /// Of the isolates that exist. Can hold a run more than `claimed`: its end was said, but its
    /// isolate is still being taken down.
    taken: usize,
    /// Of the runs that wait for their share.
    awaited: usize,
    /// One bit for each [`Share`] that exists.
    slots: u64,
    leaving: Leaving,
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
    slots: 0,
    leaving: Leaving::No,
});
static CHANGED: Condvar = Condvar::new();

fn lock() -> MutexGuard<'static, Heap> {
    HEAP.lock().unwrap_or_else(PoisonError::into_inner)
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
    lock().leaving = Leaving::Said;
    CHANGED.notify_all();
}

/// A run that waits for its share was cancelled.
pub(crate) fn look_again() {
    // Whoever has just looked waits before this lock is free.
    drop(lock());
    CHANGED.notify_all();
}

/// What an isolate holds that has started from a snapshot, before its program begins.
#[derive(Clone, Copy, Default)]
pub(crate) struct Held {
    pub(crate) bytes: usize,
    /// The range it takes for them.
    pub(crate) addresses: usize,
    /// What is not in the space for new objects, machine code included.
    survived: usize,
}

/// A run's claim to a [`Share`].
///
/// It is made when a run is accepted. The share is taken before its isolate is made, and given back when
/// that is gone. Whoever hears of the end of a run may use its share again at once: the claim ends
/// with [`release`](Self::release), and the next run waits until the memory is really there.
///
/// Not counted yet, see <https://github.com/rifty-labs/isotape/issues/3>: machine code, which has 512 MiB of
/// its own for all programs together. If that is full, a regular expression ends its program as if the
/// heap were full.
pub(crate) struct Claim(Mutex<Option<usize>>);

impl Claim {
    /// The service knows the limits of its runs, and not what a state wastes. So that is no part of the
    /// claim: the run waits for it. An error if even an empty process has too little.
    pub(crate) fn new(heap_bytes: usize, held: Held) -> Result<Self, Error> {
        let share = share_of(heap_bytes, held);
        if share > SHARED_HEAP_BYTES {
            return Err(Error::NoHeapLeft {
                asked: share,
                left: SHARED_HEAP_BYTES,
            });
        }
        let asked = heap_bytes + HEAP_CUSHION;
        let mut heap = lock();
        let left = SHARED_HEAP_BYTES - heap.claimed;
        if asked > left {
            return Err(Error::NoHeapLeft { asked, left });
        }
        heap.claimed += asked;
        Ok(Self(Mutex::new(Some(asked))))
    }

    /// The end of the run is about to be said.
    pub(crate) fn release(&self) {
        let share = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        lock().claimed -= share.unwrap_or(0);
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.release();
    }
}

/// The limit, what V8 can pass that by while it stops the program, and what the state wastes.
fn share_of(heap_bytes: usize, held: Held) -> usize {
    heap_bytes + HEAP_CUSHION + (held.addresses - held.bytes)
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
    known_addresses: Cell<usize>,
    /// Pieces opened since then.
    since: Cell<usize>,
    /// What may survive a collection of all garbage.
    most_survivors: usize,
    pages_after_stop: Cell<usize>,
    /// The addresses it took when V8 first collected garbage after the stop.
    at_stop: Cell<Option<usize>>,
    /// Everything the program starts from is there.
    has_begun: Cell<bool>,
    /// V8 is collecting garbage.
    is_collecting: Cell<bool>,
    refusal: Refusal,
    account: Arc<Account>,
}

/// What becomes of a program after V8 has collected garbage.
pub(crate) enum Then {
    GoOn,
    /// It is over its limit.
    Stop,
    /// It was stopped and still grows.
    Lose,
}

impl Share {
    /// Waits until runs that have ended gave back enough, and until there is room for what the state wastes.
    /// `None` if the run is cancelled or the process is about to end.
    pub(crate) fn take(heap_bytes: usize, held: Held, control: &Control) -> Option<Rc<Self>> {
        let addresses = share_of(heap_bytes, held);
        let mut heap = lock();
        heap.awaited += addresses;
        let is_given = loop {
            if heap.leaving == Leaving::Said || control.is_stopped() {
                break false;
            }
            if heap.leaving == Leaving::No && addresses <= SHARED_HEAP_BYTES - heap.taken {
                break true;
            }
            heap = CHANGED.wait(heap).unwrap_or_else(PoisonError::into_inner);
        };
        heap.awaited -= addresses;
        if !is_given {
            return None;
        }
        heap.taken += addresses;
        // Without a range there can be more programs than slots, and nobody asks whose a piece is.
        let slot = (heap.slots.trailing_ones() as usize).min(IN_LONG_PIECES.len() - 1);
        heap.slots |= 1 << slot;
        drop(heap);
        let limits = Limits {
            heap_bytes,
            ..Limits::default()
        };
        Some(Rc::new(Self {
            heap_bytes,
            addresses,
            more: Cell::new(0),
            slot,
            known_bytes: Cell::new(held.bytes),
            known_addresses: Cell::new(held.addresses),
            since: Cell::new(0),
            most_survivors: limits.old_heap_bytes(),
            pages_after_stop: Cell::new(0),
            at_stop: Cell::new(None),
            has_begun: Cell::new(false),
            is_collecting: Cell::new(false),
            refusal: Refusal::default(),
            account: control.memory.clone(),
        }))
    }

    /// From now on what is opened on this thread counts for this program, until the result is dropped.
    /// Nothing is refused before [`run`](Self::run).
    pub(crate) fn enter(self: &Rc<Self>) -> Inside {
        INSIDE.set(Rc::as_ptr(self));
        Inside {
            _share: self.clone(),
        }
    }

    /// Everything the program starts from is on the heap.
    pub(crate) fn run(&self) {
        self.has_begun.set(true);
    }

    /// Whether what is opened on this thread is for the program, and not for V8's own work.
    fn is_running(&self) -> bool {
        self.has_begun.get() && !self.is_collecting.get()
    }

    /// V8 begins to collect garbage.
    pub(crate) fn collecting(&self) {
        self.is_collecting.set(true);
        self.refusal.collecting();
    }

    /// V8 has collected garbage, `all` of it or some.
    pub(crate) fn collected(&self, isolate: &mut v8::Isolate, all: bool) -> Then {
        let survived = self.count(isolate);
        self.is_collecting.set(false);
        if self.account.is_over() {
            if self.has_grown_since_the_stop() {
                return Then::Lose;
            }
        } else if all && survived > self.most_survivors {
            // V8's own limit is a little higher, see `limit_for_v8`.
            return Then::Stop;
        }
        Then::GoOn
    }

    /// Some functions of V8 do not stop when told, and what they make gets its pages while garbage is
    /// collected, when nothing can be refused.
    fn has_grown_since_the_stop(&self) -> bool {
        let now = self.known_addresses.get();
        let at_stop = self.at_stop.get().unwrap_or(now);
        self.at_stop.set(Some(at_stop));
        now > at_stop.max(self.addresses + self.more.get()) + AFTER_STOP
    }

    /// See [`Refusal::is_last_try`].
    pub(crate) fn is_last_try(&self) -> bool {
        self.refusal.is_last_try()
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
        } else {
            self.refusal.refused();
        }
        is_granted
    }

    fn may_hold(&self, len: usize) -> bool {
        let more = self.since.get() + len;
        if len <= PIECE {
            // V8 keeps its limit for these until the program is stopped. From then on it has none, and the
            // program needs a few to get to where V8 can stop it.
            if !self.account.is_over() {
                return true;
            }
            let pages = self.pages_after_stop.get() + len;
            self.pages_after_stop.set(pages);
            return pages <= AFTER_STOP;
        }
        if self.known_bytes.get() + more > self.heap_bytes + HEAP_CUSHION && !self.account.is_over()
        {
            if !self.refusal.is_last() {
                // Some of it may be garbage. V8 collects that and asks again.
                return false;
            }
            self.account.stop();
        }
        self.hold(self.known_addresses.get() + more)
    }

    /// The program needs `addresses`. False if they are more than its share and there is no rest.
    fn hold(&self, addresses: usize) -> bool {
        let more = addresses.saturating_sub(self.addresses);
        let had = self.more.get();
        if more == had {
            return true;
        }
        let mut heap = lock();
        let others = heap.taken - had;
        // Without `awaited`, programs could take turns with the rest, and a run would wait for ever. One that is
        // being stopped soon gives back what it gets, and a refusal would cost its thread.
        let awaited = if self.account.is_over() {
            0
        } else {
            heap.awaited
        };
        if more > had && more > (SHARED_HEAP_BYTES - others).saturating_sub(awaited) {
            return false;
        }
        heap.taken = others + more;
        drop(heap);
        self.more.set(more);
        if more < had {
            CHANGED.notify_all();
        }
        true
    }

    /// Asks V8 what is on the heap. `isolate` was made after [`enter`](Self::enter).
    pub(crate) fn held(&self, isolate: &mut v8::Isolate) -> Held {
        let (mut bytes, mut large, mut survived) = (0, 0, 0);
        for index in 0..isolate.number_of_heap_spaces() {
            let Some(space) = isolate.get_heap_space_statistics(index) else {
                continue;
            };
            let name = space.space_name().to_bytes();
            if !name.starts_with(b"new_") && name != b"read_only_space" {
                survived += space.space_size();
            }
            match name {
                // Not in this range, or shared by all.
                b"code_space" | b"code_large_object_space" | b"read_only_space" => continue,
                b"new_large_object_space"
                | b"large_object_space"
                | b"trusted_large_object_space" => {
                    large += space.space_size();
                }
                _ => {}
            }
            bytes += space.space_size();
        }
        Held {
            bytes,
            addresses: bytes - large + addresses_of(large, &IN_LONG_PIECES[self.slot]),
            survived,
        }
    }

    /// After a collection of garbage. Returns the size of what is not in the space for new objects.
    fn count(&self, isolate: &mut v8::Isolate) -> usize {
        // While a state is loaded only a part of it is there. We know all of it from the snapshot.
        if !self.has_begun.get() {
            return 0;
        }
        let held = self.held(isolate);
        self.known_bytes.set(held.bytes);
        self.known_addresses.set(held.addresses);
        self.since.set(0);
        // A program that is stopped takes no more, except for the object it is at.
        if !self.account.is_over() && !self.hold(held.addresses) {
            self.account.stop();
        }
        held.survived
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        // V8 may keep a few long pieces for others. From here on they are nobody's.
        if IN_LONG_PIECES[self.slot].load(Ordering::Relaxed) != 0 {
            for owner in &OWNERS {
                if slot_of(owner.load(Ordering::Relaxed)) == Some(self.slot) {
                    disown(owner);
                }
            }
        }
        let mut heap = lock();
        heap.taken -= self.addresses + self.more.get();
        heap.slots &= !(1 << self.slot);
        drop(heap);
        CHANGED.notify_all();
    }
}

/// The most addresses that large objects of `bytes` in all can take, of which `long` are in pieces longer
/// than one step.
///
/// Those we have seen. The others look like any page when V8 opens them. Each has more than
/// [`LARGE_OBJECT`], so they take at most twice their bytes.
fn addresses_of(bytes: usize, long: &AtomicU64) -> usize {
    let long = long.load(Ordering::Relaxed) as usize;
    let (steps, pieces) = (long >> 32, long & 0xffff_ffff);
    // The last step of a piece may hold next to nothing.
    let in_long = (steps - pieces) * PIECE;
    steps * PIECE + bytes.saturating_sub(in_long).div_ceil(LARGE_OBJECT) * PIECE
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

/// The limit V8 gets for what survives. If more than ours survives, [`Share::collected`] stops the program right
/// after a collection of all garbage. At its own limit V8 would first collect up to seven times more, which
/// nothing can interrupt. V8 begins to collect all garbage when what survived and the space for new objects
/// together reach its limit, so that is still about ours.
pub(crate) fn limit_for_v8(limits: &Limits) -> usize {
    limits.old_heap_bytes() + limits.young_heap_bytes() * 3 / 2
}

/// The limit for V8 once the program is stopped. A table that grows needs its old size and twice that at the same
/// time. V8 has to let that through, or the thread is lost: here it is counted, see [`Share::may_open`].
pub(crate) fn limit_after_stop(initial: usize) -> usize {
    if cfg!(feature = "ptrcomp") {
        RANGE_BYTES
    } else {
        initial + HEAP_CUSHION
    }
}

/// See [`Share::enter`].
pub(crate) struct Inside {
    _share: Rc<Share>,
}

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

/// Both together.
fn open_or_promised(steps: u64) -> usize {
    ((steps >> 32) + (steps & 0xffff_ffff)) as usize * PIECE
}

/// For each step of the range: 0, or the slot of the program that opened a long piece there, plus one.
/// [`FIRST`] marks where the piece starts.
static OWNERS: [AtomicU8; RANGE_BYTES / PIECE] = [const { AtomicU8::new(0) }; RANGE_BYTES / PIECE];
const FIRST: u8 = 1 << 7;

/// For each slot what its program has in pieces longer than one step: the steps times 2^32, plus the
/// number of pieces.
static IN_LONG_PIECES: [AtomicU64; 64] = [const { AtomicU64::new(0) }; 64];

// Each program has a slot, and a mark fits into a byte.
const _: () = assert!(
    !cfg!(feature = "ptrcomp")
        || SHARED_HEAP_BYTES / (Limits::MIN_HEAP_BYTES + HEAP_CUSHION) <= IN_LONG_PIECES.len()
);

fn slot_of(mark: u8) -> Option<usize> {
    usize::from(mark & !FIRST).checked_sub(1)
}

/// What one step of a long piece counts.
fn weight(mark: u8) -> u64 {
    (1 << 32) + u64::from(mark & FIRST != 0)
}

/// Whoever takes the mark away takes it off the count, so that happens once.
fn disown(owner: &AtomicU8) {
    let mark = owner.swap(0, Ordering::Relaxed);
    if let Some(slot) = slot_of(mark) {
        IN_LONG_PIECES[slot].fetch_sub(weight(mark), Ordering::Relaxed);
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

/// Where the range starts and how much of it is open. For tests.
#[doc(hidden)]
pub fn heap_range() -> (usize, usize) {
    let open = STEPS.load(Ordering::Relaxed) & 0xffff_ffff;
    (START.load(Ordering::Relaxed), open as usize * PIECE)
}

/// The steps of the range that these addresses begin in.
fn steps(start: usize, len: usize) -> Option<&'static [AtomicU8]> {
    let range = START.load(Ordering::Relaxed);
    let from = start
        .checked_sub(range)
        .filter(|from| range != 0 && *from < RANGE_BYTES)?;
    OWNERS.get(from.div_ceil(PIECE)..(from + len).div_ceil(PIECE))
}

/// V8 is about to open `len` bytes from `start`. Whether it may, or `None` if they are not in the range.
///
/// If the system then refuses them, they stay counted. We would refuse too much then, never too
/// little.
///
/// V8 also asks here to make a large object longer in place. After a refusal it does not collect garbage
/// but at once asks for a new piece of the new length, which puts [`Refusal`] right.
pub(crate) fn may_open(start: usize, len: usize) -> Option<bool> {
    let owners = steps(start, len)?;
    // SAFETY: `Inside` keeps the share alive while the pointer is set, and only this thread sets it.
    let program = unsafe { INSIDE.get().as_ref() };
    if let Some(share) = program.filter(|share| share.is_running()) {
        if !share.may_open(owners.len() * PIECE) {
            return Some(false);
        }
    } else {
        let steps = owners.len() as u64;
        let promised = PROMISED.get().min(steps);
        PROMISED.set(PROMISED.get() - promised);
        // More than what is taken off is there: this thread has promised it.
        STEPS.fetch_add(steps.wrapping_sub(promised << 32), Ordering::Relaxed);
    }
    if let Some(share) = program.filter(|_| owners.len() > 1) {
        for (at, owner) in owners.iter().enumerate() {
            let mark = share.slot as u8 + 1 + if at == 0 { FIRST } else { 0 };
            IN_LONG_PIECES[share.slot].fetch_add(weight(mark), Ordering::Relaxed);
            owner.store(mark, Ordering::Relaxed);
        }
    }
    Some(true)
}

/// V8 is about to close them, on any thread. Whether they are in the range.
pub(crate) fn close(start: usize, len: usize) -> bool {
    let Some(owners) = steps(start, len) else {
        return false;
    };
    owners.iter().for_each(disown);
    STEPS.fetch_sub(owners.len() as u64, Ordering::Relaxed);
    true
}

/// Counts `len` more as open unless less than [`SPARE`] would be left then.
fn open_for_program(len: usize) -> bool {
    let steps = (len / PIECE) as u64;
    let before = STEPS.fetch_add(steps, Ordering::Relaxed);
    let fits = open_or_promised(before) + len <= RANGE_BYTES - SPARE;
    if !fits {
        STEPS.fetch_sub(steps, Ordering::Relaxed);
    }
    fits
}

thread_local! {
    // As `INSIDE`.
    /// The steps that the isolate which is being made on this thread may still open.
    static PROMISED: Cell<u64> = const { Cell::new(0) };
}

/// Room in the range for the isolate that is being made on this thread. V8 ends the process if it finds none.
pub(crate) struct Room(());

impl Room {
    /// For an isolate that starts with `addresses` of the range.
    pub(crate) fn make(addresses: usize) -> Self {
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        // Programs keep off the whole of `SPARE`, isolates off half of it.
        let is_short = || {
            cfg!(feature = "ptrcomp")
                && open_or_promised(STEPS.load(Ordering::Relaxed)) > RANGE_BYTES - SPARE / 2
        };
        let steps = (NEW_ISOLATE + addresses).div_ceil(PIECE) as u64;
        STEPS.fetch_add(steps << 32, Ordering::Relaxed);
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
}

impl Drop for Room {
    fn drop(&mut self) {
        STEPS.fetch_sub(PROMISED.replace(0) << 32, Ordering::Relaxed);
    }
}

/// The shares fit into the range, so if it is short of room, V8 keeps pages of programs that have ended.
/// It lets go of them when an isolate hears that memory is short, and no other isolate is at hand.
pub(crate) fn empty_the_store() {
    malloc::uncounted(|| {
        v8::Isolate::new(v8::CreateParams::default())
            .memory_pressure_notification(v8::MemoryPressureLevel::Critical);
    });
}

#[cfg(all(test, feature = "ptrcomp"))]
mod tests {
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::run::tests::is_alone;

    fn control() -> Control {
        Control::new(Duration::MAX, Duration::MAX, Account::default())
    }

    /// A program in a range that is made up. V8 is not there, and nothing is really opened.
    fn program() -> Rc<Share> {
        START.store(RANGE_BYTES, Ordering::Relaxed);
        Share::take(64 * MIB, Held::default(), &control()).unwrap()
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
        assert_ne!(IN_LONG_PIECES[slot].load(Ordering::Relaxed), 0);
        drop((inside, first));
        let second = program();
        assert_eq!(second.slot, slot);
        assert_eq!(IN_LONG_PIECES[slot].load(Ordering::Relaxed), 0);
        assert!(close(RANGE_BYTES, 4 * PIECE));
        assert_eq!(IN_LONG_PIECES[slot].load(Ordering::Relaxed), 0);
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
        let room = Room::make(100 * PIECE);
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
        let control = control();
        thread::scope(|threads| {
            let waits = threads.spawn(|| {
                let share = Share::take(left - HEAP_CUSHION, Held::default(), &control);
                share.is_some()
            });
            while lock().awaited == 0 {
                thread::yield_now();
            }
            assert!(!second.hold(second.addresses + PIECE));
            // One that is being stopped gets it. Else its thread would be lost.
            second.account.stop();
            assert!(second.hold(second.addresses + PIECE));
            drop(second);
            drop(first);
            assert!(waits.join().unwrap());
        });
        let heap = lock();
        assert_eq!((heap.awaited, heap.taken), (0, 0));
    }

    /// V8 keeps its limit for pages until the stop, and has none from then on.
    #[test]
    fn a_stopped_program_gets_a_few_more_pages() {
        if !is_alone("heap::tests::a_stopped_program_gets_a_few_more_pages") {
            return;
        }
        let program = program();
        let opens = |pages| (0..pages).all(|_| program.may_open(PIECE));
        assert!(opens(1000));
        program.stopped();
        assert!(opens(AFTER_STOP / PIECE));
        assert!(!opens(1));
    }

    /// It can be over its share at the stop, which is why it is stopped.
    #[test]
    fn a_stopped_program_is_lost_for_what_it_takes_after_the_stop() {
        if !is_alone("heap::tests::a_stopped_program_is_lost_for_what_it_takes_after_the_stop") {
            return;
        }
        let program = program();
        let grown_to = |addresses| {
            program.known_addresses.set(addresses);
            program.has_grown_since_the_stop()
        };
        program.stopped();
        let at_stop = 2 * program.addresses;
        assert!(!grown_to(at_stop));
        assert!(!grown_to(at_stop + AFTER_STOP));
        assert!(grown_to(at_stop + AFTER_STOP + PIECE));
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
}
