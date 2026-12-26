//! Where buffers lie, and how much of the addresses of the process they take. Memory is bounded elsewhere. This is about places,
//! which can run out while next to nothing is in them.
//!
//! **Buffers of up to 960 KiB** come from V8's `malloc`. It has 16 GiB of addresses for the whole process, in pieces of 2 MiB,
//! and it keeps for ever those that small and middle blocks lie in: only the pages in them go back. When there is none left, whoever asks next ends the process: V8 itself,
//! or we. So long before that
//!
//! - from [`NO_MORE_RUNS`] on the process takes no more runs, and it is replaced when those that are there have ended;
//! - from there to [`NO_MORE_BUFFERS`] is for the programs that are still there, for each the same [part](part_of_the_rest). Whoever has
//!   used up its own gets no more such buffers. A piece counts for the program that opens it, also if others use the rest;
//! - the rest is for V8 itself and for the service, whose blocks nobody can refuse. If it comes to [`ALL_GO`], the programs have
//!   to stop, with the limit for the memory of the process.
//!
//! **Larger ones** have a [mapping](Mapping) of their own, which is gone with the buffer.
//!
//! **Mappings** can run out, too: Linux often allows a process 65,530, and V8 ends the process when it gets no more. `malloc` has some for each
//! piece, and the larger buffers have theirs. Those we count, and they have their bounds. All else that programs bring about, such as
//! holes in the heaps, WebAssembly memories and modules, nobody counts. So the watchdog [looks](look_at_mappings) how many there are. If all that `malloc`
//! and larger buffers can still take would be [too much](earlier) with them, the marks above come earlier by that. So there is one
//! rule for both, and what `malloc` takes between two looks, which can be all of it, does not matter.
//!
//! Who is refused gets a `RangeError`, as for a buffer over the limit.

use std::cell::Cell;
use std::ffi::c_void;
use std::io;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::malloc::{self, PIECE, POOL};
use crate::{engine, heap, process, watchdog};

pub(crate) const NO_MORE_RUNS: usize = POOL / 2;
pub(crate) const NO_MORE_BUFFERS: usize = POOL / 4 * 3;
/// Between this and the end is as much as all programs together may have of V8's working memory before they are lost. Blocks just over 960 KiB
/// take twice as many addresses as they have bytes, and we know of nothing in V8 that takes thousands of those.
const ALL_GO: usize = POOL / 16 * 13;

/// By how much the marks come earlier, in bytes. See [`look_at_mappings`].
static EARLIER: AtomicUsize = AtomicUsize::new(0);

/// What counts for the marks.
fn used() -> usize {
    malloc::pool_used() + EARLIER.load(Ordering::Relaxed)
}

/// The same, after a look at what V8 has given back.
fn used_after_a_look() -> usize {
    malloc::pool_used_after_a_look() + EARLIER.load(Ordering::Relaxed)
}

/// What the buffers of one program have taken.
#[derive(Default)]
pub(crate) struct Taken {
    /// Of the addresses that `malloc` keeps, in bytes, since [`NO_MORE_RUNS`]. Before that nobody counts. If V8 takes a piece for itself on
    /// another thread at the same moment, that one can be in here, too.
    of_the_rest: AtomicUsize,
    /// Mappings that are there now. V8 gives back buffers on threads of its own, too.
    mappings: Mutex<usize>,
}

impl Taken {
    fn mappings(&self) -> MutexGuard<'_, usize> {
        self.mappings.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

thread_local! {
    static REFUSES_NOBODY: Cell<bool> = const { Cell::new(false) };
}

/// While V8 loads a state in `body` a buffer is refused only if the system has no room: V8 ends the process when it gets none. What that
/// can take is bounded by [`OfAState`]. No code of a program runs in `body`.
pub(crate) fn refuses_nobody<R>(body: impl FnOnce() -> R) -> R {
    struct Before(bool);
    impl Drop for Before {
        fn drop(&mut self) {
            REFUSES_NOBODY.set(self.0);
        }
    }
    let _before = Before(REFUSES_NOBODY.replace(true));
    body()
}

/// The most that a state may have, which is checked when it is made. So what counts for it is no more than its program can have in any case: of the larger
/// ones the [`FEW`], of the others its part, also beside 63 programs. It is loaded before its program can take anything.
const MOST_SMALL: usize = 16 * 1024;
const MOST_SMALL_BYTES: usize = 24 << 20;
/// V8 has blocks of its own for each buffer, however small: we measured 226 bytes for one with a single byte, that one included.
const FOR_EACH: usize = 256;

// Buffers of all sizes together take about twice their bytes at most, with what stays unused at the end of a piece. So much counts for the
// program when its state is loaded.
const _: () = assert!(
    MOST_SMALL * FOR_EACH + 2 * MOST_SMALL_BYTES <= (NO_MORE_BUFFERS - NO_MORE_RUNS) / heap::SLOTS
);

/// The buffers of a state.
#[derive(Default)]
pub(crate) struct OfAState {
    large: usize,
    small: usize,
    small_bytes: usize,
}

impl OfAState {
    pub(crate) fn add(&mut self, len: usize) {
        if len > malloc::LARGEST_BLOCK {
            self.large += 1;
        } else {
            self.small += 1;
            self.small_bytes += len;
        }
    }

    /// # Errors
    ///
    /// What to say to whoever wrote the setup.
    pub(crate) fn check(&self) -> Result<(), String> {
        let Self {
            large,
            small,
            small_bytes,
        } = *self;
        if !cfg!(feature = "ptrcomp")
            || large <= FEW && small <= MOST_SMALL && small_bytes <= MOST_SMALL_BYTES
        {
            return Ok(());
        }
        Err(format!(
            "The setup left too many ArrayBuffers: {large} of about 960 KiB or more, and {small} smaller ones with {} KiB together. An \
             environment can have {FEW} of about 960 KiB or more, and {MOST_SMALL} smaller ones with {} KiB together. Make one large \
             ArrayBuffer instead, and cut it into parts: `new Uint8Array(buffer, offset, length)`.",
            small_bytes.div_ceil(1024),
            MOST_SMALL_BYTES / 1024,
        ))
    }
}

/// Memory for a buffer, or null. With zeros in it if `is_zeroed`.
pub(crate) fn allocate(taken: &Taken, len: usize, is_zeroed: bool) -> *mut c_void {
    if len > malloc::LARGEST_BLOCK {
        return map(taken, len);
    }
    if used() < NO_MORE_RUNS || used_after_a_look() < NO_MORE_RUNS {
        // The hot path: that was five loads. `Budget::allocate` has one more.
        return malloc::block_or_null(len, is_zeroed);
    }
    let block = allocate_of_the_rest(taken, len, || malloc::block_or_null(len, false));
    if is_zeroed && !block.is_null() {
        // Here and not above, so that nobody has to wait for it.
        // SAFETY: `len` bytes that are ours, and nobody else knows them yet.
        unsafe { block.cast::<u8>().write_bytes(0, len) };
    }
    block
}

/// # Safety
///
/// `data` came from [`allocate`] for the same `taken` and `len`, is not null, and nobody uses it any more.
pub(crate) unsafe fn free(taken: &Taken, data: *mut c_void, len: usize) {
    if len > malloc::LARGEST_BLOCK {
        // SAFETY: the caller's word. `allocate` maps what is longer.
        unsafe { Mapping::of(len).give_back(data) };
        is_unmapped(taken);
    } else {
        // SAFETY: the caller's word. `allocate` has it from `malloc`.
        unsafe { libc::free(data) };
    }
}

#[cold]
fn allocate_of_the_rest(
    taken: &Taken,
    len: usize,
    get: impl FnOnce() -> *mut c_void,
) -> *mut c_void {
    /// One after the other: else what one takes would count for all that ask at the same moment, and one program could use up the
    /// parts of the others. No program is lost in here, see [`malloc::uncounted`].
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    say_if_new();
    let is_refused = || {
        // Unless there is room for a whole piece: what counts for a state is no whole number of them.
        let is_over = used() >= NO_MORE_BUFFERS
            || taken.of_the_rest.load(Ordering::Relaxed) + PIECE > part_of_the_rest();
        is_over && !REFUSES_NOBODY.get()
    };
    // Who has nothing left to get does not hold up the others.
    if is_refused() {
        return ptr::null_mut();
    }
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    if is_refused() {
        return ptr::null_mut();
    }
    let before = malloc::pool_kept();
    let block = get();
    if REFUSES_NOBODY.get() {
        // Not by the piece: of several that load at once, one could open them all, and have nothing left when it begins.
        (taken.of_the_rest).fetch_add(FOR_EACH + 2 * len, Ordering::Relaxed);
        return block;
    }
    // A block of this size needs no more than one.
    if malloc::pool_kept() > before {
        taken.of_the_rest.fetch_add(PIECE, Ordering::Relaxed);
    }
    block
}

/// How much each program may take from [`NO_MORE_RUNS`] on. For the most programs that were there since: else one that waits until others
/// have ended could have their parts, and one that is still there not its own.
fn part_of_the_rest() -> usize {
    static MOST: AtomicUsize = AtomicUsize::new(1);
    // No more can take anything at once. The others are over, and only their isolates are still there.
    let runs = process::runs().min(heap::SLOTS);
    let most = MOST.fetch_max(runs, Ordering::Relaxed).max(runs);
    // In whole pieces: else the first ones would each have one more, and the last what is left.
    (NO_MORE_BUFFERS - NO_MORE_RUNS) / PIECE / most * PIECE
}

/// What the service has been told: 0, or one of these.
static SAID: AtomicU8 = AtomicU8::new(0);
const WORN_OUT: u8 = 1;
const ALL_HAVE_TO_GO: u8 = 2;

fn stage() -> u8 {
    if used() < NO_MORE_RUNS {
        return 0;
    }
    match used_after_a_look() {
        ALL_GO.. => ALL_HAVE_TO_GO,
        NO_MORE_RUNS.. => WORN_OUT,
        _ => 0,
    }
}

/// Wakes the watchdog if it has something to say. Can be called inside `malloc`.
pub(crate) fn say_if_new() {
    if stage() > SAID.load(Ordering::Relaxed) {
        watchdog::wake();
    }
}

/// Calls `tell` once for each step: the process takes no more runs, and those that are there have to stop, too, if it gets `true`. Whoever
/// comes second returns when that is done.
pub(crate) fn tell_if_new(tell: impl FnOnce(bool)) {
    static ONE_TELLS: Mutex<()> = Mutex::new(());
    /// The most that anybody has begun to tell. What is taken can become less meanwhile, when V8 gives back large blocks.
    static BEGUN: AtomicU8 = AtomicU8::new(0);
    if stage().max(BEGUN.load(Ordering::Acquire)) <= SAID.load(Ordering::Acquire) {
        return;
    }
    let _turn = ONE_TELLS.lock().unwrap_or_else(PoisonError::into_inner);
    let stage = stage();
    if stage > SAID.load(Ordering::Relaxed) {
        BEGUN.store(stage, Ordering::Release);
        tell(stage == ALL_HAVE_TO_GO);
        SAID.store(stage, Ordering::Release);
    }
}

// Mappings.

/// How many a process may have, and how many it has.
struct Asks {
    most: usize,
    count: Box<dyn FnMut() -> io::Result<usize> + Send>,
    next: Option<Instant>,
}

static ASKS: Mutex<Option<Asks>> = Mutex::new(None);
/// Whether there is somebody to ask, without the lock.
static IS_BOUND: AtomicBool = AtomicBool::new(false);

/// How often we look. Programs cannot bring about more than some thousand in that time, but for those of `malloc` and of large buffers.
const EVERY: Duration = Duration::from_millis(100);
/// If the marks come earlier.
const SOON: Duration = Duration::from_millis(50);

/// Bounds how many mappings the whole process has: pieces of its addresses that the system keeps apart. `most` is what the system
/// allows, and `count` says how many there are. It is asked ten times a second while programs run, and up to twenty times when there are many, on the
/// thread that also ends programs whose time is over. So it must be fast, and neither wait nor panic. If it fails, the process ends as
/// [`start_v8`](crate::start_v8) says.
///
/// When it is not far to `most`, [`Outlet::worn_out`](crate::Outlet::worn_out) comes, and before it is reached all programs end with the
/// limit `process-memory`, or `process-memory-of-all` [among strangers](crate::Program::among_strangers). Without this call V8 ends the
/// process when the system refuses it a mapping.
///
/// If `most` is so high that programs cannot reach it by themselves, `count` is never asked, and neither without the feature `ptrcomp`. On macOS there is no
/// such limit: do not call this there.
///
/// ```
/// isotape_core::start_v8(|why| {
///     eprintln!("{why}");
///     std::process::exit(1)
/// });
/// if cfg!(target_os = "linux") {
///     let most = std::fs::read_to_string("/proc/sys/vm/max_map_count")?;
///     isotape_core::bound_mappings(most.trim().parse()?, || {
///         Ok(std::fs::read_to_string("/proc/self/maps")?.lines().count())
///     });
/// }
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn bound_mappings(most: usize, count: impl FnMut() -> io::Result<usize> + Send + 'static) {
    /// Three times what Linux allows by itself. By calculation 64 programs that take all of everything come to less than 150,000.
    /// The [shared bytes](crate::SharedBytes) of the service are not in that: with thousands for each run they can be more.
    const NEVER_REACHED: usize = 200_000;
    if !cfg!(feature = "ptrcomp") || most >= NEVER_REACHED {
        return;
    }
    *lock_asks() = Some(Asks {
        most,
        count: Box::new(count),
        next: None,
    });
    IS_BOUND.store(true, Ordering::Release);
}

/// When to look for the first time after programs have begun to run.
pub(crate) fn first_look_at_mappings(now: Instant) -> Option<Instant> {
    IS_BOUND.load(Ordering::Acquire).then(|| now + EVERY)
}

fn lock_asks() -> MutexGuard<'static, Option<Asks>> {
    ASKS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// For the watchdog, while programs run. Says when to look again. `None` if there is no bound.
pub(crate) fn look_at_mappings(now: Instant) -> Option<Instant> {
    let mut asks = lock_asks();
    let asks = asks.as_mut()?;
    if let Some(next) = asks.next.filter(|next| now < *next) {
        return Some(next);
    }
    // Before the count: what is taken in between is in both then, which is too much and not too little.
    let can_come = can_come(
        malloc::pool_used(),
        LARGE.load(Ordering::Relaxed),
        process::runs().min(heap::SLOTS),
    );
    let there = (asks.count)().unwrap_or_else(|error| {
        engine::die(format_args!(
            "the system does not say how many mappings the process has: {error}"
        ))
    });
    let earlier = earlier(there, can_come, asks.most);
    EARLIER.store(earlier, Ordering::Relaxed);
    let next = now + if earlier == 0 { EVERY } else { SOON };
    asks.next = Some(next);
    Some(next)
}

/// Of `malloc` for each piece, and for each larger buffer: the memory, and the closed pages around it.
const FOR_A_PIECE: usize = 6;
const FOR_A_LARGE_ONE: usize = 3;

/// How many mappings `malloc` up to [`ALL_GO`] and larger buffers can still take, if so much is `used`, and there are `large` of those.
fn can_come(used: usize, large: usize, runs: usize) -> usize {
    let pieces = ALL_GO.saturating_sub(used) / PIECE;
    let large = (MOST - FEW + runs * FEW).saturating_sub(large);
    pieces * FOR_A_PIECE + large * FOR_A_LARGE_ONE
}

/// By how much the marks have to come earlier, so that all fits into `most`: as if `malloc` had taken already what the others have too
/// many of.
fn earlier(there: usize, can_come: usize, most: usize) -> usize {
    /// For what comes until the next look, and until all programs have stopped. Also for the larger buffers of runs that begin meanwhile, and
    /// of isolates that have no run yet or no more: 192 mappings each if they take all they may.
    const SPARE: usize = 4096;
    let too_many = (there + can_come + SPARE).saturating_sub(most);
    (too_many.div_ceil(FOR_A_PIECE) * PIECE).min(POOL)
}

/// The mappings of larger buffers, of all programs.
static LARGE: AtomicUsize = AtomicUsize::new(0);
/// The same without the first [`FEW`] of each program.
static SHARED: AtomicUsize = AtomicUsize::new(0);

/// As many has a program that is alone. If there are several, each can have an equal part, and [`FEW`] in any case, also when others have
/// all the rest: so a process can have up to [`FEW`] more for each further program. The system counts two or
/// three for each: the memory, and the closed pages around it, which can be one with those of the next. `malloc` has six for each piece.
/// docs/memory.md has the sum, and a test.
///
/// Measured with `malloc` filled nearly to [`ALL_GO`], which is 39,000 of them, and 32 programs with [`FEW`] buffers, all the memories and
/// modules they can have, and holes in their heaps: the process had 56,655 of the 65,530 that Linux often allows. If V8's `malloc` maps such a
/// buffer, that needs six. So up to 32 programs can need no more than they could if all came from there: 16 GiB with six for each 2 MiB are
/// 49,152, and so are [`ALL_GO`] with 960 + 33 * 64 buffers, those of an isolate made ahead among them. If there is more, [`look_at_mappings`] sees it.
const MOST: usize = 1024;
const FEW: usize = 64;

/// Whether a program that has `own` mappings can have one more, if [`SHARED`] is `shared`.
fn may_map(own: usize, shared: usize, runs: usize) -> bool {
    own < FEW || shared < MOST - FEW && own < MOST / runs.max(1)
}

fn map(taken: &Taken, len: usize) -> *mut c_void {
    {
        let mut own = taken.mappings();
        if *own >= FEW {
            let runs = process::runs();
            // Whoever is refused is never in the count: else programs that go on asking would seem to have what is left for another.
            let one_more = |shared| {
                (REFUSES_NOBODY.get() || may_map(*own, shared, runs)).then_some(shared + 1)
            };
            if (SHARED.try_update(Ordering::Relaxed, Ordering::Relaxed, one_more)).is_err() {
                return ptr::null_mut();
            }
        }
        *own += 1;
    }
    LARGE.fetch_add(1, Ordering::Relaxed);
    let data = Mapping::of(len).take();
    if data.is_null() {
        is_unmapped(taken);
    }
    data
}

fn is_unmapped(taken: &Taken) {
    let mut own = taken.mappings();
    *own -= 1;
    LARGE.fetch_sub(1, Ordering::Relaxed);
    if *own >= FEW {
        SHARED.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Pages for one buffer with a closed one before and behind them: if V8 ever reads or writes past the last page of a buffer, that ends the
/// process and does not reach the next one. V8's `malloc` does the same for blocks of that size.
#[derive(Clone, Copy)]
struct Mapping {
    page: usize,
    /// Of the pages in the middle.
    open: usize,
}

impl Mapping {
    /// `len` is no more than a buffer can have, so the sums do not overflow.
    fn of(len: usize) -> Self {
        // SAFETY: asks for a number, and does not fail for this one.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        Self {
            page,
            open: len.next_multiple_of(page),
        }
    }

    fn all(self) -> usize {
        self.open + 2 * self.page
    }

    /// The first byte of the open pages, or null if the system has none. They are full of zeros.
    fn take(self) -> *mut c_void {
        let flags = libc::MAP_PRIVATE | libc::MAP_ANON;
        // SAFETY: new pages at a place that the system chooses, so nobody else's change.
        let start =
            unsafe { libc::mmap(ptr::null_mut(), self.all(), libc::PROT_NONE, flags, -1, 0) };
        if start == libc::MAP_FAILED {
            return ptr::null_mut();
        }
        let data = start.wrapping_byte_add(self.page);
        let access = libc::PROT_READ | libc::PROT_WRITE;
        // SAFETY: the pages in the middle of our new ones.
        if unsafe { libc::mprotect(data, self.open, access) } != 0 {
            // SAFETY: just taken, and nobody has seen them.
            unsafe { self.give_back(data) };
            return ptr::null_mut();
        }
        data
    }

    /// # Safety
    ///
    /// `data` came from [`take`](Self::take) of an equal one, and nobody uses the pages any more.
    unsafe fn give_back(self, data: *mut c_void) {
        let start = data.wrapping_byte_sub(self.page);
        // SAFETY: the caller's word: these are all pages that `take` got.
        if unsafe { libc::munmap(start, self.all()) } != 0 {
            engine::die(format_args!(
                "the system does not take back the memory of a buffer: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
}

#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use isotape_protocol::Violation;

    use super::*;
    use crate::control::Stop;
    use crate::malloc::{Account, PRETENDED_OF_POOL};
    use crate::process::Place;
    use crate::run::tests::{is_alone, is_alone_with, running_with};
    use crate::{Limits, Lost, Outlet, Program};

    const MIB: usize = 1 << 20;

    /// From now on `bytes` are taken, or a little more.
    pub(crate) fn pretend(bytes: usize) {
        PRETENDED_OF_POOL.store(0, Ordering::Relaxed);
        PRETENDED_OF_POOL.store(bytes - malloc::pool_used(), Ordering::Relaxed);
    }

    /// Whether the memory can be read, without reading it.
    fn is_open(at: *const c_void) -> bool {
        let mut pipe = [0; 2];
        // SAFETY: the system fills the two numbers.
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        // SAFETY: the system looks whether it can read there, and says no if not.
        let written = unsafe { libc::write(pipe[1], at, 1) };
        // SAFETY: both are ours, and closed once.
        let closed = pipe.map(|end| unsafe { libc::close(end) });
        assert_eq!(closed, [0; 2]);
        written == 1
    }

    /// Whether the page is somebody's, open or closed: else the system gives it to whoever asks for this place.
    fn is_taken(page: *mut c_void) -> bool {
        let flags = libc::MAP_PRIVATE | libc::MAP_ANON;
        // SAFETY: a new page. The system goes elsewhere if this place is not free.
        let got = unsafe { libc::mmap(page, 1, libc::PROT_NONE, flags, -1, 0) };
        assert_ne!(got, libc::MAP_FAILED);
        // SAFETY: just taken.
        assert_eq!(unsafe { libc::munmap(got, 1) }, 0);
        got != page
    }

    #[test]
    fn blocks_are_counted_where_we_look() {
        if !is_alone("addresses::tests::blocks_are_counted_where_we_look") {
            return;
        }
        let used = malloc::pool_used;
        let is_so = || assert_eq!(used(), malloc::pool_taken());
        is_so();
        let take = |len: usize, count: usize| -> Vec<*mut c_void> {
            (0..count)
                .map(|_| malloc::block_or_null(len, true))
                .collect()
        };
        let free = |blocks: Vec<*mut c_void>| {
            for block in blocks {
                assert!(!block.is_null());
                // SAFETY: from `take`, once.
                unsafe { libc::free(block) };
            }
        };
        // Two of the largest fit into a piece, and pieces stay.
        let before = used();
        let blocks = take(malloc::LARGEST_BLOCK, 20);
        let after = used();
        assert!((9 * PIECE..=11 * PIECE).contains(&(after - before)));
        is_so();
        free(blocks);
        assert_eq!(used(), after);
        // What is larger gives back what it has.
        let blocks = take(malloc::LARGEST_BLOCK + 1, 20);
        assert_eq!(used(), after + 20 * PIECE);
        is_so();
        free(blocks);
        assert_eq!(used(), after);
        is_so();
    }

    /// One that was taken before V8 started, and goes after it.
    #[test]
    fn a_block_from_before_counts_until_it_is_gone() {
        static BLOCK: std::sync::atomic::AtomicPtr<c_void> =
            std::sync::atomic::AtomicPtr::new(ptr::null_mut());
        let first = || {
            // SAFETY: plain use of `malloc`.
            let block = unsafe { libc::malloc(100 * MIB) };
            BLOCK.store(block, Ordering::Relaxed);
        };
        let name = "addresses::tests::a_block_from_before_counts_until_it_is_gone";
        if !is_alone_with(name, engine::abort, first) {
            return;
        }
        let used = malloc::pool_used();
        assert!(used >= 100 * MIB);
        assert_eq!(used, malloc::pool_taken());
        // SAFETY: from `malloc`, once.
        unsafe { libc::free(BLOCK.load(Ordering::Relaxed)) };
        assert!(malloc::pool_taken() <= used - 100 * MIB);
        assert_eq!(malloc::pool_used_after_a_look(), malloc::pool_taken());
        assert_eq!(malloc::pool_used(), malloc::pool_taken());
    }

    #[test]
    fn a_large_buffer_has_pages_of_its_own_between_closed_ones() {
        if !is_alone("addresses::tests::a_large_buffer_has_pages_of_its_own_between_closed_ones") {
            return;
        }
        let taken = Taken::default();
        let used = malloc::pool_used();
        for len in [malloc::LARGEST_BLOCK + 1, MIB, 3 * MIB + 1] {
            let data = allocate(&taken, len, false);
            let Mapping { page, open } = Mapping::of(len);
            assert!(open >= len && open - len < page);
            // SAFETY: `len` bytes that are ours.
            let bytes = unsafe { std::slice::from_raw_parts_mut(data.cast::<u8>(), len) };
            assert!(bytes.iter().all(|byte| *byte == 0), "{len}");
            bytes.fill(0xaa);
            let places = [
                data.wrapping_byte_sub(1),
                data,
                data.wrapping_byte_add(open - 1),
                data.wrapping_byte_add(open),
            ];
            assert_eq!(places.map(|at| is_open(at)), [false, true, true, false]);
            let closed = [data.wrapping_byte_sub(page), data.wrapping_byte_add(open)];
            assert_eq!(closed.map(is_taken), [true; 2]);
            // SAFETY: from `allocate`, once.
            unsafe { free(&taken, data, len) };
            assert_eq!(places.map(|at| is_open(at)), [false; 4], "{len}");
            // They were its own, and not of somebody beside it.
            assert_eq!(closed.map(is_taken), [false; 2], "{len}");
        }
        // The system has no such range.
        assert!(allocate(&taken, 1 << 60, true).is_null());
        assert_eq!(*taken.mappings(), 0);
        assert_eq!(malloc::pool_used(), used);
    }

    #[test]
    fn whoever_has_many_mappings_is_refused_and_the_others_are_not() {
        // Alone it can have all.
        const ALL: usize = MOST - FEW;
        assert!(may_map(MOST - 1, ALL - 1, 1));
        assert!(!may_map(MOST, ALL, 1));
        // Four that are there from the start get the same, however fast the first one is.
        let mut shared = 0;
        let parts = [(); 4].map(|()| {
            let of = |own: usize| shared + own.saturating_sub(FEW);
            let own = (0..).find(|own| !may_map(*own, of(*own), 4)).unwrap();
            shared = of(own);
            own
        });
        assert_eq!(parts, [MOST / 4; 4]);
        // The first few there are always.
        assert!(!may_map(FEW, ALL, 8) && may_map(FEW - 1, ALL, 8));
        assert!(may_map(0, 0, 0));
    }

    /// Each takes all that it gets. As many as there were at the most share what is left, also when only one is still there.
    #[test]
    fn nobody_takes_what_is_left_for_another() {
        if !is_alone("addresses::tests::nobody_takes_what_is_left_for_another") {
            return;
        }
        pretend(NO_MORE_RUNS);
        let takes_all = |taken: &Taken| {
            let get = || {
                PRETENDED_OF_POOL.fetch_add(PIECE, Ordering::Relaxed);
                ptr::dangling_mut()
            };
            let one = || allocate_of_the_rest(taken, 1, get);
            (0..).take_while(|_| !one().is_null()).count()
        };
        let mut places: Vec<_> = (0..4).map(|_| Place::take(&Limits::default())).collect();
        let part = (NO_MORE_BUFFERS - NO_MORE_RUNS) / PIECE / 4;
        let programs: [Taken; 4] = Default::default();
        for taken in &programs[..3] {
            assert_eq!(takes_all(taken), part);
            places.pop();
            assert_eq!(takes_all(taken), 0);
        }
        assert_eq!(takes_all(&programs[3]), part);
        assert!(malloc::pool_used() >= NO_MORE_BUFFERS);
        assert_eq!(takes_all(&Taken::default()), 0);

        // It does not come out even.
        drop(places);
        pretend(NO_MORE_RUNS);
        let _places: Vec<_> = (0..20).map(|_| Place::take(&Limits::default())).collect();
        let part = (NO_MORE_BUFFERS - NO_MORE_RUNS) / PIECE / 20;
        for _ in 0..20 {
            assert_eq!(takes_all(&Taken::default()), part);
        }

        // What counts for a state is no whole number of pieces.
        let part = (NO_MORE_BUFFERS - NO_MORE_RUNS) / PIECE / 20;
        let has_a_state = Taken::default();
        has_a_state.of_the_rest.store(1, Ordering::Relaxed);
        pretend(NO_MORE_RUNS);
        assert_eq!(takes_all(&has_a_state), part - 1);

        // Of so many most are over, and their isolates on their way out.
        pretend(NO_MORE_RUNS);
        let _more: Vec<_> = (0..100).map(|_| Place::take(&Limits::default())).collect();
        let part = (NO_MORE_BUFFERS - NO_MORE_RUNS) / PIECE / heap::SLOTS;
        assert_eq!(takes_all(&Taken::default()), part);
    }

    /// Also to one that asks at the same moment, and keeps nothing.
    #[test]
    fn a_piece_counts_for_one_program_only() {
        if !is_alone("addresses::tests::a_piece_counts_for_one_program_only") {
            return;
        }
        pretend(NO_MORE_RUNS);
        let before = malloc::pool_used();
        let programs: [Taken; 4] = Default::default();
        std::thread::scope(|scope| {
            for (index, taken) in programs.iter().enumerate() {
                let get = move || {
                    std::thread::yield_now();
                    // The last one finds room in what is there.
                    if index < 3 {
                        PRETENDED_OF_POOL.fetch_add(PIECE, Ordering::Relaxed);
                    }
                    std::thread::yield_now();
                    ptr::dangling_mut()
                };
                scope.spawn(move || {
                    for _ in 0..200 {
                        assert!(!allocate_of_the_rest(taken, 1, get).is_null());
                    }
                });
            }
        });
        let counted: usize = programs
            .iter()
            .map(|taken| taken.of_the_rest.load(Ordering::Relaxed))
            .sum();
        assert!(counted >= 600 * PIECE);
        assert!(
            counted <= malloc::pool_used() - before,
            "{}",
            counted / PIECE
        );

        // What V8 has for itself at that moment, on another thread: a large block, which goes back, and pieces that stay.
        let one = Taken::default();
        let mut large = ptr::null_mut();
        allocate_of_the_rest(&one, 1, || {
            large = malloc::block_or_null(100 * MIB, false);
            ptr::dangling_mut()
        });
        assert!(!large.is_null());
        // SAFETY: just taken.
        unsafe { libc::free(large) };
        assert_eq!(one.of_the_rest.load(Ordering::Relaxed), 0);
        allocate_of_the_rest(&one, 1, || {
            PRETENDED_OF_POOL.fetch_add(5 * PIECE, Ordering::Relaxed);
            ptr::dangling_mut()
        });
        assert_eq!(one.of_the_rest.load(Ordering::Relaxed), PIECE);

        // The same block again, and what the first one wrote is gone.
        let old = allocate(&one, 5000, false);
        // SAFETY: 5000 bytes that are ours, freed once.
        unsafe {
            old.write_bytes(0xaa, 5000);
            free(&one, old, 5000);
        }
        let data = allocate(&one, 5000, true);
        assert_eq!(data, old);
        // SAFETY: 5000 bytes that are ours, with zeros in them.
        let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), 5000) };
        assert!(bytes.iter().all(|byte| *byte == 0));
        // SAFETY: from `allocate`, once.
        unsafe { free(&one, data, 5000) };
    }

    #[test]
    fn a_program_gets_as_many_mappings_as_it_may() {
        if !is_alone("addresses::tests::a_program_gets_as_many_mappings_as_it_may") {
            return;
        }
        let takes_all = |taken: &Taken| -> Vec<*mut c_void> {
            (0..=MOST)
                .map(|_| allocate(taken, MIB, true))
                .take_while(|data| !data.is_null())
                .collect()
        };
        let gives_back = |taken: &Taken, all: Vec<*mut c_void>| {
            for data in all {
                // SAFETY: from `takes_all` for the same one, once.
                unsafe { free(taken, data, MIB) };
            }
        };
        let [first, second, third] = <[Taken; 3]>::default();
        let _place = Place::take(&Limits::default());
        let all = takes_all(&first);
        assert_eq!(all.len(), MOST);
        assert_eq!(LARGE.load(Ordering::Relaxed), MOST);
        // One that comes later has the few that are there for each.
        let _another = Place::take(&Limits::default());
        let few = takes_all(&second);
        assert_eq!(few.len(), FEW);
        gives_back(&first, all);
        gives_back(&second, few);
        let halves = [&first, &second].map(takes_all);
        assert_eq!([halves[0].len(), halves[1].len()], [MOST / 2; 2]);
        // These two have their first few beside what all share, so that much of it is left.
        let mut few = takes_all(&third);
        assert_eq!(few.len(), FEW + FEW);
        // V8 ends the process if a state gets none.
        let one_more = refuses_nobody(|| allocate(&third, MIB, true));
        assert!(!one_more.is_null());
        few.push(one_more);
        assert!(allocate(&third, MIB, true).is_null());
        let [half, other] = halves;
        gives_back(&first, half);
        gives_back(&second, other);
        gives_back(&third, few);
        assert_eq!(SHARED.load(Ordering::Relaxed), 0);
        assert_eq!(LARGE.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn whoever_is_refused_takes_no_mapping_from_another() {
        if !is_alone("addresses::tests::whoever_is_refused_takes_no_mapping_from_another") {
            return;
        }
        let _places = [(); 2].map(|()| Place::take(&Limits::default()));
        // One mapping is left. These have more than their part, and go on asking.
        SHARED.store(MOST - FEW - 1, Ordering::Relaxed);
        let is_over = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let taken = Taken::default();
                    *taken.mappings() = MOST / 2;
                    while !is_over.load(Ordering::Relaxed) {
                        assert!(allocate(&taken, MIB, true).is_null());
                    }
                });
            }
            let taken = Taken::default();
            *taken.mappings() = FEW;
            let refused = (0..2000).filter(|_| {
                let data = allocate(&taken, MIB, true);
                if !data.is_null() {
                    // SAFETY: from `allocate`, once.
                    unsafe { free(&taken, data, MIB) };
                }
                data.is_null()
            });
            let refused = refused.count();
            is_over.store(true, Ordering::Relaxed);
            assert_eq!(refused, 0);
        });
        assert_eq!(SHARED.load(Ordering::Relaxed), MOST - FEW - 1);
    }

    /// If V8 comes to need more of them for its blocks, [`MOST`] is too high.
    #[cfg(target_os = "linux")]
    #[test]
    fn all_that_programs_can_have_fits_into_the_mappings_of_linux() {
        if !is_alone("addresses::tests::all_that_programs_can_have_fits_into_the_mappings_of_linux")
        {
            return;
        }
        let maps = || {
            let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
            maps.lines().count()
        };
        let at_first = maps();
        // The blocks stay: this process ends soon.
        let (before, used) = (at_first, malloc::pool_kept());
        for len in [9_000, 50_000, 300_000, malloc::LARGEST_BLOCK] {
            for _ in 0..50 * PIECE / len {
                assert!(!malloc::block_or_null(len, false).is_null());
            }
        }
        let pieces = (malloc::pool_kept() - used) / PIECE;
        assert!(pieces >= 150, "{pieces}");
        let for_malloc = (maps() - before) * (ALL_GO / PIECE) / pieces;

        let before = maps();
        let taken = Taken::default();
        let buffers = [(); 200].map(|()| allocate(&taken, MIB, true));
        // Every other one goes, so that no two are side by side.
        for data in buffers.iter().step_by(2) {
            // SAFETY: from `allocate`, once.
            unsafe { free(&taken, *data, MIB) };
        }
        let for_a_buffer = (maps() - before).div_ceil(buffers.len() / 2);

        // An isolate, its WebAssembly memories, and its modules: docs/memory.md. The holes in the heaps are not in this sum, see `MOST`
        // for a measurement with them.
        const FOR_A_PROGRAM: usize = 312 + 256 * 3;
        let sum = at_first
            + for_malloc
            + (MOST - FEW) * for_a_buffer
            + 16 * (FEW * for_a_buffer + FOR_A_PROGRAM);
        assert!(
            sum <= 65_530,
            "{sum}: {for_malloc} for malloc, {for_a_buffer} for a buffer"
        );
    }

    struct Says(mpsc::Sender<String>);

    impl Outlet for Says {
        fn call(&self, _: u32, _: &mut Vec<u8>) {
            unreachable!("no host functions");
        }
        fn leaving(&self, why: Lost) {
            self.0.send(format!("leaving: {}", why.name())).unwrap();
        }
        fn worn_out(&self, by: u32) {
            // Nobody may end for it before the service has heard this.
            let late = if crate::watchdog::have_all_to_go() {
                ", too late"
            } else {
                ""
            };
            self.0.send(format!("worn out by {by}{late}")).unwrap();
        }
        fn ended(&self, body: Vec<u8>) {
            let body = String::from_utf8_lossy(&body);
            self.0.send(format!("ended: {body}")).unwrap();
        }
        fn broken(&self, violation: Violation) -> ! {
            panic!("{violation}")
        }
    }

    /// V8 can take its blocks in one long call, in which nothing else wakes the watchdog.
    #[test]
    fn a_block_of_v8_is_enough_to_notice() {
        if !is_alone("addresses::tests::a_block_of_v8_is_enough_to_notice") {
            return;
        }
        let (says, said) = mpsc::channel();
        let sleeps = "export default await new Promise((done) => setTimeout(done, 2_000_000))";
        // The watchdog looks by itself when one of them may be over, or the timer: so late that only a wake can end the program.
        // Without one this waits for ever.
        let limits = Limits {
            cpu_time: Duration::from_secs(6_000),
            wall_time: Duration::from_secs(6_000),
            ..Limits::default()
        };
        let _run = crate::start(Program::new(sleeps).limits(limits), Says(says)).unwrap();
        while crate::watchdog::how_many_wait() == 0 {
            assert!(said.try_recv().is_err(), "it has ended");
            std::thread::yield_now();
        }
        // A buffer is enough, too. When this is said the watchdog is through with its look, and sleeps after it.
        pretend(NO_MORE_RUNS);
        let taken = Taken::default();
        let buffer = allocate(&taken, 10, true);
        // SAFETY: just taken.
        unsafe { free(&taken, buffer, 10) };
        assert_eq!(said.recv().unwrap(), "worn out by 0");
        pretend(ALL_GO);
        let account = Account::default();
        malloc::hold(&account, 1);
        assert_eq!(said.recv().unwrap(), "worn out by 0");
        let end = said.recv().unwrap();
        assert!(end.starts_with("ended: \u{2}\u{4}"), "{end}");
    }

    /// It was let in before, and its code begins only now.
    #[test]
    fn a_program_that_begins_after_all_had_to_go_goes_too() {
        if !is_alone("addresses::tests::a_program_that_begins_after_all_had_to_go_goes_too") {
            return;
        }
        crate::watchdog::pretend_all_have_to_go();
        let (says, said) = mpsc::channel();
        let code = "export default await new Promise((done) => setTimeout(done, 1000))";
        let _run = crate::start(Program::new(code), Says(says)).unwrap();
        let end = said.recv().unwrap();
        assert!(end.starts_with("ended: \u{2}\u{4}"), "{end}");
    }

    /// So no neighbour can be in its way.
    #[test]
    fn a_state_with_the_most_large_buffers_is_loaded_beside_a_program_that_has_all() {
        if !is_alone(
            "addresses::tests::a_state_with_the_most_large_buffers_is_loaded_beside_a_program_that_has_all",
        ) {
            return;
        }
        let make = |count: usize| {
            format!("Array.from({{ length: {count} }}, () => new ArrayBuffer(961 << 10))")
        };
        let state = crate::snapshot::tests::stored(&format!("globalThis.all = {}", make(FEW)));
        let limits = Limits {
            array_buffer_bytes: MOST * MIB,
            cpu_time: Duration::from_secs(60),
            wall_time: Duration::from_secs(60),
            ..Limits::default()
        };
        let (says, said) = mpsc::channel();
        let takes_all = format!(
            "const all = {}; await new Promise((done) => setTimeout(done, 60_000)); export default all.length",
            make(MOST)
        );
        let has_all = Program::new(takes_all).limits(limits.clone());
        let _has_all = crate::start(has_all, Says(says.clone())).unwrap();
        while SHARED.load(Ordering::Relaxed) < MOST - FEW {
            assert!(said.try_recv().is_err(), "it has ended");
            std::thread::yield_now();
        }
        let wants_more =
            "let why; try { new ArrayBuffer(961 << 10) } catch (error) { why = error.name }
             export default `${all.length} and a ${why}`";
        let second = Program::new(wants_more).snapshot(&state).limits(limits);
        let _second = crate::start(second, Says(says)).unwrap();
        let end = said.recv().unwrap();
        assert!(end.contains("64 and a RangeError"), "{end}");
    }

    /// Three blocks of this size fit into a piece, so the first of three programs opens each.
    #[test]
    fn each_of_several_states_that_load_at_once_counts_for_its_own_program() {
        if !is_alone(
            "addresses::tests::each_of_several_states_that_load_at_once_counts_for_its_own_program",
        ) {
            return;
        }
        const LEN: usize = 512 << 10;
        let programs: [Taken; 3] = Default::default();
        pretend(NO_MORE_RUNS);
        let before = malloc::pool_kept();
        // They stay until this process ends.
        refuses_nobody(|| {
            for _ in 0..MOST_SMALL_BYTES / LEN {
                for taken in &programs {
                    assert!(!allocate(taken, LEN, false).is_null());
                }
            }
        });
        let took = malloc::pool_kept() - before;
        let counted = programs.map(|taken| taken.of_the_rest.into_inner());
        let part = (NO_MORE_BUFFERS - NO_MORE_RUNS) / heap::SLOTS;
        assert!(counted.iter().all(|counted| *counted < part), "{counted:?}");
        assert!(took <= counted.iter().sum(), "{took} of {counted:?}");
    }

    /// With what V8 has for each buffer.
    #[test]
    fn a_state_with_the_most_small_buffers_fits_into_the_part_of_each_of_64() {
        if !is_alone(
            "addresses::tests::a_state_with_the_most_small_buffers_fits_into_the_part_of_each_of_64",
        ) {
            return;
        }
        // Of all sizes from 1 to 3071.
        const LEN: usize = 2 * MOST_SMALL_BYTES / MOST_SMALL;
        let state = crate::snapshot::tests::stored(&format!(
            "globalThis.all = Array.from({{ length: {MOST_SMALL} }}, (_, i) => new ArrayBuffer(1 + i % {}))",
            LEN - 1
        ));
        let limits = Limits {
            array_buffer_bytes: 2 * MOST_SMALL_BYTES,
            cpu_time: Duration::from_secs(60),
            wall_time: Duration::from_secs(60),
            ..Limits::default()
        };
        let (says, said) = mpsc::channel();
        let before = malloc::pool_kept();
        // They stay, so none gets what another had. The first may get what the setup had.
        let runs = [(); 4].map(|()| {
            let waits = "export default await new Promise((done) => setTimeout(done, 60_000))";
            let program = Program::new(waits).snapshot(&state).limits(limits.clone());
            crate::start(program, Says(says.clone())).unwrap()
        });
        while crate::watchdog::how_many_wait() < runs.len() {
            assert!(said.try_recv().is_err(), "one has ended");
            std::thread::yield_now();
        }
        let took = malloc::pool_kept() - before;
        assert!(took > 3 * MOST_SMALL_BYTES, "{took}");
        let part = (NO_MORE_BUFFERS - NO_MORE_RUNS) / heap::SLOTS;
        assert!(took <= runs.len() * part, "{took}");
    }

    /// It ends before the watchdog knows it, and there may never be another one here that lives longer.
    #[test]
    fn a_run_that_has_no_room_for_its_input_says_that_the_addresses_are_used_up() {
        if !is_alone(
            "addresses::tests::a_run_that_has_no_room_for_its_input_says_that_the_addresses_are_used_up",
        ) {
            return;
        }
        let (says, said) = mpsc::channel();
        pretend(ALL_GO);
        // One byte in a `Uint8Array`.
        let input = crate::Input::in_message(&std::sync::Arc::new(vec![9, 1, 42]), 0);
        let _run = crate::start(Program::new("").input(input), Says(says)).unwrap();
        assert_eq!(said.recv().unwrap(), "worn out by 0");
        let said = said.recv().unwrap();
        assert!(said.starts_with("ended: \u{4}"), "{said}");
        assert!(crate::watchdog::have_all_to_go());
    }

    /// The one that comes second would else say its end before that, and the next run would come here.
    #[test]
    fn no_run_says_its_end_while_another_still_says_that_the_addresses_are_used_up() {
        if !is_alone(
            "addresses::tests::no_run_says_its_end_while_another_still_says_that_the_addresses_are_used_up",
        ) {
            return;
        }
        static SECOND_COMES: std::sync::Barrier = std::sync::Barrier::new(2);
        struct Slow(Says);
        impl Outlet for Slow {
            fn call(&self, _: u32, _: &mut Vec<u8>) {
                unreachable!("nothing runs");
            }
            fn leaving(&self, why: Lost) {
                self.0.leaving(why);
            }
            fn worn_out(&self, by: u32) {
                // V8 gives back a large block of its own.
                PRETENDED_OF_POOL.store(0, Ordering::Relaxed);
                SECOND_COMES.wait();
                // It has all the time it needs to come first.
                for _ in 0..10_000 {
                    std::thread::yield_now();
                }
                self.0.worn_out(by);
            }
            fn ended(&self, body: Vec<u8>) {
                self.0.ended(body);
            }
            fn broken(&self, violation: Violation) -> ! {
                self.0.broken(violation)
            }
        }
        let (says, said) = mpsc::channel();
        let run = || running_with(&Limits::default(), 7, Slow(Says(says.clone())));
        let (first, second) = (run(), run());
        pretend(NO_MORE_RUNS);
        std::thread::spawn(move || first.say_end(Vec::new()));
        std::thread::spawn(move || {
            SECOND_COMES.wait();
            second.say_end(Vec::new());
        });
        assert_eq!(said.recv().unwrap(), "worn out by 0");
        assert_eq!(said.recv().unwrap(), "ended: ");
        assert_eq!(said.recv().unwrap(), "ended: ");
    }

    /// However it has ended, and also if the program may have nothing more: the thread would be lost with the locks of the service.
    #[test]
    fn a_run_that_nobody_watches_says_that_the_addresses_are_used_up_before_its_end() {
        if !is_alone(
            "addresses::tests::a_run_that_nobody_watches_says_that_the_addresses_are_used_up_before_its_end",
        ) {
            return;
        }
        let (says, said) = mpsc::channel();
        let run = running_with(&Limits::default(), 7, Says(says));
        pretend(NO_MORE_RUNS);
        std::thread::spawn(move || {
            malloc::without_room(&run.control.memory, || run.say_end(Vec::new()));
        });
        assert_eq!(said.recv().unwrap(), "worn out by 0");
        assert_eq!(said.recv().unwrap(), "ended: ");
    }

    /// Its end was said before its thread was done, and what that did since then can have used them up.
    #[test]
    fn a_run_says_that_the_addresses_are_used_up_before_it_is_back() {
        if !is_alone(
            "addresses::tests::a_run_says_that_the_addresses_are_used_up_before_it_is_back",
        ) {
            return;
        }
        struct IsBack(Says);
        impl Outlet for IsBack {
            fn call(&self, _: u32, _: &mut Vec<u8>) {
                unreachable!("nothing runs");
            }
            fn leaving(&self, why: Lost) {
                self.0.leaving(why);
            }
            fn worn_out(&self, by: u32) {
                self.0.worn_out(by);
            }
            fn ended(&self, _: Vec<u8>) {
                self.0.0.send("ended".into()).unwrap();
            }
            fn back(&self) {
                self.0.0.send("back".into()).unwrap();
            }
            fn broken(&self, violation: Violation) -> ! {
                self.0.broken(violation)
            }
        }
        let (says, said) = mpsc::channel();
        let run = running_with(&Limits::default(), 7, IsBack(Says(says)));
        run.control.stop(Stop::Cancelled);
        run.say_overdue();
        assert_eq!(said.recv().unwrap(), "ended");
        assert!(run.finish().is_none());
        pretend(NO_MORE_RUNS);
        // Its thread would be lost with the locks of the service if this counted for the program.
        std::thread::spawn(move || {
            malloc::without_room(&run.control.memory, || run.say_back_if_awaited());
        });
        assert_eq!(said.recv().unwrap(), "worn out by 0");
        assert_eq!(said.recv().unwrap(), "back");
    }

    /// The whole way of a process whose addresses run out, as its service hears it.
    #[test]
    fn a_process_is_replaced_and_its_programs_stop_before_the_addresses_are_used_up() {
        if !is_alone(
            "addresses::tests::a_process_is_replaced_and_its_programs_stop_before_the_addresses_are_used_up",
        ) {
            return;
        }
        let (says, said) = mpsc::channel();
        let start = |code: &str| {
            let limits = Limits {
                cpu_time: Duration::from_secs(60),
                wall_time: Duration::from_secs(60),
                ..Limits::default()
            };
            let program = Program::new(code).limits(limits).tenant(7);
            crate::start(program, Says(says.clone())).unwrap()
        };
        let hears = || said.recv().unwrap();
        // Takes small buffers until it is refused, says so in its result, and has large ones all the same.
        const UNTIL_REFUSED: &str = "export default async () => {
            for (;;) {
              try { new Uint8Array(5000) } catch (error) {
                const large = new Uint8Array(3e6).fill(1);
                return `${error.name}, and ${large.length} bytes`;
              }
              await new Promise((done) => setTimeout(done, 1));
            }
          }";
        // It takes no buffer, only what V8 has for itself.
        const FORMATS: &str = "export default async () => {
            for (;;) {
              globalThis.last = new Intl.NumberFormat('de');
              await new Promise((done) => setTimeout(done, 1));
            }
          }";
        let _first = start(UNTIL_REFUSED);
        let _second = start(FORMATS);
        // One that has not begun by then would go back.
        while crate::watchdog::how_many_wait() < 2 {
            assert!(said.try_recv().is_err(), "one has ended");
            std::thread::yield_now();
        }
        pretend(NO_MORE_RUNS);
        assert_eq!(hears(), "worn out by 0");
        let _third = start("export default 1");
        let said = hears();
        assert!(
            said.starts_with("ended: \u{8}"),
            "one more has begun: {said}"
        );
        pretend(NO_MORE_BUFFERS);
        let said = hears();
        assert!(said.contains("RangeError, and 3000000 bytes"), "{said}");
        pretend(ALL_GO);
        assert_eq!(hears(), "worn out by 0");
        let said = hears();
        assert!(crate::watchdog::have_all_to_go());
        // A limit, and that is the memory of the process.
        assert!(said.starts_with("ended: \u{2}\u{4}"), "{said}");
    }

    #[test]
    fn the_marks_come_earlier_by_what_does_not_fit() {
        let in_pieces = |there, used, large, runs| {
            let can_come = can_come(used, large, runs);
            earlier(there, can_come, 65_530) / PIECE
        };
        // 39,936 for `malloc`, 3 * 1024 for the larger buffers of one program, and 4096 to spare.
        assert_eq!(in_pieces(18_426, 0, 0, 1), 0);
        assert_eq!(in_pieces(18_427, 0, 0, 1), 1);
        assert_eq!(in_pieces(18_426 + 600, 0, 0, 1), 100);
        // What is there already cannot come.
        assert_eq!(in_pieces(18_426 + 600, 100 * PIECE, 0, 1), 0);
        assert_eq!(in_pieces(18_426 + 300, 0, 100, 1), 0);
        // Each further program can have more.
        assert_eq!(in_pieces(18_426, 0, 0, 2), 64 / 2);
        // All that counts is what the system says: here nothing more can come, and all have to go.
        assert_eq!(
            in_pieces(65_000, ALL_GO, MOST, 1),
            (65_000_usize + 4096 - 65_530).div_ceil(6)
        );
        // However many: no sum overflows.
        assert_eq!(earlier(1 << 40, 0, 0), POOL);
    }

    /// The whole way of a process whose mappings run out, as its service hears it. The system does not have to refuse any for that.
    #[test]
    fn a_process_is_replaced_and_its_programs_stop_before_the_mappings_are_used_up() {
        if !is_alone(
            "addresses::tests::a_process_is_replaced_and_its_programs_stop_before_the_mappings_are_used_up",
        ) {
            return;
        }
        static THERE: AtomicUsize = AtomicUsize::new(500);
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        bound_mappings(65_530, || {
            LOOKS.fetch_add(1, Ordering::Relaxed);
            Ok(THERE.load(Ordering::Relaxed))
        });
        let (says, said) = mpsc::channel();
        let start = |code: &str| {
            let limits = Limits {
                cpu_time: Duration::from_secs(60),
                wall_time: Duration::from_secs(60),
                ..Limits::default()
            };
            let program = Program::new(code).limits(limits).tenant(7);
            crate::start(program, Says(says.clone())).unwrap()
        };
        let looks_twice = || {
            let before = LOOKS.load(Ordering::Relaxed);
            while LOOKS.load(Ordering::Relaxed) < before + 2 {
                assert!(said.try_recv().is_err(), "one has ended");
                std::thread::yield_now();
            }
        };
        let _waits = start("export default new Promise((done) => setTimeout(done, 2_000_000))");
        let _asks = start(
            "const wait = () => new Promise((done) => setTimeout(done, 1));
            try { for (;;) { new ArrayBuffer(900_000); await wait(); } } catch (error) { globalThis.is = error.name; }
            export default is;",
        );
        // One that has not begun by then would go back.
        while crate::watchdog::how_many_wait() < 2 {
            assert!(said.try_recv().is_err(), "one has ended");
            std::thread::yield_now();
        }
        // As many as programs had that took all they could: `malloc` can still have all it may.
        THERE.store(12_000, Ordering::Relaxed);
        looks_twice();
        assert!(said.try_recv().is_err());
        THERE.store(45_000, Ordering::Relaxed);
        assert_eq!(said.recv().unwrap(), "worn out by 0");
        let _refused = start("export default 1");
        let refused = said.recv().unwrap();
        assert!(refused.starts_with("ended: \u{8}"), "{refused}");
        // 12 GiB, if `malloc` had them: no more small buffers.
        THERE.store(56_500, Ordering::Relaxed);
        let refused = said.recv().unwrap();
        assert!(refused.contains("RangeError"), "{refused}");
        THERE.store(62_000, Ordering::Relaxed);
        assert_eq!(said.recv().unwrap(), "worn out by 0");
        // A limit, and that is the memory of the process.
        let ended = said.recv().unwrap();
        assert!(ended.starts_with("ended: \u{2}\u{4}"), "{ended}");
    }

    /// Programs cannot get there, so nobody has to look.
    #[test]
    fn a_system_that_allows_a_million_mappings_is_not_asked() {
        if !is_alone("addresses::tests::a_system_that_allows_a_million_mappings_is_not_asked") {
            return;
        }
        bound_mappings(1_048_576, || unreachable!("nobody asks"));
        assert!(first_look_at_mappings(Instant::now()).is_none());
        assert!(look_at_mappings(Instant::now()).is_none());
    }
}
