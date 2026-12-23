//! Counts what each program holds of the memory that V8 takes from `malloc`: the working memory
//! of its compilers and parser, what `Intl` and `normalize` work with, and much else that is on
//! no heap. Without it, one function of 20 KB makes V8 take gigabytes.
//!
//! The `malloc` of this process is not the system's. V8's archive brings PartitionAlloc and
//! puts it in place of `malloc` and `operator new`, with a table of functions that we can put
//! ours in front of. The archives without pointer compression come without all this: there,
//! [`install`] fails and no program runs. See `third_party/partition_alloc/src/partition_alloc/shim/` in the `v8`
//! crate: `allocator_dispatch.h` for the table, `allocator_shim_functions.h` for who calls it.
//!
//! **Whose a block is.** It belongs to the program whose thread asked for it, and is taken off
//! that program's count when it is freed, on whatever thread that happens. V8 frees a lot on
//! threads of its own, and hands blocks from there to the program: a count per thread would
//! accuse a program of gigabytes it does not hold, and let another run its count below zero.
//! A block that is moved to grow belongs to the program that grows it.
//!
//! **Not every block is looked at.** One of [`GRAIN`] bytes or more is. Of smaller ones we take
//! some, by their address, and count each as `GRAIN` bytes, so that on average the sum is right. The address
//! decides it, so the same blocks are taken when they are freed, and a program cannot choose
//! them: it neither sees addresses nor knows [`SECRET`].
//!
//! **Two marks.** Past [`STOP_AT`] the watchdog stops the program, like one whose time is over.
//! While V8 compiles, it does not look whether it should stop. If it goes on past [`LOSE_AT`],
//! the hook never returns: see [`isolate::lose_in_malloc`]. It cannot refuse instead, V8 would end
//! the process: `operator new` must not return null.
//!
//! What V8 allocates on its own threads belongs to nobody and is not counted.
//!
//! Everything here runs inside `malloc` and `free`, on any thread and under any lock of V8. So
//! it takes no memory, calls nothing of V8, and holds a lock of ours for a few steps only.

use std::cell::{Cell, UnsafeCell};
use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::thread;

use crate::{isolate, watchdog};

const MIB: usize = 1024 * 1024;

/// A program that has held more than this is stopped. The optimizing compiler takes 163 MiB for a
/// function of 4000 `if`s, and 130 MiB for the largest function of pdfium.
const STOP_AT: usize = 256 * MIB;

/// A program that asks for a block of [`LARGE`] bytes past this is lost, and the process with it.
/// The distance to `STOP_AT` lets a compilation end that is nearly done.
const LOSE_AT: usize = 512 * MIB;

/// Smaller blocks are never refused. What takes much memory asks for larger ones, and small ones
/// are asked for more often while V8 or we hold a lock that others need.
const LARGE: usize = 8 * 1024;

const GRAIN: usize = 4096;

/// When the running programs hold more than this together, those that hold the most are stopped.
const PROCESS_STOP_AT: usize = 2048 * MIB;

/// Past this, a program that is over its mark is lost at its next large block. The others may still
/// grow up to `PROCESS_STOP_AT`.
const PROCESS_LOSE_AT: usize = 3072 * MIB;

/// What all open accounts hold together.
static TOTAL: AtomicUsize = AtomicUsize::new(0);

/// What one program holds.
#[derive(Default)]
pub(crate) struct Account {
    /// Bytes times 2, plus 1 once the account is closed. One number, so that a block is taken off
    /// `TOTAL` exactly once: when it is freed or when the account is closed.
    held: AtomicUsize,
    /// It has passed `STOP_AT`, maybe only for a moment, or was among those that hold the most when
    /// all together had too much.
    over: AtomicBool,
}

// The numbers guard no other memory, so relaxed ordering is enough for all of them.
impl Account {
    /// Whether its program has to stop.
    pub(crate) fn is_over(&self) -> bool {
        self.over.load(Ordering::Relaxed)
    }

    fn held(&self) -> usize {
        self.held.load(Ordering::Relaxed) / 2
    }

    /// Only the thread of the program adds, and only while the account is open.
    fn add(&self, bytes: usize) {
        let held = self.held.fetch_add(bytes * 2, Ordering::Relaxed) / 2 + bytes;
        let total = TOTAL.fetch_add(bytes, Ordering::Relaxed) + bytes;
        let is_new = held > STOP_AT && !self.over.swap(true, Ordering::Relaxed);
        // The watchdog comes back by itself as long as there is too much in all.
        if is_new || total > PROCESS_STOP_AT && total - bytes <= PROCESS_STOP_AT {
            watchdog::wake();
        }
    }

    fn take_off(&self, bytes: usize) {
        let before = self.held.fetch_sub(bytes * 2, Ordering::Relaxed);
        if before.is_multiple_of(2) {
            TOTAL.fetch_sub(bytes, Ordering::Relaxed);
        }
    }

    /// The program is gone. What is left are tables of V8 that it was the first to fill, such as
    /// those of `Intl`. No other program should be stopped for them.
    fn close(&self) {
        let before = self.held.fetch_or(1, Ordering::Relaxed);
        TOTAL.fetch_sub(before / 2, Ordering::Relaxed);
    }

    /// Whether the program may have `size` bytes more.
    fn has_room(&self, size: usize) -> bool {
        self.held().saturating_add(size) <= LOSE_AT
            && !(self.is_over()
                && TOTAL.load(Ordering::Relaxed).saturating_add(size) > PROCESS_LOSE_AT)
    }
}

/// If the running programs hold too much together, marks those that hold the most as
/// [over](Account::is_over), until the others are within bounds. Returns whether they do.
pub(crate) fn mark_largest(running: &[&Account]) -> bool {
    if TOTAL.load(Ordering::Relaxed) <= PROCESS_STOP_AT {
        return false;
    }
    let mut rest: Vec<(usize, &Account)> = running
        .iter()
        .filter(|account| !account.is_over())
        .map(|account| (account.held(), *account))
        .collect();
    rest.sort_unstable_by_key(|(held, _)| *held);
    let mut sum: usize = rest.iter().map(|(held, _)| held).sum();
    while sum > PROCESS_STOP_AT
        && let Some((held, largest)) = rest.pop()
    {
        largest.over.store(true, Ordering::Relaxed);
        sum -= held;
    }
    true
}

thread_local! {
    // Constant and without a destructor, so that the hooks can read it at any time.
    /// The account of the program that runs on this thread, or null.
    static OWNER: Cell<*const Account> = const { Cell::new(ptr::null()) };
}

/// While it lives, what this thread takes from `malloc` is counted on one account.
pub(crate) struct Owner(Arc<Account>);

impl Owner {
    pub(crate) fn enter(account: Arc<Account>) -> Self {
        OWNER.set(Arc::as_ptr(&account));
        Self(account)
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        OWNER.set(ptr::null());
        self.0.close();
    }
}

/// Runs `body` without counting what it allocates: memory that another limit counts, or that is
/// ours. The program is not lost in it either, so whatever allocates under a lock of ours that others
/// wait for belongs in here.
pub(crate) fn uncounted<R>(body: impl FnOnce() -> R) -> R {
    struct Restore(*const Account);
    impl Drop for Restore {
        fn drop(&mut self) {
            OWNER.set(self.0);
        }
    }
    let _restore = Restore(OWNER.replace(ptr::null()));
    body()
}

// Which blocks belong to whom.

/// Odd and random, chosen before the first program runs.
static SECRET: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

/// A number for an address that a program cannot foresee.
fn scatter(address: usize) -> u64 {
    // Blocks begin at multiples of 16.
    (address as u64 >> 4).wrapping_mul(SECRET.load(Ordering::Relaxed))
}

/// What a block counts for: 0 if it is not looked at.
fn weight(scattered: u64, size: usize) -> usize {
    if size >= GRAIN {
        size
    } else if (scattered >> 52) as usize % GRAIN < size {
        GRAIN
    } else {
        0
    }
}

const SHARDS: usize = 256;
/// Per shard. All together have room for 8 GiB of blocks of `GRAIN` bytes.
const SLOTS: usize = 8192;

#[derive(Clone, Copy)]
struct Entry {
    /// 0 if the slot is free.
    address: usize,
    /// From `Arc::into_raw`: the entry holds a count.
    owner: *const Account,
}

const FREE: Entry = Entry {
    address: 0,
    owner: ptr::null(),
};

/// A part of the table with a lock of its own. Not a `Mutex`: on some systems that allocates.
struct Shard {
    locked: AtomicBool,
    inner: UnsafeCell<Entries>,
}

struct Entries {
    used: usize,
    slots: [Entry; SLOTS],
}

// SAFETY: `inner` is reached only through `with`, by one thread at a time. The pointers in it are
// counted references to `Account`s, which are `Sync`.
unsafe impl Sync for Shard {}

/// All zeros, so it takes no memory until it is used.
static TABLE: [Shard; SHARDS] = [const {
    Shard {
        locked: AtomicBool::new(false),
        inner: UnsafeCell::new(Entries {
            used: 0,
            slots: [FREE; SLOTS],
        }),
    }
}; SHARDS];

fn with<R>(scattered: u64, body: impl FnOnce(&mut Entries, usize) -> R) -> R {
    let shard = &TABLE[(scattered >> 40) as usize % SHARDS];
    let mut tries = 0u32;
    while shard
        .locked
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        tries += 1;
        if tries.is_multiple_of(64) {
            thread::yield_now();
        } else {
            std::hint::spin_loop();
        }
    }
    // SAFETY: `locked` was false and is now true, set by us. `body` does not allocate, free or
    // panic, so it neither comes back here nor leaves the lock behind.
    let result = body(unsafe { &mut *shard.inner.get() }, home(scattered));
    shard.locked.store(false, Ordering::Release);
    result
}

/// Where the search for an address begins.
fn home(scattered: u64) -> usize {
    (scattered >> 20) as usize % SLOTS
}

impl Entries {
    /// False if there is no room.
    fn insert(&mut self, home: usize, entry: Entry) -> bool {
        if self.used >= SLOTS / 4 * 3 {
            return false;
        }
        self.used += 1;
        let mut at = home;
        while self.slots[at].address != 0 {
            at = (at + 1) % SLOTS;
        }
        self.slots[at] = entry;
        true
    }

    fn remove(&mut self, home: usize, address: usize) -> Option<*const Account> {
        let mut at = home;
        while self.slots[at].address != address {
            if self.slots[at].address == 0 {
                return None;
            }
            at = (at + 1) % SLOTS;
        }
        let owner = self.slots[at].owner;
        self.used -= 1;
        // Close the gap: move up every entry behind it whose search would stop there.
        let mut gap = at;
        loop {
            at = (at + 1) % SLOTS;
            let entry = self.slots[at];
            if entry.address == 0 {
                break;
            }
            let start = self::home(scatter(entry.address));
            // How far the entry and the gap are from where its search begins.
            let distance = |slot: usize| (slot + SLOTS - start) % SLOTS;
            if distance(gap) < distance(at) {
                self.slots[gap] = entry;
                gap = at;
            }
        }
        self.slots[gap] = FREE;
        Some(owner)
    }
}

/// `malloc` has returned `block`.
fn allocated(block: *mut c_void) {
    let owner = OWNER.get();
    if owner.is_null() || block.is_null() {
        return;
    }
    let scattered = scatter(block.addr());
    let weight = weight(scattered, size(block));
    if weight == 0 {
        return;
    }
    // SAFETY: `Owner` keeps the account alive while the pointer is set. This count is for the
    // entry, `freed` gives it back.
    unsafe { Arc::increment_strong_count(owner) };
    let entry = Entry {
        address: block.addr(),
        owner,
    };
    let account = if with(scattered, |entries, home| entries.insert(home, entry)) {
        // SAFETY: as above.
        unsafe { &*owner }
    } else {
        // The table has room for more than all programs may hold, so this is one that takes small
        // blocks far past its mark, or a bug of ours. Stop it rather than lose count.
        // SAFETY: the count taken above, which no entry holds.
        unsafe { Arc::decrement_strong_count(owner) };
        // SAFETY: `Owner` holds another.
        let account = unsafe { &*owner };
        account.add(STOP_AT);
        account
    };
    account.add(weight);
}

/// `block` is about to be freed.
fn freed(block: *mut c_void) {
    if block.is_null() {
        return;
    }
    if !OWNER.get().is_null() {
        reach_ahead();
    }
    let scattered = scatter(block.addr());
    let weight = weight(scattered, size(block));
    if weight == 0 {
        return;
    }
    let owner = with(scattered, |entries, home| {
        entries.remove(home, block.addr())
    });
    if let Some(owner) = owner {
        // SAFETY: the count that `allocated` took for the entry, which has just been removed.
        let account = unsafe { Arc::from_raw(owner) };
        account.take_off(weight);
        // If it was the last count, this frees the account, and we come back here for its block.
    }
}

/// The program on this thread asks for `size` bytes more. Does not return if that is too much.
fn admit(size: usize) {
    // SAFETY: `Owner` keeps the account alive while the pointer is set.
    let Some(account) = (unsafe { OWNER.get().as_ref() }) else {
        return;
    };
    reach_ahead();
    if size >= LARGE && !account.has_room(size) {
        isolate::lose_in_malloc();
    }
}

/// Touches the stack below us. If it ends there, the thread is lost here, and not a moment later in
/// `malloc` with one of its locks, or one of ours, which the whole process needs.
#[inline(never)]
fn reach_ahead() {
    const DEEPER: usize = 16 * 1024;
    let mut below = MaybeUninit::<[u8; DEEPER]>::uninit();
    // SAFETY: the first byte of a local of ours. `volatile`, so that the write is really there.
    unsafe { below.as_mut_ptr().cast::<u8>().write_volatile(0) };
}

// The table of functions.

type Context = *const c_void;
type Token = usize;
type Function = *const c_void;

/// `AllocatorDispatch` in `allocator_dispatch.h`. A null means the next table's function.
#[repr(C)]
struct Dispatch {
    alloc: Option<unsafe extern "C" fn(usize, Token, Context) -> *mut c_void>,
    alloc_unchecked: Function,
    alloc_zeroed: Option<unsafe extern "C" fn(usize, usize, Token, Context) -> *mut c_void>,
    alloc_zeroed_unchecked: Function,
    alloc_aligned: Option<unsafe extern "C" fn(usize, usize, Token, Context) -> *mut c_void>,
    alloc_aligned_unchecked: Function,
    realloc: Option<unsafe extern "C" fn(*mut c_void, usize, Token, Context) -> *mut c_void>,
    realloc_unchecked: Function,
    free: Option<unsafe extern "C" fn(*mut c_void, Context)>,
    free_with_size: Option<unsafe extern "C" fn(*mut c_void, usize, Context)>,
    free_with_alignment: Option<unsafe extern "C" fn(*mut c_void, usize, Context)>,
    free_with_size_and_alignment: Option<unsafe extern "C" fn(*mut c_void, usize, usize, Context)>,
    size_estimate: Option<unsafe extern "C" fn(*mut c_void, Context) -> usize>,
    /// Functions that only Windows and Apple's systems call.
    others: [Function; 11],
    next: *const Dispatch,
}

struct Ours(UnsafeCell<Dispatch>);
// SAFETY: written once, by `install` before other threads can reach it, and only read after.
unsafe impl Sync for Ours {}

static OURS: Ours = Ours(UnsafeCell::new(Dispatch {
    alloc: Some(alloc),
    alloc_unchecked: ptr::null(),
    alloc_zeroed: Some(alloc_zeroed),
    alloc_zeroed_unchecked: ptr::null(),
    alloc_aligned: Some(alloc_aligned),
    alloc_aligned_unchecked: ptr::null(),
    realloc: Some(realloc),
    realloc_unchecked: ptr::null(),
    free: Some(free),
    free_with_size: Some(free_with_size),
    free_with_alignment: Some(free_with_alignment),
    free_with_size_and_alignment: Some(free_with_size_and_alignment),
    size_estimate: None,
    others: [ptr::null(); 11],
    next: ptr::null(),
}));

/// The table behind ours. Set by `install` before ours is called.
static NEXT: AtomicPtr<Dispatch> = AtomicPtr::new(ptr::null_mut());

fn next() -> &'static Dispatch {
    // SAFETY: `install` has stored the table that was first until then. Tables are never freed.
    unsafe { &*NEXT.load(Ordering::Acquire) }
}

/// How much room the block has: what was asked for, rounded up. The same until it is freed.
fn size(block: *mut c_void) -> usize {
    match next().size_estimate {
        // SAFETY: the callers pass blocks that `malloc` has returned and that are not freed yet.
        Some(estimate) => unsafe { estimate(block, ptr::null()) },
        None => 0,
    }
}

/// The next table has a function where ours has one, or `install` would have refused.
macro_rules! forward {
    ($function:ident($($argument:expr),*)) => {
        match next().$function {
            // SAFETY: the same arguments that our function of that name got from the caller.
            Some(function) => unsafe { function($($argument),*) },
            None => std::process::abort(),
        }
    };
}

unsafe extern "C" fn alloc(size: usize, token: Token, context: Context) -> *mut c_void {
    admit(size);
    let block = forward!(alloc(size, token, context));
    allocated(block);
    block
}

unsafe extern "C" fn alloc_zeroed(
    count: usize,
    size: usize,
    token: Token,
    context: Context,
) -> *mut c_void {
    admit(count.saturating_mul(size));
    let block = forward!(alloc_zeroed(count, size, token, context));
    allocated(block);
    block
}

unsafe extern "C" fn alloc_aligned(
    alignment: usize,
    size: usize,
    token: Token,
    context: Context,
) -> *mut c_void {
    admit(size);
    let block = forward!(alloc_aligned(alignment, size, token, context));
    allocated(block);
    block
}

unsafe extern "C" fn realloc(
    block: *mut c_void,
    len: usize,
    token: Token,
    context: Context,
) -> *mut c_void {
    // The old block and the new one may be there at the same time.
    admit(len);
    // Out of the table before another thread can get the address.
    freed(block);
    let moved = forward!(realloc(block, len, token, context));
    if !moved.is_null() {
        allocated(moved);
    } else if len > 0 {
        // Nothing has changed. If it was another program's it is ours now, on our account.
        allocated(block);
    }
    moved
}

unsafe extern "C" fn free(block: *mut c_void, context: Context) {
    freed(block);
    forward!(free(block, context));
}

unsafe extern "C" fn free_with_size(block: *mut c_void, size: usize, context: Context) {
    freed(block);
    forward!(free_with_size(block, size, context));
}

unsafe extern "C" fn free_with_alignment(block: *mut c_void, alignment: usize, context: Context) {
    freed(block);
    forward!(free_with_alignment(block, alignment, context));
}

unsafe extern "C" fn free_with_size_and_alignment(
    block: *mut c_void,
    size: usize,
    alignment: usize,
    context: Context,
) {
    freed(block);
    forward!(free_with_size_and_alignment(
        block, size, alignment, context
    ));
}

#[cfg(feature = "ptrcomp")]
unsafe extern "C" {
    /// `allocator_shim::GetAllocatorDispatchChainHeadForTesting()`
    #[link_name = "_ZN14allocator_shim39GetAllocatorDispatchChainHeadForTestingEv"]
    fn first_dispatch() -> *const Dispatch;
    /// `allocator_shim::InsertAllocatorDispatch(allocator_shim::AllocatorDispatch*)`
    #[link_name = "_ZN14allocator_shim23InsertAllocatorDispatchEPNS_17AllocatorDispatchE"]
    fn insert_dispatch(dispatch: *mut Dispatch);
}

#[cfg(not(feature = "ptrcomp"))]
pub(crate) fn install() -> bool {
    false
}

/// Puts our functions in front, once per process, and shows that they see what is allocated.
/// False if they do not: another archive of V8, or a system where it leaves `malloc` alone.
/// No program may run then.
#[cfg(feature = "ptrcomp")]
pub(crate) fn install() -> bool {
    static WORKS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WORKS.get_or_init(|| {
        let mut random = [0; 8];
        if crate::sys::fill_random(&mut random).is_err() {
            return false;
        }
        SECRET.store(u64::from_ne_bytes(random) | 1, Ordering::Relaxed);
        // SAFETY: returns the first table, which is never null and never freed.
        let first = unsafe { first_dispatch() };
        // SAFETY: as above. The layout is that of the header named at the top.
        let table = unsafe { &*first };
        let complete = table.alloc.is_some()
            && table.alloc_zeroed.is_some()
            && table.alloc_aligned.is_some()
            && table.realloc.is_some()
            && table.free.is_some()
            && table.free_with_size.is_some()
            && table.free_with_alignment.is_some()
            && table.free_with_size_and_alignment.is_some()
            && table.size_estimate.is_some();
        if !complete {
            return false;
        }
        NEXT.store(first.cast_mut(), Ordering::Release);
        // SAFETY: the table is ours, lives for ever, and is written by nobody else: `OnceLock`
        // runs this once. The function fills the empty places and puts it first.
        unsafe { insert_dispatch(OURS.0.get()) };
        proves_itself()
    })
}

#[cfg(feature = "ptrcomp")]
/// Every way to get and to free memory is seen, with its size, also across threads.
fn proves_itself() -> bool {
    const LEN: usize = 3 * MIB;
    let account = Arc::new(Account::default());
    let held = || account.held();
    let is_counted = |len: usize| (len..len + MIB).contains(&held());
    let owner = Owner::enter(account.clone());
    // SAFETY: plain use of the C functions: every block is freed once, and none is used after.
    let seen = unsafe {
        let mut seen = held() == 0;
        let block = libc::malloc(LEN);
        seen &= !block.is_null() && is_counted(LEN);
        let block = libc::realloc(block, 2 * LEN);
        seen &= !block.is_null() && is_counted(2 * LEN);
        libc::free(block);
        seen &= held() == 0;
        let block = libc::calloc(LEN, 1);
        seen &= !block.is_null() && is_counted(LEN);
        libc::free(block);
        let mut block = ptr::null_mut();
        seen &= libc::posix_memalign(&mut block, 4096, LEN) == 0 && is_counted(LEN);
        libc::free(block);
        seen && held() == 0
    };
    drop(owner);
    seen
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one test that moves `TOTAL`.
    #[test]
    fn whoever_holds_the_most_goes_until_all_fit() {
        let accounts: [Account; 5] = Default::default();
        let running = accounts.each_ref();
        for (account, mib) in accounts.iter().zip([200, 250, 256, 100, 240]) {
            account.add(mib * MIB);
        }
        assert!(!mark_largest(&running));
        assert!(!accounts.iter().any(Account::is_over));

        // 2.1 GiB in all, and no account past its own mark.
        let more: Vec<Account> = (0..11).map(|_| Account::default()).collect();
        for account in &more {
            account.add(100 * MIB);
        }
        let running: Vec<&Account> = accounts.iter().chain(&more).collect();
        assert!(mark_largest(&running));
        let over = || -> Vec<bool> { accounts.iter().map(Account::is_over).collect() };
        assert_eq!(over(), [false, false, true, false, false]);
        assert!(!more.iter().any(Account::is_over));
        // It is on its way out: nobody else has to go for what it still holds.
        assert!(mark_largest(&running));
        assert_eq!(over(), [false, false, true, false, false]);

        // The one that is over has no room once there is far too much in all; the others do.
        TOTAL.fetch_add(PROCESS_LOSE_AT - PROCESS_STOP_AT, Ordering::Relaxed);
        assert!(!accounts[2].has_room(1));
        assert!(accounts[1].has_room(1));
        TOTAL.fetch_sub(PROCESS_LOSE_AT - PROCESS_STOP_AT, Ordering::Relaxed);
        assert!(accounts[2].has_room(LOSE_AT - 256 * MIB));
        assert!(!accounts[2].has_room(LOSE_AT - 256 * MIB + 1));

        // A block that outlives its program is taken off once.
        let total = TOTAL.load(Ordering::Relaxed);
        accounts[2].take_off(56 * MIB);
        accounts[2].close();
        accounts[2].take_off(200 * MIB);
        assert_eq!(accounts[2].held(), 0);
        assert_eq!(TOTAL.load(Ordering::Relaxed), total - 256 * MIB);
        assert!(!mark_largest(&running));
        running.iter().for_each(|account| account.close());
    }

    /// The count of small blocks is right on average, and never by luck of their size.
    #[test]
    fn small_blocks_count_for_what_they_hold() {
        const BLOCKS: usize = 1 << 16;
        for size in [16, 100, 1000, 4095] {
            let blocks = (0..BLOCKS).map(|i| scatter(0x7000_0000_0000 + i * 4096));
            let counted: usize = blocks.map(|scattered| weight(scattered, size)).sum();
            let real = size * BLOCKS;
            assert!(
                counted.abs_diff(real) < real / 4,
                "{size}: {counted} for {real}"
            );
        }
        assert_eq!(weight(scatter(16), GRAIN), GRAIN);
        assert_eq!(weight(scatter(16), 5 * MIB), 5 * MIB);
    }

    #[test]
    fn blocks_are_found_until_they_are_freed_however_crowded_the_table_is() {
        let mut entries: Box<Entries> = {
            // Too large for the stack.
            // SAFETY: zeros are a valid `Entries`: free slots, none used.
            unsafe { Box::new_zeroed().assume_init() }
        };
        // Blocks whose places are close to each other, and around the end of the table.
        let blocks: Vec<usize> = (1..)
            .map(|i| i * 16)
            .filter(|&address| (home(scatter(address)) + 20) % SLOTS < 40)
            .take(200)
            .collect();
        let insert = |entries: &mut Entries, address| {
            let owner = ptr::null();
            entries.insert(home(scatter(address)), Entry { address, owner })
        };
        let has = |entries: &Entries, address| entries.slots.iter().any(|e| e.address == address);
        for &address in &blocks {
            assert!(insert(&mut entries, address));
        }
        // In another order than they came.
        for step in 0..blocks.len() {
            let address = blocks[step * 77 % blocks.len()];
            assert!(entries.remove(home(scatter(address)), address).is_some());
            assert!(entries.remove(home(scatter(address)), address).is_none());
            for &other in &blocks {
                if has(&entries, other) {
                    let found = entries.remove(home(scatter(other)), other);
                    assert!(found.is_some(), "{other} is out of reach");
                    insert(&mut entries, other);
                }
            }
        }
        assert_eq!(entries.used, 0);

        let mut address = 0;
        while insert(&mut entries, address + 16) {
            address += 16;
        }
        assert_eq!(address / 16, SLOTS / 4 * 3);
    }
}
