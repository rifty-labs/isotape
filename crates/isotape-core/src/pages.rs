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
//! Most of it goes with its module. What V8 makes for calls from WebAssembly to JavaScript is in ranges that
//! all programs share, and stays: V8 could collect it, but see `--no-wasm-code-gc` in `engine.rs`. So we keep
//! the ranges in a second table. Those that are still there when their program is gone add up, and when it is
//! too much the process is replaced: see [`too_much_code_left`].
//!
//! Everything here runs inside V8, maybe under its locks. So nothing is allocated, V8 is not
//! called, and our one lock is held for a look-up only. The exception is [`who_left_the_most_code`]:
//! V8 does not call it, so it may allocate under the lock. It is for the one time when the process is worn out.

use std::cell::Cell;
use std::collections::HashMap;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::allocator::Budget;
use crate::{addresses, code, heap, malloc, mappings};

/// Buffers of this kind that one program can have at a time. Each takes [some mappings](FOR_A_BUFFER), and Linux often allows a process only
/// 65,530.
pub(crate) const MAX_BUFFERS: usize = 128;

/// Addresses that one program can reserve: 1 TiB. A process has 128, and a
/// `WebAssembly.Memory` without a maximum reserves 4 GiB even if it is empty.
pub(crate) const MAX_RESERVED: usize = 1 << 40;

/// Enough for all programs: with pointer compression at most 64 fit into a process.
const SLOTS: usize = 64 * MAX_BUFFERS;
const BUCKETS: usize = 2 * SLOTS;

/// The addresses of one buffer, or of one range for machine code.
struct Buffer {
    start: usize,
    len: usize,
    /// The most of it that has been open. The owner is charged for that.
    charged: usize,
    /// From `Arc::into_raw`. Given back with the slot.
    owner: *const Budget,
    /// Whose program had V8 reserve it, if one ran. For machine code only.
    tenant: Option<u32>,
    /// That of the owner's program, see [`heap::slot`].
    program: Option<usize>,
    /// In its bucket, or among the free slots.
    next: Link,
}

/// The number of a slot plus one. 0 is the end. So an empty table is all zeros and takes no
/// memory until it is used.
type Link = u32;

/// Mappings of a buffer: what is open, always from the start, what was open before it became smaller, and the rest. Newer systems join the
/// last two.
const FOR_A_BUFFER: usize = 3;
/// Those of a range for code: what is open, and the rest. V8 opens it with a flag that leaves no gaps there: `tests/mappings.rs`.
const FOR_CODE: usize = 2;

struct Entries {
    slots: [Buffer; SLOTS],
    buckets: [Link; BUCKETS],
    /// Slots that were given back.
    free: Link,
    /// How many slots were ever used. The others follow them.
    used: u32,
}

// SAFETY: the pointers in it are counted references to `Budget`s, which are `Sync`.
unsafe impl Send for Entries {}

struct Table {
    /// How many it holds. V8 asks about many pages that are in no table, also in a program that has neither
    /// buffers of this kind nor WebAssembly. Those need no lock.
    len: AtomicUsize,
    entries: Mutex<Entries>,
}

static BUFFERS: Table = Table::new();
static CODE: Table = Table::new();

impl Table {
    const fn new() -> Self {
        Self {
            len: AtomicUsize::new(0),
            entries: Mutex::new(Entries {
                slots: [const {
                    Buffer {
                        start: 0,
                        len: 0,
                        charged: 0,
                        owner: ptr::null(),
                        tenant: None,
                        program: None,
                        next: 0,
                    }
                }; SLOTS],
                buckets: [0; BUCKETS],
                free: 0,
                used: 0,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Entries> {
        malloc::reach_ahead();
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `None` if nothing is in it. Whoever asks for a range that is in it came by its address after it was put
    /// in, so relaxed ordering is enough to see that.
    fn lock_unless_empty(&self) -> Option<MutexGuard<'_, Entries>> {
        (self.len.load(Ordering::Relaxed) > 0).then(|| self.lock())
    }
}

#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) fn lock_for_tests() -> impl Sized {
    BUFFERS.lock()
}

fn bucket(start: usize) -> usize {
    // Fibonacci hashing: addresses are whole pages, so their low bits say nothing.
    ((start as u64 >> 12).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize % BUCKETS
}

impl Entries {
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

    /// Takes the buffer out. Returns its owner, how much it was charged for, its length, and the slot of its program.
    fn remove(&mut self, start: usize) -> Option<(*const Budget, usize, usize, Option<usize>)> {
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
            let found = (slot.owner, slot.charged, slot.len, slot.program);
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
    /// From `Arc::into_raw`, and given back in `drop`. A pointer also keeps this on its thread.
    budget: *const Budget,
}

impl Owner {
    pub(crate) fn enter(budget: Arc<Budget>) -> Self {
        let budget = Arc::into_raw(budget);
        OWNER.set(budget);
        Self { budget }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        OWNER.set(ptr::null());
        // SAFETY: the count that `enter` took, given back once. Nothing reads `budget` afterwards.
        let budget = unsafe { Arc::from_raw(self.budget) };
        // Only this thread has added to it. After a run the isolate is gone, and with it most
        // modules. While a state is measured it is not, but a state has no code of modules.
        if budget.code.load(Ordering::Relaxed) > 0 {
            let _entries = CODE.lock();
            budget.is_gone.store(true, Ordering::Relaxed);
            let left = budget.code.load(Ordering::Relaxed);
            CODE_LEFT.fetch_add(left, Ordering::Relaxed);
        }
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
    let slot = if !addresses::are_short() && owner.reserve_addresses(len) {
        let slot = BUFFERS.lock().take_slot();
        if slot.is_none() {
            owner.release_addresses(len);
        }
        slot
    } else {
        None
    };
    match slot {
        Some(slot) => {
            mappings::come_for(heap::slot(), FOR_A_BUFFER);
            PENDING.set(slot);
        }
        None => owner.refused(),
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
        BUFFERS.lock().give_slot(pending);
        mappings::go_for(heap::slot(), FOR_A_BUFFER);
        owner.release_addresses(len);
        owner.refused();
        return;
    }
    let owner = OWNER.get();
    // SAFETY: it comes from `Arc::into_raw` in `Owner::enter`, and that `Owner` is still there. The table holds
    // the count this adds until `freed`.
    unsafe { Arc::increment_strong_count(owner) };
    BUFFERS.len.fetch_add(1, Ordering::Relaxed);
    BUFFERS.lock().insert(
        pending,
        Buffer {
            start,
            len,
            charged: 0,
            owner,
            tenant: None,
            program: heap::slot(),
            next: 0,
        },
    );
}

/// V8 is about to let the program use the first `len` bytes from `start`. Whether it may.
pub(crate) fn may_open(start: usize, len: usize) -> bool {
    let Some(mut buffers) = BUFFERS.lock_unless_empty() else {
        return true;
    };
    let Some(buffer) = buffers.find(start) else {
        // Not a buffer: a page of a heap, or a table of V8's own.
        return true;
    };
    let Some(more) = len.checked_sub(buffer.charged).filter(|more| *more > 0) else {
        return true;
    };
    // SAFETY: the table holds a count of this budget while the buffer is in it.
    let owner = unsafe { &*buffer.owner };
    let granted = owner.charge(more);
    if granted {
        buffer.charged = len;
    }
    granted
}

/// The machine code that the JavaScript of all programs has now, in bytes of addresses. Reads one number, without a lock.
///
/// It can be too high until V8 has collected the garbage of a program, by all that was closed since: see `code`.
#[doc(hidden)]
pub fn javascript_code() -> usize {
    code::open()
}

/// The most that can be, whatever the programs do: what V8 has reserved for it. 0 until it has.
#[doc(hidden)]
pub fn javascript_code_reserved() -> usize {
    code::reserved_bytes()
}

/// Addresses for the machine code of WebAssembly whose programs are gone. V8 fills a range before it takes the
/// next, so nearly all of it is memory.
static CODE_LEFT: AtomicUsize = AtomicUsize::new(0);

/// A program that does nothing but fill this needs about a minute of processor time. One that just calls
/// JavaScript from WebAssembly often leaves less than 1 KiB.
pub(crate) const MOST_CODE_LEFT: usize = 64 << 20;

/// Whether the process has to be replaced for it.
pub(crate) fn is_too_much_code_left() -> bool {
    CODE_LEFT.load(Ordering::Relaxed) > MOST_CODE_LEFT
}

/// The same, but says so once.
pub(crate) fn too_much_code_left() -> bool {
    static SAID: AtomicBool = AtomicBool::new(false);
    is_too_much_code_left() && !SAID.swap(true, Ordering::Relaxed)
}

/// The tenant whose programs have left the most of it. `None` if nothing is left, and `Some(None)` if the most is from a time
/// when no program ran.
pub(crate) fn who_left_the_most_code() -> Option<Option<u32>> {
    // Others wait for the lock, and a program must not be lost with it.
    malloc::uncounted(|| {
        let entries = CODE.lock();
        let mut tenants = HashMap::<_, usize>::new();
        for range in &entries.slots[..entries.used as usize] {
            // SAFETY: the table holds a count of the owner as long as the range is in it. A slot that was given back has none.
            let owner = unsafe { range.owner.as_ref() };
            if owner.is_some_and(|owner| owner.is_gone.load(Ordering::Relaxed)) {
                *tenants.entry(range.tenant).or_default() += range.len;
            }
        }
        malloc::most(tenants)
    })
}

/// V8 is about to reserve addresses for machine code. It ends the process if it is refused.
///
/// Without an owner it is V8's own range, one for the process. It is set aside there.
pub(crate) fn reserves_for_code() {
    if owner().is_some() {
        mappings::come_for(heap::slot(), FOR_CODE);
    }
}

/// V8 has reserved `len` addresses for machine code.
pub(crate) fn reserved_for_code(start: usize, len: usize) {
    if start == 0 {
        if owner().is_some() {
            mappings::go_for(heap::slot(), FOR_CODE);
        }
        return;
    }
    let Some(owner) = owner() else {
        // WebAssembly's are reserved by a program that runs.
        code::reserved(start, len);
        return;
    };
    let mut entries = CODE.lock();
    let Some(slot) = entries.take_slot() else {
        // We shall not hear when it goes, so it counts as if it never did.
        CODE_LEFT.fetch_add(len, Ordering::Relaxed);
        return;
    };
    owner.code.fetch_add(len, Ordering::Relaxed);
    let owner = OWNER.get();
    // SAFETY: as in `reserved`.
    unsafe { Arc::increment_strong_count(owner) };
    CODE.len.fetch_add(1, Ordering::Relaxed);
    entries.insert(
        slot,
        Buffer {
            start,
            len,
            charged: 0,
            owner,
            tenant: malloc::tenant(),
            program: heap::slot(),
            next: 0,
        },
    );
}

/// V8 takes `len` bytes for machine code from `start`.
pub(crate) fn code_opened(start: usize, len: usize) {
    // V8 without compressed pointers has a range for each isolate.
    if !cfg!(feature = "ptrcomp") {
        return;
    }
    if !heap::code_opened(start, len) {
        malloc::code_taken(len);
    }
}

/// V8 is about to give back what it reserved.
pub(crate) fn freed(start: usize) {
    let found = BUFFERS
        .lock_unless_empty()
        .and_then(|mut buffers| buffers.remove(start));
    if let Some((owner, charged, len, program)) = found {
        BUFFERS.len.fetch_sub(1, Ordering::Relaxed);
        mappings::go_for(program, FOR_A_BUFFER);
        // SAFETY: this is the count that `reserved` took, given back once: the buffer has just
        // left the table.
        let owner = unsafe { Arc::from_raw(owner) };
        owner.release(charged);
        owner.release_addresses(len);
        return;
    }
    let Some(mut entries) = CODE.lock_unless_empty() else {
        return;
    };
    if let Some((owner, _, len, program)) = entries.remove(start) {
        CODE.len.fetch_sub(1, Ordering::Relaxed);
        // SAFETY: as above, with the count that `reserved_for_code` took.
        let owner = unsafe { Arc::from_raw(owner) };
        let is_gone = owner.is_gone.load(Ordering::Relaxed);
        // Another program can have the slot by then.
        mappings::go_for(program.filter(|_| !is_gone), FOR_CODE);
        let count = if is_gone { &CODE_LEFT } else { &owner.code };
        count.fetch_sub(len, Ordering::Relaxed);
        // Before the owner goes, which may give back memory.
        drop(entries);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::mpsc;

    use isotape_protocol::Violation;

    use super::*;
    use crate::run::tests::is_alone;
    use crate::{Lost, Outlet, Program};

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

    struct Quiet(mpsc::Sender<Vec<u8>>);

    impl Outlet for Quiet {
        fn call(&self, _: u32, _: &mut Vec<u8>) {
            unreachable!("no host functions");
        }
        fn leaving(&self, _: Lost) {
            panic!("a program did not stop");
        }
        fn worn_out(&self, _: u32) {
            panic!("the process should go on");
        }
        fn ended(&self, body: Vec<u8>) {
            self.0.send(body).unwrap();
        }
        fn broken(&self, violation: Violation) -> ! {
            panic!("{violation}")
        }
    }

    /// A program that calls 50 imports with 100 parameters `times` times each. After 1000 times V8 makes code for
    /// a call, which stays when the program is gone.
    pub(crate) fn calls(times: usize) -> String {
        format!(
            "const leb = (n) => n < 128 ? [n] : [n % 128 | 128, ...leb(n >> 7)];
             const cat = (...parts) => parts.flat();
             const section = (id, ...parts) => {{ const body = cat(...parts); return cat([id], leb(body.length), body) }};
             const N = 50, P = 100, args = Array(P).fill([0x20, 1]).flat();
             const bodies = Array.from({{ length: N }}, (_, i) => {{
               const body = cat([2, 1, 0x7f, 1, 0x7c, 0x41], leb({times}), [0x21, 0, 3, 0x40], args, [0x10, i],
                 [0x20, 0, 0x41, 1, 0x6b, 0x22, 0, 0x0d, 0, 0x0b, 0x0b]);
               return cat(leb(body.length), body);
             }}).flat();
             const all = cat([0], Array.from({{ length: N }}, (_, i) => [0x10, N + 1 + i]).flat(), [0x0b]);
             const bytes = Uint8Array.from(cat([0, 97, 115, 109, 1, 0, 0, 0],
               section(1, [2, 0x60, 0, 0, 0x60, P], Array(P).fill(0x7c), [0]),
               section(2, [N], Array(N).fill([1, 109, 1, 102, 0, 1]).flat()), section(3, [N + 1], Array(N + 1).fill(0)),
               section(7, [1, 1, 102, 0, N]), section(10, [N + 1], leb(all.length), all, bodies)));
             // V8 has one piece of code for all functions with the same number of parameters.
             let n = 0;
             const m = {{ get f() {{ return new Function(...Array.from({{ length: n++ }}, (_, i) => 'a' + i), '') }} }};
             new WebAssembly.Instance(new WebAssembly.Module(bytes), {{ m }}).exports.f();
             export default 1"
        )
    }

    /// How much more code is left after that program.
    fn left_by_calls(times: usize) -> usize {
        let before = CODE_LEFT.load(Ordering::Relaxed);
        let (ended, end) = mpsc::channel();
        let run = crate::start(Program::new(calls(times)), Quiet(ended)).unwrap();
        // 0 is a value.
        assert_eq!(end.recv().unwrap()[0], 0);
        drop(run);
        assert!(end.recv().is_err(), "the isolate is gone");
        CODE_LEFT.load(Ordering::Relaxed) - before
    }

    /// One test, since all of it is about one number of the process.
    #[test]
    fn code_that_stays_adds_up_until_the_process_is_replaced() {
        // The programs of other tests would find the process worn out.
        if !is_alone("pages::tests::code_that_stays_adds_up_until_the_process_is_replaced") {
            return;
        }
        // The code of the module goes with it.
        assert_eq!(left_by_calls(1), 0);
        let left = left_by_calls(1500);
        assert!((50 << 10..5 << 20).contains(&left), "{left}");
        assert!(!too_much_code_left());

        // The same without V8. What another thread gives back later comes off again.
        assert_eq!(who_left_the_most_code(), Some(Some(0)));
        let account = malloc::Owner::enter(Arc::new(malloc::Account::of(7)));
        let budget = Budget::new(PAGE);
        let owner = Owner::enter(budget.clone());
        for n in 0..3 {
            reserved_for_code((0x50 << 36) + n * MOST_CODE_LEFT, MOST_CODE_LEFT);
        }
        freed(0x50 << 36);
        assert_eq!(budget.code.load(Ordering::Relaxed), 2 * MOST_CODE_LEFT);
        assert_eq!(
            who_left_the_most_code(),
            Some(Some(0)),
            "the program goes on"
        );
        drop(owner);
        drop(account);
        assert_eq!(who_left_the_most_code(), Some(Some(7)));
        assert_eq!(CODE_LEFT.load(Ordering::Relaxed), left + 2 * MOST_CODE_LEFT);
        freed((0x50 << 36) + MOST_CODE_LEFT);
        assert_eq!(CODE_LEFT.load(Ordering::Relaxed), left + MOST_CODE_LEFT);
        assert!(too_much_code_left());
        assert!(!too_much_code_left(), "it says so once");
        freed((0x50 << 36) + 2 * MOST_CODE_LEFT);
        assert_eq!(CODE_LEFT.load(Ordering::Relaxed), left);
        assert_eq!(
            who_left_the_most_code(),
            Some(Some(0)),
            "it has given all back"
        );
        assert_eq!(Arc::strong_count(&budget), 1);
    }

    /// What is said when a process is to be replaced.
    struct Says(mpsc::Sender<String>);

    impl Outlet for Says {
        fn call(&self, _: u32, _: &mut Vec<u8>) {
            unreachable!("no host functions");
        }
        fn leaving(&self, why: Lost) {
            self.0.send(format!("leaving: {}", why.name())).unwrap();
        }
        fn worn_out(&self, by: u32) {
            self.0.send(format!("worn out by {by}")).unwrap();
        }
        fn ended(&self, body: Vec<u8>) {
            self.0.send(format!("ended: {}", body[0])).unwrap();
        }
        fn broken(&self, violation: Violation) -> ! {
            panic!("{violation}")
        }
    }

    /// The service ends a process that names a tenant it was never sent.
    #[test]
    fn a_process_with_too_much_code_of_nobody_names_nobody() {
        if !is_alone("pages::tests::a_process_with_too_much_code_of_nobody_names_nobody") {
            return;
        }
        // As if V8 reserved it for an isolate in which no program runs yet.
        let owner = Owner::enter(Budget::new(PAGE));
        reserved_for_code(0x50 << 36, 2 * MOST_CODE_LEFT);
        drop(owner);
        let (says, said) = mpsc::channel();
        let start = || {
            let program = Program::new("export default 1").tenant(7);
            crate::start(program, Says(says.clone())).unwrap()
        };
        let first = start();
        assert_eq!(said.recv().unwrap(), "ended: 0");
        assert_eq!(said.recv().unwrap(), "leaving: unknown-owner");
        // The process takes nothing more: "not begun".
        let next = start();
        assert_eq!(said.recv().unwrap(), "ended: 8");
        drop((first, next, says));
        assert!(said.recv().is_err(), "it says nothing else");
    }

    #[test]
    fn what_belongs_to_nobody_is_let_through() {
        assert!(may_reserve(1 << 45));
        reserved(0x40_0000_0000, 1 << 45);
        assert!(may_open(0x40_0000_0000, 1 << 45));
        freed(0x40_0000_0000);
    }
}
