//! Memory V8 takes in pages of its own, past the `ArrayBuffer` allocator: `WebAssembly.Memory`
//! and resizable `ArrayBuffer`s and `SharedArrayBuffer`s.
//!
//! V8 first reserves addresses for the greatest size, without access, on the thread that runs
//! the program. That is how we know whose they are. It then opens as much of them as the buffer
//! holds, always from the start, and gives them back in one piece, maybe on another thread. See
//! `src/objects/backing-store.cc`: `TryAllocateAndPartiallyCommitMemory`,
//! `GrowWasmMemoryInPlace`, `ResizeInPlace`, `GrowInPlace` and the destructor.
//!
//! A buffer that shrinks stays charged for the most it has held until it is gone. V8 may fail
//! to take the pages back, and we would not hear of it.
//!
//! **The machine code of WebAssembly** comes in pages of its own too. V8 ends the process if it is
//! refused, so it is not: it counts as working memory of the program, see `malloc`. V8 commits it
//! function by function on the program's thread. It stays counted until the program ends, even if V8
//! gives it back before.
//!
//! Everything here runs inside V8, maybe under its locks. So nothing is allocated, V8 is not
//! called, and our one lock is held for a look-up only.

use std::cell::Cell;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::allocator::Budget;
use crate::malloc;

/// Buffers of this kind that one program can have at a time. Each takes up to two memory
/// mappings, and Linux often allows a process only 65,530.
pub(crate) const MAX_BUFFERS: usize = 128;

/// Addresses that one program can reserve: 1 TiB. A process has 128, and a
/// `WebAssembly.Memory` without a maximum reserves 4 GiB even if it is empty.
pub(crate) const MAX_RESERVED: usize = 1 << 40;

/// Enough for all programs: with pointer compression at most 64 fit into a process.
const SLOTS: usize = 64 * MAX_BUFFERS;
const BUCKETS: usize = 2 * SLOTS;

/// The addresses of one buffer.
struct Buffer {
    start: usize,
    len: usize,
    /// The most of it that has been open. The owner is charged for that.
    charged: usize,
    /// From `Arc::into_raw`. Given back with the slot.
    owner: *const Budget,
    /// In its bucket, or among the free slots.
    next: Link,
}

/// The number of a slot plus one. 0 is the end. So an empty table is all zeros and takes no
/// memory until it is used.
type Link = u32;

struct Table {
    slots: [Buffer; SLOTS],
    buckets: [Link; BUCKETS],
    /// Slots that were given back.
    free: Link,
    /// How many slots were ever used. The others follow them.
    used: u32,
}

// SAFETY: the pointers in it are counted references to `Budget`s, which are `Sync`.
unsafe impl Send for Table {}

static TABLE: Mutex<Table> = Mutex::new(Table {
    slots: [const {
        Buffer {
            start: 0,
            len: 0,
            charged: 0,
            owner: ptr::null(),
            next: 0,
        }
    }; SLOTS],
    buckets: [0; BUCKETS],
    free: 0,
    used: 0,
});

fn table() -> MutexGuard<'static, Table> {
    TABLE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn bucket(start: usize) -> usize {
    // Fibonacci hashing: addresses are whole pages, so their low bits say nothing.
    ((start as u64 >> 12).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize % BUCKETS
}

impl Table {
    fn slot(&mut self, link: Link) -> Option<&mut Buffer> {
        self.slots.get_mut((link as usize).wrapping_sub(1))
    }

    /// The link of a slot nobody uses.
    fn take_slot(&mut self) -> Option<Link> {
        let free = self.free;
        if let Some(slot) = self.slot(free) {
            self.free = slot.next;
            return Some(free);
        }
        if self.used as usize == SLOTS {
            return None;
        }
        self.used += 1;
        Some(self.used)
    }

    fn give_slot(&mut self, link: Link) {
        let free = self.free;
        if let Some(slot) = self.slot(link) {
            slot.owner = ptr::null();
            slot.next = free;
            self.free = link;
        }
    }

    fn insert(&mut self, link: Link, buffer: Buffer) {
        let head = &mut self.buckets[bucket(buffer.start)];
        let next = std::mem::replace(head, link);
        if let Some(slot) = self.slot(link) {
            *slot = Buffer { next, ..buffer };
        }
    }

    fn find(&mut self, start: usize) -> Option<&mut Buffer> {
        let mut link = self.buckets[bucket(start)];
        while let Some(slot) = self.slots.get((link as usize).wrapping_sub(1)) {
            if slot.start == start {
                return self.slot(link);
            }
            link = slot.next;
        }
        None
    }

    /// Takes the buffer out. Returns its owner, how much it was charged for, and its length.
    fn remove(&mut self, start: usize) -> Option<(*const Budget, usize, usize)> {
        let bucket = bucket(start);
        let mut before: Link = 0;
        let mut link = self.buckets[bucket];
        loop {
            let slot = self.slot(link)?;
            let next = slot.next;
            if slot.start != start {
                before = link;
                link = next;
                continue;
            }
            let found = (slot.owner, slot.charged, slot.len);
            match self.slot(before) {
                Some(slot) => slot.next = next,
                None => self.buckets[bucket] = next,
            }
            self.give_slot(link);
            return Some(found);
        }
    }
}

thread_local! {
    // Constant and without a destructor, so that the hooks can read them at any time.
    /// The budget of the program whose isolate lives on this thread, or null.
    static OWNER: Cell<*const Budget> = const { Cell::new(ptr::null()) };
    /// The slot for the reservation V8 is making right now.
    static PENDING: Cell<Link> = const { Cell::new(0) };
}

/// While it lives, buffers made on this thread are charged to one budget.
pub(crate) struct Owner {
    _budget: Arc<Budget>,
}

impl Owner {
    pub(crate) fn enter(budget: Arc<Budget>) -> Self {
        OWNER.set(Arc::as_ptr(&budget));
        Self { _budget: budget }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        OWNER.set(ptr::null());
    }
}

/// The budget of this thread.
fn owner() -> Option<&'static Budget> {
    // SAFETY: `Owner` keeps the budget alive for as long as the pointer is set, and only this
    // thread sets it. No caller keeps the reference past its hook.
    unsafe { OWNER.get().as_ref() }
}

/// V8 is about to reserve `len` addresses without access. Whether it may.
pub(crate) fn may_reserve(len: usize) -> bool {
    // Without an owner it is for V8 itself, such as the range of all heaps.
    let Some(owner) = owner() else {
        return true;
    };
    let slot = if owner.reserve_addresses(len) {
        let slot = table().take_slot();
        if slot.is_none() {
            owner.release_addresses(len);
        }
        slot
    } else {
        None
    };
    match slot {
        Some(slot) => PENDING.set(slot),
        None => owner.refused_with_retry(),
    }
    slot.is_some()
}

/// What came of it. `start` is 0 if the system had none.
pub(crate) fn reserved(start: usize, len: usize) {
    let pending = PENDING.replace(0);
    let Some(owner) = owner().filter(|_| pending != 0) else {
        return;
    };
    if start == 0 {
        table().give_slot(pending);
        owner.release_addresses(len);
        owner.refused_with_retry();
        return;
    }
    let owner: *const Budget = owner;
    // SAFETY: `owner` is the `Budget` inside a live `Arc`, see `owner()`. The table holds the
    // count this adds until `freed`.
    unsafe { Arc::increment_strong_count(owner) };
    table().insert(
        pending,
        Buffer {
            start,
            len,
            charged: 0,
            owner,
            next: 0,
        },
    );
}

/// V8 is about to let the program use the first `len` bytes from `start`. Whether it may.
pub(crate) fn may_open(start: usize, len: usize) -> bool {
    let mut table = table();
    let Some(buffer) = table.find(start) else {
        // Not a buffer: a page of a heap, or a table of V8's own.
        return true;
    };
    let Some(more) = len.checked_sub(buffer.charged).filter(|more| *more > 0) else {
        return true;
    };
    // SAFETY: the table holds a count of this budget while the buffer is in it.
    let owner = unsafe { &*buffer.owner };
    // A buffer that has never been open is being made: V8 collects garbage and asks again. One
    // that grows is asked for once.
    let granted = owner.charge(more, buffer.charged == 0);
    if granted {
        buffer.charged = len;
    }
    granted
}

/// Where V8 puts the machine code of JavaScript: one range for the process, reserved when it makes the
/// first isolate, and never given back. Start and end; 0 until then.
static JAVASCRIPT: (AtomicUsize, AtomicUsize) = (AtomicUsize::new(0), AtomicUsize::new(0));

/// V8 has reserved `len` addresses for machine code.
pub(crate) fn reserved_for_code(start: usize, len: usize) {
    // WebAssembly's are reserved by a program that runs.
    if start != 0 && OWNER.get().is_null() {
        JAVASCRIPT.0.store(start, Ordering::Relaxed);
        JAVASCRIPT.1.store(start + len, Ordering::Release);
    }
}

/// V8 takes `len` bytes for machine code from `start`.
pub(crate) fn code_opened(start: usize, len: usize) {
    // V8 without compressed pointers has a range for each isolate.
    if !cfg!(feature = "ptrcomp") {
        return;
    }
    let end = JAVASCRIPT.1.load(Ordering::Acquire);
    // The code of JavaScript is part of the heap.
    if !(JAVASCRIPT.0.load(Ordering::Relaxed)..end).contains(&start) {
        malloc::code_taken(len);
    }
}

/// V8 is about to give back what it reserved.
pub(crate) fn freed(start: usize) {
    let found = table().remove(start);
    if let Some((owner, charged, len)) = found {
        // SAFETY: this is the count that `reserved` took, given back once: the buffer has just
        // left the table.
        let owner = unsafe { Arc::from_raw(owner) };
        owner.release(charged);
        owner.release_addresses(len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: usize = 1 << 16;

    /// What V8 does for a new buffer. No memory is touched, so any address will do.
    fn make(start: usize, len: usize, open: usize) -> bool {
        if !may_reserve(len) {
            return false;
        }
        reserved(start, len);
        let granted = may_open(start, open);
        if !granted {
            freed(start);
        }
        granted
    }

    #[test]
    fn a_buffer_is_charged_for_the_most_it_held() {
        let budget = Budget::new(10 * PAGE);
        let owner = Owner::enter(budget.clone());
        assert!(make(0x10_0000_0000, 100 * PAGE, 2 * PAGE));
        assert_eq!(budget.used(), 2 * PAGE);
        assert!(may_open(0x10_0000_0000, 10 * PAGE));
        assert!(!may_open(0x10_0000_0000, 11 * PAGE));
        assert!(may_open(0x10_0000_0000, 3 * PAGE));
        assert_eq!(budget.used(), 10 * PAGE);
        assert!(!make(0x11_0000_0000, PAGE, PAGE));
        freed(0x10_0000_0000);
        assert_eq!(budget.used(), 0);
        drop(owner);
        assert_eq!(Arc::strong_count(&budget), 1);
    }

    #[test]
    fn each_program_is_charged_for_its_own_whoever_frees_it() {
        let budgets = [Budget::new(1000 * PAGE), Budget::new(1000 * PAGE)];
        std::thread::scope(|threads| {
            for (i, budget) in budgets.iter().enumerate() {
                threads.spawn(move || {
                    let _owner = Owner::enter(budget.clone());
                    for n in 0..MAX_BUFFERS {
                        let start = ((0x20 + i) << 36) + n * 100 * PAGE;
                        assert!(make(start, 100 * PAGE, (i + 1) * PAGE));
                    }
                });
            }
        });
        assert_eq!(budgets[0].used(), MAX_BUFFERS * PAGE);
        assert_eq!(budgets[1].used(), MAX_BUFFERS * 2 * PAGE);
        // A thread of neither, as V8's own are.
        for n in 0..MAX_BUFFERS {
            freed((0x21 << 36) + n * 100 * PAGE);
        }
        assert_eq!(budgets[0].used(), MAX_BUFFERS * PAGE);
        assert_eq!(budgets[1].used(), 0);
        for n in 0..MAX_BUFFERS {
            freed((0x20 << 36) + n * 100 * PAGE);
        }
        assert_eq!(budgets.map(|budget| budget.used()), [0, 0]);
    }

    #[test]
    fn addresses_and_the_number_of_buffers_have_a_limit() {
        let budget = Budget::new(PAGE);
        let _owner = Owner::enter(budget.clone());
        assert!(!may_reserve(MAX_RESERVED + 1));
        assert!(make(0x30_0000_0000, MAX_RESERVED, 0));
        assert!(!may_reserve(1));
        freed(0x30_0000_0000);
        for n in 1..=MAX_BUFFERS {
            assert!(make(0x30_0000_0000 + n * PAGE, PAGE, 0));
        }
        assert!(!may_reserve(PAGE));
        freed(0x30_0000_0000 + PAGE);
        assert!(make(0x30_0000_0000, PAGE, 0));
        freed(0x30_0000_0000);
        for n in 2..=MAX_BUFFERS {
            freed(0x30_0000_0000 + n * PAGE);
        }
    }

    #[test]
    fn a_reservation_the_system_refused_leaves_nothing_behind() {
        let budget = Budget::new(PAGE);
        let _owner = Owner::enter(budget.clone());
        for _ in 0..2 * MAX_BUFFERS {
            assert!(may_reserve(MAX_RESERVED));
            reserved(0, MAX_RESERVED);
        }
        assert!(budget.is_last_try());
        assert_eq!(Arc::strong_count(&budget), 2);
    }

    #[test]
    fn what_belongs_to_nobody_is_let_through() {
        assert!(may_reserve(1 << 45));
        reserved(0x40_0000_0000, 1 << 45);
        assert!(may_open(0x40_0000_0000, 1 << 45));
        freed(0x40_0000_0000);
    }
}
