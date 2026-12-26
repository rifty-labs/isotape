//! Where buffers lie, and how much of the addresses of the process they take. Memory is bounded elsewhere. This is about places,
//! which can run out while next to nothing is in them.
//!
//! **Buffers of up to 960 KiB** come from V8's `malloc`. It has 16 GiB of addresses for the whole process, in pieces of 2 MiB,
//! and it gives a piece back never: only the pages in it. When there is none left, whoever asks next ends the process: V8 itself,
//! or we. So long before that
//!
//! - from [`NO_MORE_RUNS`] on the process takes no more runs, and it is replaced when those that are there have ended;
//! - from there to [`NO_MORE_BUFFERS`] is for the programs that are still there, for each the same [part](part_of_the_rest). Whoever has
//!   used up its own gets no more such buffers, and the others do not notice;
//! - the rest is for V8 itself and for the service, whose blocks nobody can refuse. If it comes to [`ALL_GO`], the programs have
//!   to stop, with the limit for the memory of the process.
//!
//! **Larger ones** have a [mapping](Mapping) of their own, which is gone with the buffer. Of those a system can have a limit, too: Linux often
//! allows a process 65,530.
//!
//! Who is refused gets a `RangeError`, as for a buffer over the limit.

use std::cell::Cell;
use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use crate::malloc::{self, PIECE, POOL};
use crate::{engine, heap, process, spare, watchdog};

pub(crate) const NO_MORE_RUNS: usize = POOL / 2;
pub(crate) const NO_MORE_BUFFERS: usize = POOL / 4 * 3;
/// Between this and the end is as much as all programs together may have of V8's working memory before they are lost. Blocks just over 960 KiB
/// take twice as many addresses as they have bytes, and we know of nothing in V8 that takes thousands of those.
const ALL_GO: usize = POOL / 16 * 13;

/// What the buffers of one program have taken.
#[derive(Default)]
pub(crate) struct Taken {
    /// Of the addresses that `malloc` keeps, in bytes, since [`NO_MORE_RUNS`], with what was [`PROMISED`]. Before that nobody counts. If V8 takes a piece for itself on
    /// another thread at the same moment, that one can be in here, too.
    of_the_rest: AtomicUsize,
    /// Mappings that are there now.
    mappings: AtomicUsize,
}

thread_local! {
    static REFUSES_NOBODY: Cell<bool> = const { Cell::new(false) };
    /// Those among [`MAPPINGS`] that are promised to the state on this thread, and not made yet.
    static PROMISED_MAPPINGS: Cell<usize> = const { Cell::new(0) };
}

/// While V8 loads a state in `body` a buffer is refused only if the system has no room: V8 ends the process when it gets none. There is
/// room for all of them, see [`ForAState`]. No code of a program runs in `body`.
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

/// Addresses of `malloc` that are promised to states, which are being loaded or about to be. For [`NO_MORE_RUNS`] they count as taken: so
/// what programs take from then on comes out of their own parts, and never out of this.
static PROMISED: AtomicUsize = AtomicUsize::new(0);

/// Small buffers of states that came without a promise, and with one.
#[cfg(test)]
pub(crate) static LOADED: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];

/// What the buffers of a state take, or a little more.
#[derive(Clone, Copy, Default)]
pub(crate) struct Needs {
    /// Of `malloc`.
    pub(crate) addresses: usize,
    pub(crate) mappings: usize,
}

impl Needs {
    /// For one more buffer. Together they take less than twice their bytes, with what stays unused at the end of a piece, but for the smallest. And V8 has blocks of its own for each
    /// buffer, however small: we measured 226 bytes for one with a single byte, that one included.
    pub(crate) fn add(&mut self, len: usize) {
        const FOR_EACH: usize = 256;
        self.addresses += FOR_EACH;
        if len > malloc::LARGEST_BLOCK {
            self.mappings += 1;
        } else {
            self.addresses += 2 * len;
        }
    }
}

/// What is missing for the buffers of a state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Short {
    /// They never come back.
    Addresses,
    /// They come back with the buffers of others.
    Mappings,
}

/// Room for the buffers of a state, until it is loaded: one state on a thread, and this thread loads it. While it loads, its addresses of
/// `malloc` count twice.
pub(crate) struct ForAState {
    addresses: usize,
    _stays_on_its_thread: PhantomData<*const ()>,
}

impl ForAState {
    /// Up to [`NO_MORE_RUNS`] and [`MOST`].
    pub(crate) fn take(needs: Needs) -> Result<Self, Short> {
        let mut room = Self {
            addresses: 0,
            _stays_on_its_thread: PhantomData,
        };
        // No state has more: together its buffers have no more than 1 GiB. What it says need not be true, and in a process of its own each
        // has to fit.
        let addresses = needs.addresses.min(NO_MORE_RUNS / 2);
        let mappings = needs.mappings.min(MOST);
        if addresses == 0 {
            return Ok(room);
        }
        // What is taken is read after what is promised: of a state that was loaded meanwhile the one or the other is in the sum.
        let more = |all| {
            let used = malloc::pool_used_after_a_look();
            (used + all + addresses <= NO_MORE_RUNS).then_some(all + addresses)
        };
        (PROMISED.try_update(Ordering::Acquire, Ordering::Acquire, more))
            .map_err(|_| Short::Addresses)?;
        room.addresses = addresses;
        if mappings > 0 {
            let more = |all| (all + mappings <= MOST).then_some(all + mappings);
            // What is promised by now is given back here if this fails.
            (MAPPINGS
                .0
                .try_update(Ordering::Relaxed, Ordering::Relaxed, more))
            .map_err(|_| Short::Mappings)?;
            PROMISED_MAPPINGS.set(mappings);
        }
        Ok(room)
    }
}

impl Drop for ForAState {
    fn drop(&mut self) {
        if self.addresses == 0 {
            return;
        }
        PROMISED.fetch_sub(self.addresses, Ordering::Release);
        let mappings = PROMISED_MAPPINGS.take();
        if mappings > 0 {
            MAPPINGS.0.fetch_sub(mappings, Ordering::Relaxed);
        }
    }
}

/// Memory for a buffer, or null. With zeros in it if `is_zeroed`.
pub(crate) fn allocate(taken: &Taken, len: usize, is_zeroed: bool) -> *mut c_void {
    if len > malloc::LARGEST_BLOCK {
        return map(taken, len);
    }
    let promised = PROMISED.load(Ordering::Relaxed);
    #[cfg(test)]
    if REFUSES_NOBODY.get() {
        LOADED[usize::from(promised > 0)].fetch_add(1, Ordering::Relaxed);
    }
    if malloc::pool_used() + promised < NO_MORE_RUNS
        || malloc::pool_used_after_a_look() + promised < NO_MORE_RUNS
    {
        // The hot path: that was five loads. `Budget::allocate` has one more.
        return malloc::block_or_null(len, is_zeroed);
    }
    let block = allocate_of_the_rest(taken, || malloc::block_or_null(len, false));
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
fn allocate_of_the_rest(taken: &Taken, get: impl FnOnce() -> *mut c_void) -> *mut c_void {
    /// One after the other: else what one takes would count for all that ask at the same moment, and one program could use up the
    /// parts of the others. No program is lost in here, see [`malloc::uncounted`].
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    say_if_new();
    let is_refused = || {
        let is_over = malloc::pool_used() >= NO_MORE_BUFFERS
            || taken.of_the_rest.load(Ordering::Relaxed) >= part_of_the_rest();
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
    let runs = process::runs();
    // Until then others may still begin: only what is promised to a state counts as taken, and that is over soon.
    let most = if malloc::pool_used() < NO_MORE_RUNS {
        runs.max(1)
    } else {
        MOST.fetch_max(runs, Ordering::Relaxed).max(runs)
    };
    // In whole pieces: else the first ones would each have one more, and the last what is left.
    (NO_MORE_BUFFERS - NO_MORE_RUNS) / PIECE / most * PIECE
}

/// What the service has heard: 0, or one of these.
static SAID: AtomicU8 = AtomicU8::new(0);
const WORN_OUT: u8 = 1;
const ALL_HAVE_TO_GO: u8 = 2;

fn stage() -> u8 {
    if malloc::pool_used() < NO_MORE_RUNS {
        return 0;
    }
    match malloc::pool_used_after_a_look() {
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

/// For the watchdog, once for each step: the process takes no more runs. `Some(true)` if those that are there have to stop, too.
pub(crate) fn news() -> Option<bool> {
    let stage = stage();
    (stage > SAID.fetch_max(stage, Ordering::Relaxed)).then_some(stage == ALL_HAVE_TO_GO)
}

/// Whether [`news`] has said that all have to stop.
pub(crate) fn all_have_to_go() -> bool {
    SAID.load(Ordering::Relaxed) == ALL_HAVE_TO_GO
}

// Mappings.

/// In a cache line of its own: each small buffer reads what would be beside it, and this changes with each large one.
#[repr(align(128))]
struct Alone(AtomicUsize);

static MAPPINGS: Alone = Alone(AtomicUsize::new(0));

/// All together, those of states included, but for the first [`FEW`] of each program. Each has an equal part of this. The system counts two or
/// three for each: the memory, and the closed pages around it, which can be one with those of the next. `malloc` has six for each piece.
/// docs/memory.md has the sum, and a test.
///
/// Measured with `malloc` filled to 12 GiB, which is 37,000 of them, and 16 programs at the most they can have of buffers, no two of them side
/// by side, of memories and of modules: the process had 44,963 of the 65,530 that Linux often allows.
/// Not in that: 3,000 more of `malloc` up to [`ALL_GO`], and the holes in the heaps, two for each 512 KiB of 3.5 GiB at most: 14,000.
const MOST: usize = 1536;
const FEW: usize = 64;

/// Whether a program that has `own` mappings can have one more.
fn may_map(own: usize, all: usize, runs: usize) -> bool {
    own < FEW || all < MOST && own < MOST / runs.max(1)
}

fn map(taken: &Taken, len: usize) -> *mut c_void {
    let promised = PROMISED_MAPPINGS.get();
    if REFUSES_NOBODY.get() && promised > 0 {
        // It is in the count.
        PROMISED_MAPPINGS.set(promised - 1);
    } else {
        let own = taken.mappings.load(Ordering::Relaxed);
        let runs = process::runs();
        // Whoever is refused is never in the count: else programs that go on asking would seem to have what is left for another.
        let one_more = |all| (REFUSES_NOBODY.get() || may_map(own, all, runs)).then_some(all + 1);
        let count = || {
            (MAPPINGS
                .0
                .try_update(Ordering::Relaxed, Ordering::Relaxed, one_more))
            .is_ok()
        };
        // Who is alone can have them all, also those of the isolate made ahead. Beside others it would go for whoever asks for too many.
        let is_counted = count()
            || runs <= 1 && own < MOST && {
                spare::let_go();
                heap::wait_until_it_is_gone();
                count()
            };
        if !is_counted {
            return ptr::null_mut();
        }
    }
    taken.mappings.fetch_add(1, Ordering::Relaxed);
    let data = Mapping::of(len).take();
    if data.is_null() {
        is_unmapped(taken);
    }
    data
}

fn is_unmapped(taken: &Taken) {
    MAPPINGS.0.fetch_sub(1, Ordering::Relaxed);
    taken.mappings.fetch_sub(1, Ordering::Relaxed);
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
    use crate::malloc::{Account, PRETENDED_OF_POOL};
    use crate::process::Place;
    use crate::run::tests::{is_alone, is_alone_with};
    use crate::{Limits, Lost, Outlet, Program, Snapshot};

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
        assert_eq!(taken.mappings.load(Ordering::Relaxed), 0);
        assert_eq!(MAPPINGS.0.load(Ordering::Relaxed), 0);
        assert_eq!(malloc::pool_used(), used);
    }

    #[test]
    fn whoever_has_many_mappings_is_refused_and_the_others_are_not() {
        // Alone it can have all.
        assert!(may_map(MOST - 1, MOST - 1, 1));
        assert!(!may_map(MOST, MOST, 1));
        // Four that are there from the start get the same, however fast the first one is.
        let mut all = 0;
        let parts = [(); 4].map(|()| {
            let own = (0..).find(|own| !may_map(*own, all + own, 4)).unwrap();
            all += own;
            own
        });
        assert_eq!(parts, [MOST / 4; 4]);
        // The first few there are always.
        assert!(!may_map(FEW, MOST, 8) && may_map(FEW - 1, MOST, 8));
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
            let one = || allocate_of_the_rest(taken, get);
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
                        assert!(!allocate_of_the_rest(taken, get).is_null());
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
        allocate_of_the_rest(&one, || {
            large = malloc::block_or_null(100 * MIB, false);
            ptr::dangling_mut()
        });
        assert!(!large.is_null());
        // SAFETY: just taken.
        unsafe { libc::free(large) };
        assert_eq!(one.of_the_rest.load(Ordering::Relaxed), 0);
        allocate_of_the_rest(&one, || {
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
        // One that comes later has the few that are there for each.
        let _another = Place::take(&Limits::default());
        let few = takes_all(&second);
        assert_eq!(few.len(), FEW);
        gives_back(&first, all);
        gives_back(&second, few);
        let halves = [&first, &second].map(takes_all);
        assert_eq!([halves[0].len(), halves[1].len()], [MOST / 2; 2]);
        let mut few = takes_all(&third);
        assert_eq!(few.len(), FEW);
        // V8 ends the process if a state gets none.
        let one_more = refuses_nobody(|| allocate(&third, MIB, true));
        assert!(!one_more.is_null());
        few.push(one_more);
        assert!(allocate(&third, MIB, true).is_null());
        let [half, other] = halves;
        gives_back(&first, half);
        gives_back(&second, other);
        gives_back(&third, few);
        assert_eq!(MAPPINGS.0.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn nobody_takes_what_is_promised_to_a_state() {
        if !is_alone("addresses::tests::nobody_takes_what_is_promised_to_a_state") {
            return;
        }
        pretend(NO_MORE_RUNS / 2);
        // Three pieces, or a little less if there was room in one.
        let takes_some = || {
            let taken = Taken::default();
            for _ in 0..6 {
                assert!(!allocate(&taken, malloc::LARGEST_BLOCK, false).is_null());
            }
            taken.of_the_rest.load(Ordering::Relaxed)
        };
        assert_eq!(takes_some(), 0);
        let needs = Needs {
            addresses: NO_MORE_RUNS - malloc::pool_used() - PIECE,
            mappings: 1000,
        };
        let state = ForAState::take(needs).unwrap();
        // Together no more than there is.
        assert_eq!(ForAState::take(needs).err(), Some(Short::Addresses));
        // Now it comes out of the part of the program.
        assert!(takes_some() >= PIECE);
        // While it loads its buffers count once.
        let its = Taken::default();
        refuses_nobody(|| {
            for _ in 0..400 {
                assert!(!allocate(&its, MIB, false).is_null());
            }
        });
        let taken = Taken::default();
        let takes_all = || {
            let more = (0..=MOST).take_while(|_| !allocate(&taken, MIB, false).is_null());
            more.count()
        };
        assert_eq!(takes_all(), MOST - 1000);
        // What it did not need is there for others.
        drop(state);
        assert_eq!(takes_all(), 600);
        assert_eq!(takes_some(), 0);
    }

    #[test]
    fn whoever_is_refused_takes_no_mapping_from_another() {
        if !is_alone("addresses::tests::whoever_is_refused_takes_no_mapping_from_another") {
            return;
        }
        let _places = [(); 2].map(|()| Place::take(&Limits::default()));
        // One mapping is left. These have more than their part, and go on asking.
        MAPPINGS.0.store(MOST - 1, Ordering::Relaxed);
        let is_over = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let taken = Taken::default();
                    taken.mappings.store(MOST / 2, Ordering::Relaxed);
                    while !is_over.load(Ordering::Relaxed) {
                        assert!(allocate(&taken, MIB, true).is_null());
                    }
                });
            }
            let taken = Taken::default();
            taken.mappings.store(FEW, Ordering::Relaxed);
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
        assert_eq!(MAPPINGS.0.load(Ordering::Relaxed), MOST - 1);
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

        // An isolate, its WebAssembly memories, and its modules: docs/memory.md. That is far more than 16 programs had when we measured
        // it, so the holes in the heaps are not in this sum: see `MOST`.
        const FOR_A_PROGRAM: usize = 312 + 256 * 3;
        let sum =
            at_first + for_malloc + MOST * for_a_buffer + 16 * (FEW * for_a_buffer + FOR_A_PROGRAM);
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
        let sleeps = "export default await new Promise((done) => setTimeout(done, 20_000))";
        // The watchdog looks by itself when one of them may be over: long after the program has ended.
        let limits = Limits {
            cpu_time: Duration::from_secs(60),
            wall_time: Duration::from_secs(60),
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

    /// Its run goes back to the service, for another process.
    #[test]
    fn a_state_that_has_no_room_is_not_loaded() {
        if !is_alone("addresses::tests::a_state_that_has_no_room_is_not_loaded") {
            return;
        }
        let state = crate::snapshot::tests::stored(
            "globalThis.all = Array.from({ length: 8 }, () => new Uint8Array(640 << 10))",
        );
        let (says, said) = mpsc::channel();
        let start = || {
            let program = Program::new("export default `${all.length} buffers`").snapshot(&state);
            crate::start(program, Says(says.clone())).unwrap()
        };
        pretend(NO_MORE_RUNS - 40 * PIECE);
        let _first = start();
        let said_first = said.recv().unwrap();
        assert!(said_first.contains("8 buffers"), "{said_first}");
        // As if another one were being loaded. It leaves less than 10 MiB.
        let needs = |addresses, mappings| Needs {
            addresses,
            mappings,
        };
        let left = NO_MORE_RUNS - malloc::pool_used();
        let another = ForAState::take(needs(left - 8 * MIB, 0)).unwrap();
        let _second = start();
        assert_eq!(said.recv().unwrap(), "worn out by 0");
        let end = said.recv().unwrap();
        assert!(end.starts_with("ended: \u{8}"), "{end}");
        drop(another);
        // Room for the bytes, and too many mappings for a large buffer more.
        MAPPINGS.0.store(MOST, Ordering::Relaxed);
        assert_eq!(
            ForAState::take(needs(PIECE, 1)).err(),
            Some(Short::Mappings)
        );
        assert!(ForAState::take(needs(PIECE, 0)).is_ok());
        MAPPINGS.0.store(0, Ordering::Relaxed);
        assert_eq!(PROMISED.load(Ordering::Relaxed), 0);
        // One without buffers takes nothing: its run was accepted before.
        pretend(NO_MORE_RUNS + PIECE);
        assert!(ForAState::take(needs(0, 0)).is_ok());
    }

    const ONE_LARGE: &str = "globalThis.large = new ArrayBuffer(1 << 20)";

    /// `state` has [`ONE_LARGE`].
    fn from_one_large(state: &Snapshot) -> Program {
        Program::new("export default `${large.byteLength} bytes`").snapshot(state)
    }

    /// The mappings come back when that program ends, so the process goes on, and the run goes elsewhere.
    #[test]
    fn a_state_finds_no_room_while_a_program_has_all_mappings() {
        if !is_alone("addresses::tests::a_state_finds_no_room_while_a_program_has_all_mappings") {
            return;
        }
        let state = crate::snapshot::tests::stored(ONE_LARGE);
        let (says, said) = mpsc::channel();
        let takes_all = format!(
            "const all = Array.from({{ length: {MOST} }}, () => new ArrayBuffer(961 << 10));
             await new Promise((done) => setTimeout(done, 60_000));
             export default all.length"
        );
        let limits = Limits {
            array_buffer_bytes: MOST * MIB,
            cpu_time: Duration::from_secs(60),
            wall_time: Duration::from_secs(60),
            ..Limits::default()
        };
        let has_all =
            crate::start(Program::new(takes_all).limits(limits), Says(says.clone())).unwrap();
        while MAPPINGS.0.load(Ordering::Relaxed) < MOST {
            assert!(said.try_recv().is_err(), "it has ended");
            std::thread::yield_now();
        }
        let _second = crate::start(from_one_large(&state), Says(says.clone())).unwrap();
        let end = said.recv().unwrap();
        assert!(end.starts_with("ended: \u{9}"), "{end}");
        has_all.cancel();
        let end = said.recv().unwrap();
        assert!(end.starts_with("ended: \u{3}"), "{end}");
        // Its isolate may be there still. Whoever comes now waits for that.
        let _third = crate::start(from_one_large(&state), Says(says)).unwrap();
        let end = said.recv().unwrap();
        assert!(end.contains("1048576 bytes"), "{end}");
    }

    /// Holds up the thread of its run when that has ended, before the isolate goes.
    struct Stays(mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>);

    impl Outlet for Stays {
        fn call(&self, _: u32, _: &mut Vec<u8>) {
            unreachable!("no host functions");
        }
        fn leaving(&self, why: Lost) {
            panic!("{}", why.name());
        }
        fn worn_out(&self, _: u32) {
            unreachable!("nothing is left behind");
        }
        fn ended(&self, _: Vec<u8>) {
            self.0.send(()).unwrap();
            self.1.lock().unwrap().recv().unwrap();
        }
        fn broken(&self, violation: Violation) -> ! {
            panic!("{violation}")
        }
    }

    #[test]
    fn a_state_waits_for_the_mappings_of_a_run_that_has_ended() {
        if !is_alone("addresses::tests::a_state_waits_for_the_mappings_of_a_run_that_has_ended") {
            return;
        }
        let state = crate::snapshot::tests::stored(ONE_LARGE);
        MAPPINGS.0.store(MOST - 1, Ordering::Relaxed);
        let (says, ended) = mpsc::channel();
        let (goes_on, waits) = mpsc::channel();
        let outlet = Stays(says, Mutex::new(waits));
        let _first = crate::start(from_one_large(&state), outlet).unwrap();
        ended.recv().unwrap();
        assert_eq!(MAPPINGS.0.load(Ordering::Relaxed), MOST);
        let (says, said) = mpsc::channel();
        let second = crate::start(from_one_large(&state), Says(says)).unwrap();
        while crate::heap::tests::WAITS_FOR_OTHERS.load(Ordering::Relaxed) == 0 {
            if let Ok(said) = said.try_recv() {
                panic!("{said}");
            }
            std::thread::yield_now();
        }
        goes_on.send(()).unwrap();
        let end = said.recv().unwrap();
        assert!(end.contains("1048576 bytes"), "{end}");
        // The outlet goes when nothing of the run is left. This keeps it too.
        drop(second);
        assert!(said.recv().is_err());
        // Nobody is there who could have them. That is a mistake of ours, and "no room" would be a lie to the service.
        MAPPINGS.0.store(MOST, Ordering::Relaxed);
        let (says, said) = mpsc::channel();
        let _third = crate::start(from_one_large(&state), Says(says)).unwrap();
        assert_eq!(said.recv().unwrap(), "worn out by 0");
        let end = said.recv().unwrap();
        assert!(end.starts_with("ended: \u{8}"), "{end}");
    }

    /// Else a run that is alone in its process could be sent away, or the process be replaced for it.
    #[test]
    fn the_isolate_made_ahead_goes_for_the_mappings_of_a_state() {
        if !is_alone("addresses::tests::the_isolate_made_ahead_goes_for_the_mappings_of_a_state") {
            return;
        }
        let state = crate::snapshot::tests::stored(ONE_LARGE);
        MAPPINGS.0.store(MOST - 1, Ordering::Relaxed);
        crate::spare::tests::load_ahead_now(&state);
        assert_eq!(MAPPINGS.0.load(Ordering::Relaxed), MOST);
        // That one is for a run with other limits.
        let limits = Limits {
            heap_bytes: 2 * Limits::default().heap_bytes,
            ..Limits::default()
        };
        let (says, said) = mpsc::channel();
        let _run = crate::start(from_one_large(&state).limits(limits), Says(says)).unwrap();
        let end = said.recv().unwrap();
        assert!(end.contains("1048576 bytes"), "{end}");
    }

    /// The docs say that a program that is alone can have them all.
    #[test]
    fn the_isolate_made_ahead_goes_for_the_mappings_of_a_program() {
        if !is_alone("addresses::tests::the_isolate_made_ahead_goes_for_the_mappings_of_a_program")
        {
            return;
        }
        let state = crate::snapshot::tests::stored(ONE_LARGE);
        crate::spare::tests::load_ahead_now(&state);
        assert_eq!(MAPPINGS.0.load(Ordering::Relaxed), 1);
        let takes_all = "const all = []; let why;
             try { for (;;) all.push(new ArrayBuffer(961 << 10)) } catch (error) { why = error.name }
             export default `${all.length} and a ${why}`";
        let limits = Limits {
            array_buffer_bytes: 2 * MOST * MIB,
            cpu_time: Duration::from_secs(60),
            wall_time: Duration::from_secs(60),
            ..Limits::default()
        };
        let (says, said) = mpsc::channel();
        let _run = crate::start(Program::new(takes_all).limits(limits), Says(says)).unwrap();
        let end = said.recv().unwrap();
        assert!(end.contains(&format!("{MOST} and a RangeError")), "{end}");
    }

    /// The state may be loaded long before the process takes no more runs, and most of the programs be gone by then.
    #[test]
    fn a_promise_makes_no_part_smaller_for_good() {
        if !is_alone("addresses::tests::a_promise_makes_no_part_smaller_for_good") {
            return;
        }
        pretend(NO_MORE_RUNS / 2);
        let all = part_of_the_rest();
        let taken = Taken::default();
        let takes_one = || assert!(!allocate(&taken, 1, false).is_null());
        let places = [(); 4].map(|()| Place::take(&Limits::default()));
        let needs = Needs {
            addresses: NO_MORE_RUNS - malloc::pool_used(),
            mappings: 0,
        };
        let state = ForAState::take(needs).unwrap();
        takes_one();
        drop((state, places));
        pretend(NO_MORE_RUNS);
        assert_eq!(part_of_the_rest(), all);
        // From here on nobody comes any more, and what goes leaves its part.
        let places = [(); 4].map(|()| Place::take(&Limits::default()));
        takes_one();
        drop(places);
        assert_eq!(part_of_the_rest(), all / 4);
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
}
