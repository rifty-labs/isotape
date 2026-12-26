//! How many mappings the process can have at the most: pieces of its addresses that the system keeps apart. Linux often allows a process
//! 65,530, and V8 ends the process when it gets no more.
//!
//! The system says how many there are only in a long text, which takes 100 ms when programs map much meanwhile. So we count ourselves, and
//! that is a bound, no exact number: each thing [counts](come) for the most mappings that it can cost, before it is there. The
//! system can put neighbours together, and then there are fewer. What programs can bring about:
//!
//! - each piece of `malloc`, with [`FOR_A_PIECE`];
//! - each buffer of more than 960 KiB, with [`FOR_A_LARGE_ONE`]. As many as programs may have count from the start, so they are never short;
//! - each `WebAssembly.Memory` and resizable buffer: what is open of it, and the rest;
//! - each range for the machine code of a module: the same;
//! - each step of the heaps, see [`Shape`], and with it what V8 has elsewhere for the objects that lie there, see [`for_steps`];
//! - each segment of V8's table of WebAssembly functions, and of its table of functions in each isolate, see [`function_table`];
//! - each shared bytes in each run;
//! - all else that V8 and we have: [`FOR_THE_PROCESS`].
//!
//! `tests/mappings.rs` compares this with what the system says. If a new V8 maps something that is not here, it turns red.
//!
//! What to do when they get short is in [`addresses`]: what the others have too many of counts there as if `malloc` had taken it.

use std::ops::Range;
use std::sync::atomic::{AtomicIsize, AtomicU64, AtomicUsize, Ordering};

#[cfg(doc)]
use crate::function_table;
use crate::malloc::{self, PIECE};
use crate::{addresses, heap, process};

/// 2 MiB of `malloc` have closed pages at both ends and one open between them, and what they hold is in up to three parts.
pub(crate) const FOR_A_PIECE: usize = 6;
/// The memory, and the closed pages around it.
pub(crate) const FOR_A_LARGE_ONE: usize = 3;
/// The program and its libraries, 64 isolates with what V8 has for each and their threads, the isolates that are made ahead, V8's own
/// threads. Measured: 50 without a run, and 20 for each.
const FOR_THE_PROCESS: usize = 2048;
/// What comes from when all programs have to go until they have stopped, for what nobody can refuse: pieces of the heaps, and
/// blocks of V8's own.
const SPARE: usize = 4096;

/// All but those of `malloc` and of the process. With [`addresses::FEW`] larger buffers for each run.
static COUNT: AtomicIsize = AtomicIsize::new(0);
/// How large [`COUNT`] can be before the marks of [`addresses`] come earlier. Nobody has said how many the system allows.
static ROOM: AtomicIsize = AtomicIsize::new(isize::MAX);

/// Bounds how many mappings the whole process has: pieces of its addresses that the system keeps apart. `most` is what the system
/// allows, on Linux `vm.max_map_count`. It costs nothing to call this with a number that is never reached.
///
/// When it is not far to `most`, [`Outlet::worn_out`](crate::Outlet::worn_out) comes. Later programs get no more buffers and no more
/// WebAssembly modules, and before `most` is reached all of them end with the limit `process-memory`, or
/// `process-memory-of-all` [among strangers](crate::Program::among_strangers). Without this call V8 ends the process when the system
/// refuses it a mapping.
///
/// We count at least as many as there are, and about 2,000 for the process itself. If yours has more of its own, take them off
/// `most`. Without the feature `ptrcomp` this does nothing. On macOS there is no such limit: do not call this there.
///
/// ```
/// isotape_core::start_v8(|why| {
///     eprintln!("{why}");
///     std::process::exit(1)
/// });
/// if cfg!(target_os = "linux") {
///     let most = std::fs::read_to_string("/proc/sys/vm/max_map_count")?;
///     isotape_core::bound_mappings(most.trim().parse()?);
/// }
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn bound_mappings(most: usize) {
    if !cfg!(feature = "ptrcomp") {
        return;
    }
    // More than any system has.
    let most = most.min(1 << 40);
    ROOM.store(
        most as isize - TAKEN_FROM_THE_START as isize,
        Ordering::Relaxed,
    );
    addresses::say_if_new();
}

const TAKEN_FROM_THE_START: usize = if cfg!(feature = "ptrcomp") {
    let of_malloc = addresses::ALL_GO / PIECE * FOR_A_PIECE;
    let of_large_ones = (addresses::MOST - addresses::FEW) * FOR_A_LARGE_ONE;
    FOR_THE_PROCESS + SPARE + of_malloc + of_large_ones
} else {
    // No mark is ever reached.
    0
};

/// `count` more can be there from now on. Before they are. Can be called inside `malloc` and under V8's locks.
pub(crate) fn come(count: usize) {
    if count > 0 {
        COUNT.fetch_add(count as isize, Ordering::Relaxed);
        addresses::say_if_new();
    }
}

pub(crate) fn go(count: usize) {
    COUNT.fetch_sub(count as isize, Ordering::Relaxed);
}

/// There now, and `was` before.
pub(crate) fn changes(was: usize, is: usize) {
    if is > was {
        come(is - was);
    } else {
        go(was - is);
    }
}

/// By how much the marks have to come earlier, in bytes of `malloc`: as if it had taken already what the others have too many of.
pub(crate) fn earlier() -> usize {
    earlier_by(COUNT.load(Ordering::Relaxed), ROOM.load(Ordering::Relaxed))
}

fn earlier_by(count: isize, room: isize) -> usize {
    let too_many = count.saturating_sub(room).max(0) as usize;
    (too_many.div_ceil(FOR_A_PIECE).saturating_mul(PIECE)).min(malloc::POOL)
}

/// The most that the process can have now, and how many of these are set aside for the process itself and for larger buffers that nobody has yet.
/// For tests.
#[doc(hidden)]
pub fn mappings() -> (usize, usize) {
    let of_malloc = malloc::pool_used().div_ceil(PIECE) * FOR_A_PIECE;
    let count = COUNT.load(Ordering::Relaxed).max(0) as usize;
    let all = FOR_THE_PROCESS + of_malloc + count + addresses::shared() * FOR_A_LARGE_ONE;
    let for_large_ones = process::FOR_LARGE_BUFFERS * process::runs();
    (all, FOR_THE_PROCESS + for_large_ones)
}

/// So many are there for as long as this is.
pub(crate) struct Counted(usize);

impl Counted {
    pub(crate) fn new(count: usize) -> Self {
        come(count);
        Self(count)
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        go(self.0);
    }
}

/// V8's table of WebAssembly functions can have so many segments open now. It closes some between others, but there are never
/// more pieces than segments.
pub(crate) fn table_has(open: usize, segments: usize) {
    let is = (2 * open).min(segments);
    changes(OF_THE_TABLE.swap(is, Ordering::Relaxed), is);
}

/// What the last [`table_has`] counted.
pub(crate) static OF_THE_TABLE: AtomicUsize = AtomicUsize::new(0);

/// Where one mapping of the range of all heaps can end and the next begin.
///
/// Linux joins two neighbours only if they are open or closed alike and were not first written to apart from each other. It remembers that for
/// closed ones too, so a step that has been open once counts for all time. V8 writes to a step as soon as it has opened it, so within a step
/// there is only the place where it is cut.
///
/// Many threads open and close steps at the same time. So all that the count of a word depends on is in that word.
pub(crate) struct Shape<const WORDS: usize>([AtomicU64; WORDS]);

/// The lower half of a word says which steps have been open, the upper half which are closed from somewhere inside to their end.
const STEPS: usize = 32;

impl<const WORDS: usize> Shape<WORDS> {
    pub(crate) const fn new() -> Self {
        Self([const { AtomicU64::new(0) }; WORDS])
    }

    /// From `start` to `end` it is about to be opened. In bytes from where the range starts.
    pub(crate) fn opens(&self, start: usize, end: usize) {
        let steps = start / heap::PIECE..end.div_ceil(heap::PIECE);
        self.change(steps, |word, bits| (word | bits) & !(bits << STEPS));
        self.is_cut_at(end);
    }

    /// From `start` to `end` it is about to be closed.
    pub(crate) fn closes(&self, start: usize, end: usize) {
        self.is_cut_at(start);
        let steps = start.div_ceil(heap::PIECE)..end.div_ceil(heap::PIECE);
        self.change(steps, |word, bits| word & !(bits << STEPS));
    }

    fn is_cut_at(&self, end: usize) {
        if !end.is_multiple_of(heap::PIECE) {
            let step = end / heap::PIECE;
            self.change(step..step + 1, |word, bit| word | bit << STEPS);
        }
    }

    fn change(&self, steps: Range<usize>, new: impl Fn(u64, u64) -> u64) {
        if steps.is_empty() {
            return;
        }
        for (i, word) in (self.0.iter().enumerate())
            .take(steps.end.div_ceil(STEPS))
            .skip(steps.start / STEPS)
        {
            let from = steps.start.saturating_sub(i * STEPS);
            let to = (steps.end - i * STEPS).min(STEPS);
            let bits = u64::from(u32::MAX) >> (STEPS - (to - from)) << from;
            let mut was = word.load(Ordering::Relaxed);
            loop {
                let is = new(was, bits);
                // Before anybody can see the new one, and take off what it has.
                let more = for_steps(is).saturating_sub(for_steps(was));
                come(more);
                match word.compare_exchange_weak(was, is, Ordering::Relaxed, Ordering::Relaxed) {
                    Ok(_) => {
                        go(for_steps(was).saturating_sub(for_steps(is)));
                        break;
                    }
                    Err(other) => {
                        go(more);
                        was = other;
                    }
                }
            }
        }
    }
}

/// What these steps count for. V8 has two more tables for each isolate, and opens and closes them in segments of 64 KiB. Programs can leave holes there.
/// Each step that has been open counts for one segment, too:
///
/// - Functions: [`function_table`] counts what is open before each collection. What comes until the next one is on the heap until then,
///   and 2,048 new functions need at least one step: we have seen none with less than 128 bytes.
/// - What buffers have outside the heap: 8,192 of them are in a segment, and need at least one step. Small collections give these places back, too.
fn for_steps(word: u64) -> usize {
    ends(word) + (word as u32).count_ones() as usize
}

/// At how many places of these steps a mapping can end: before each that has been open, behind it if the next has not, and at each cut.
fn ends(word: u64) -> usize {
    let (open, cut) = (word as u32, (word >> STEPS) as u32);
    (open.count_ones() + (open & !(open >> 1)).count_ones() + cut.count_ones()) as usize
}

#[cfg(all(test, feature = "ptrcomp"))]
mod tests {
    use super::*;

    #[test]
    fn the_marks_come_earlier_by_what_does_not_fit() {
        let pieces = |count, room| earlier_by(count, room) / PIECE;
        assert_eq!(pieces(100, 100), 0);
        assert_eq!(pieces(101, 100), 1);
        assert_eq!(pieces(106, 100), 1);
        assert_eq!(pieces(107, 100), 2);
        // A system that allows less than what `malloc` can take.
        assert_eq!(pieces(0, -12), 2);
        assert_eq!(pieces(1 << 40, isize::MIN), malloc::POOL / PIECE);
        // Nobody has said how many it allows.
        assert_eq!(pieces(1 << 40, isize::MAX), 0);
    }

    /// Opens and closes at random as V8 does, and looks how many mappings the system makes of it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_shape_counts_at_least_as_many_ends_as_the_system_has() {
        const WORDS: usize = 3;
        const ALL: usize = WORDS * STEPS * heap::PIECE;
        // SAFETY: asks for a number.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE;
        // SAFETY: new pages at a place that the system chooses, so nobody else's change.
        let all = unsafe { libc::mmap(std::ptr::null_mut(), ALL, libc::PROT_NONE, flags, -1, 0) };
        assert_ne!(all, libc::MAP_FAILED);
        let is_now = |from: usize, to: usize, access| {
            let start = all.wrapping_byte_add(from);
            // SAFETY: a part of our pages, and nobody has a reference into them.
            assert_eq!(unsafe { libc::mprotect(start, to - from, access) }, 0);
            start
        };
        let there = || {
            let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
            let ours = maps.lines().filter(|line| {
                let from = line.split_once('-').unwrap().0;
                let from = usize::from_str_radix(from, 16).unwrap();
                (all.addr() + 1..all.addr() + ALL).contains(&from)
            });
            ours.count()
        };
        let shape = Shape::<WORDS>::new();
        // To where each step is open.
        let mut open = [0; WORDS * STEPS];
        let mut random = 1_u64;
        let mut next = |below: usize| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            (random % below as u64) as usize
        };
        let (mut most, mut nearest) = (0, usize::MAX);
        for _ in 0..4000 {
            let step = next(open.len());
            let steps = step..(step + 1 + next(3)).min(open.len());
            let (start, end) = (steps.start * heap::PIECE, steps.end * heap::PIECE);
            if open[steps.clone()].iter().all(|open| *open == 0) {
                shape.opens(start, end);
                let data = is_now(start, end, libc::PROT_READ | libc::PROT_WRITE);
                // SAFETY: open now. V8 writes there at once, too.
                unsafe { data.cast::<u8>().write(1) };
                open[steps].fill(heap::PIECE);
            } else if open[step] > page {
                // All, or what is behind a page of the first step.
                let left = next(2) * (1 + next(open[step] / page - 1)) * page;
                shape.closes(start + left, end);
                is_now(start + left, end, libc::PROT_NONE);
                open[steps].fill(0);
                open[step] = left;
            }
            let there = there();
            let words = shape.0.iter().map(|word| word.load(Ordering::Relaxed));
            let counted: usize = words.map(ends).sum();
            assert!(counted >= there, "{counted} for {there}");
            most = most.max(there);
            nearest = nearest.min(counted - there);
        }
        // SAFETY: ours, and nobody has a reference into them.
        assert_eq!(unsafe { libc::munmap(all, ALL) }, 0);
        assert!(most > 50 && nearest < 5, "{most}, {nearest}");
    }
}
