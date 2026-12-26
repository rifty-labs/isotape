//! How many mappings the process can have at the most: pieces of its addresses that the system keeps apart. Linux often allows a process
//! 65,530, and V8 ends the process when it gets no more.
//!
//! The system says how many there are only in a long text, which takes 100 ms when programs map much meanwhile. So we count ourselves, and
//! that is no exact number: each thing that we know of [counts](come) for the most mappings that it can cost, before it is there. The
//! system can put neighbours together, and then there are fewer. What programs can bring about:
//!
//! - each piece of `malloc`, with [`FOR_A_PIECE`];
//! - each buffer of more than 960 KiB, with [`FOR_A_LARGE_ONE`]. As many as programs may have count from the start, so they are never short;
//! - each `WebAssembly.Memory` and resizable buffer: what is open of it, what was open before, and the rest;
//! - each range for the machine code of a module: what is open of it, and the rest;
//! - each page of V8's range for the C++ halves of objects, see [`cpp_heap`];
//! - each step of the heaps, see [`Shape`], and with it what V8 has elsewhere for the objects that lie there, see [`for_steps`];
//! - each segment of the three tables that V8 has for each isolate, see [`isolate_tables`];
//! - each shared bytes in each run;
//! - V8's table of WebAssembly functions, one for the process: all that it can ever have, [`FOR_WEBASSEMBLY`];
//! - all else that V8 and we have: [`FOR_THE_PROCESS`].
//!
//! `tests/mappings.rs` compares this with what the system says. If a new V8 maps something that is not here, and more of it than a few hundred, it turns red.
//!
//! What to do when they get short is in [`addresses`]: what the others have too many of counts there as if `malloc` had taken it.

use std::ops::Range;
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};

use crate::malloc::{self, PIECE};
use crate::{addresses, heap, process, wasm_places};
#[cfg(doc)]
use crate::{cpp_heap, isolate_tables};

/// 2 MiB of `malloc` have closed pages at both ends and one open between them, and what they hold is in up to three parts.
pub(crate) const FOR_A_PIECE: usize = 6;
/// The memory, and the closed pages around it.
pub(crate) const FOR_A_LARGE_ONE: usize = 3;
/// The program and its libraries, 64 isolates with what V8 has for each and their threads, the isolates that are made ahead, V8's own
/// threads. Measured: 50 without a run, and 20 for each. The one that is ahead can have 64 larger buffers in its state, with 192.
const FOR_THE_PROCESS: usize = 2048;
/// V8 opens the table in segments, and closes some between others. There are never more pieces than segments, and one at the end.
const FOR_WEBASSEMBLY: usize = wasm_places::table::SEGMENTS + 1;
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
/// When it is not far to `most`, [`Outlet::worn_out`](crate::Outlet::worn_out) comes. Later programs get no more buffers but larger ones, and no more
/// memories and WebAssembly modules, and before `most` is reached all of them end with the limit `process-memory`, or
/// `process-memory-of-all` [among strangers](crate::Program::among_strangers). Without this call V8 ends the process when the system
/// refuses it a mapping.
///
/// We count what is known to make mappings, with the most that it can cost, and about 4,000 for the process itself. If yours has more of its own, take them off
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
    FOR_THE_PROCESS + FOR_WEBASSEMBLY + SPARE + of_malloc + of_large_ones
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
    if count > 0 {
        COUNT.fetch_sub(count as isize, Ordering::Relaxed);
    }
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

/// Whether the marks come earlier by now. Never, if nobody has said how many the system allows.
pub(crate) fn are_many() -> bool {
    COUNT.load(Ordering::Relaxed) > ROOM.load(Ordering::Relaxed)
}

fn earlier_by(count: isize, room: isize) -> usize {
    let too_many = count.saturating_sub(room).max(0) as usize;
    (too_many.div_ceil(FOR_A_PIECE).saturating_mul(PIECE)).min(malloc::POOL)
}

#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) fn count() -> isize {
    COUNT.load(Ordering::Relaxed)
}

/// As if the system allowed so few that the marks begin to come earlier as soon as one more is counted.
#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) fn no_more_fit() {
    ROOM.store(count(), Ordering::Relaxed);
}

/// The most that the process can have now, and how many of these are set aside for the process itself and for larger buffers that nobody has yet.
/// For tests.
#[doc(hidden)]
pub fn mappings() -> (usize, usize) {
    let of_malloc = malloc::pool_used().div_ceil(PIECE) * FOR_A_PIECE;
    let count = COUNT.load(Ordering::Relaxed).max(0) as usize;
    let aside = FOR_THE_PROCESS + FOR_WEBASSEMBLY;
    let all = aside + of_malloc + count + addresses::shared() * FOR_A_LARGE_ONE;
    let for_large_ones = process::FOR_LARGE_BUFFERS * process::runs();
    // Of a program that has ended less is set aside than for one that runs.
    (all, all.min(aside + for_large_ones))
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

/// Where one mapping of the range of all heaps can end and the next begin.
///
/// Linux joins two neighbours only if they are open or closed alike and were not first written to apart from each other. It remembers that for
/// closed ones too, so a step that has been open once counts for all time. V8 writes to steps as soon as it has opened them. So within a step
/// there is only what it closes there: when an object of several pages was cut short, V8 closes what the object had, and leaves open what is
/// behind that in the last step.
///
/// Many threads open and close steps at the same time. So all that the count of a word depends on is in that word.
pub(crate) struct Shape<const WORDS: usize>([AtomicU64; WORDS]);

/// A word has three bits for each step, one behind the other: from 0 whether it has been open, from [`CUT`] whether it is closed in a part, and from
/// [`WHOLE`] whether all of it is open.
const STEPS: usize = 21;
const CUT: usize = STEPS;
const WHOLE: usize = 2 * STEPS;
const ALL: u64 = (1 << STEPS) - 1;

/// The words for all heaps.
pub(crate) const WORDS: usize = (heap::RANGE_BYTES / heap::PIECE).div_ceil(STEPS);

impl<const WORDS: usize> Shape<WORDS> {
    pub(crate) const fn new() -> Self {
        Self([const { AtomicU64::new(0) }; WORDS])
    }

    /// From `start` to `end` it is about to be opened. In bytes from where the range starts.
    pub(crate) fn opens(&self, start: usize, end: usize) {
        let steps = start / heap::PIECE..end.div_ceil(heap::PIECE);
        self.change(steps, |word, bits| {
            (word | bits | bits << WHOLE) & !(bits << CUT)
        });
        self.is_cut_at(end);
    }

    /// From `start` to `end` it is about to be closed.
    pub(crate) fn closes(&self, start: usize, end: usize) {
        self.is_cut_at(start);
        self.is_cut_at(end);
        let steps = start.div_ceil(heap::PIECE)..end / heap::PIECE;
        self.change(steps, |word, bits| word & !(bits << CUT | bits << WHOLE));
    }

    fn is_cut_at(&self, end: usize) {
        if !end.is_multiple_of(heap::PIECE) {
            let step = end / heap::PIECE;
            self.change(step..step + 1, |word, bit| {
                (word | bit << CUT) & !(bit << WHOLE)
            });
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
            let bits = ALL >> (STEPS - (to - from)) << from;
            let mut was = word.load(Ordering::Relaxed);
            loop {
                let is = new(was, bits);
                if is == was {
                    break;
                }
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

const _: () = assert!(
    heap::RANGE_BYTES / (2048 * SMALLEST_FUNCTION) - heap::RANGE_BYTES / heap::PIECE < SPARE
);

/// What a new function has on the heap, at the least. Measured: 107 bytes for a method that is never called.
pub(crate) const SMALLEST_FUNCTION: usize = 104;

/// What these steps count for. V8 also has tables for each isolate, in segments of 64 KiB, and [`isolate_tables`] counts what is open of them before
/// each collection. What comes until the next one is on the heap until then, and a new segment is right behind one that is open, so it costs one
/// mapping at the most. For that each step that is open counts for one more. Not one that V8 has closed in a part: there was a single large
/// object. The 8,192 buffers or objects with a C++ half that a segment has room for need more than a step, but for some of `Temporal`, and what V8
/// keeps of those outside counts for far more. Of the smallest functions 2,048 need a little less, see [`SMALLEST_FUNCTION`], and if all heaps
/// were full of them, the rest would be in [`SPARE`].
fn for_steps(word: u64) -> usize {
    ends(word) + (word >> WHOLE & ALL).count_ones() as usize
}

/// At how many places of these steps a mapping can end: before each that has been open, behind it if the next has not, and around what is closed
/// in a part of one.
fn ends(word: u64) -> usize {
    let (open, cut) = (word & ALL, word >> CUT & ALL);
    (open.count_ones() + (open & !(open >> 1)).count_ones() + 2 * cut.count_ones()) as usize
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

    /// Else a program could have a count far above what is there, and end the runs of all others with little.
    #[test]
    fn a_step_counts_for_a_segment_only_while_all_of_it_is_open() {
        const PIECE: usize = heap::PIECE;
        let shape = Shape::<1>::new();
        let counts = || for_steps(shape.0[0].load(Ordering::Relaxed));
        // Where it begins and where it ends, and the segment.
        shape.opens(0, PIECE);
        assert_eq!(counts(), 3);
        // A large object that is cut short has one end in its first step and one in its last. Each counts for two: we do not look whether there are more.
        shape.opens(PIECE, 3 * PIECE);
        assert_eq!(counts(), 3 + 2 * 2);
        shape.closes(PIECE + 4096, 2 * PIECE + 8192);
        assert_eq!(counts(), 3 + 2 * 3);
        // It goes, and then the page before it.
        shape.closes(PIECE, 3 * PIECE);
        assert_eq!(counts(), 3 + 2);
        shape.closes(0, PIECE);
        assert_eq!(counts(), 2 + 2);
        // All as if it were new.
        shape.opens(0, 3 * PIECE);
        assert_eq!(counts(), 3 + 2 * 2);
        // An end that V8 has not opened.
        shape.opens(3 * PIECE, 3 * PIECE + 4096);
        assert_eq!(counts(), 3 + 2 * 2 + 3);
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
        let counts = || {
            let words = shape.0.iter().map(|word| word.load(Ordering::Relaxed));
            words.map(ends).sum::<usize>()
        };
        // The most that there can be: each second step has an object that was cut short, and the others are closed again.
        for (step, open) in open.iter_mut().enumerate() {
            let start = step * heap::PIECE;
            shape.opens(start, start + heap::PIECE);
            let data = is_now(
                start,
                start + heap::PIECE,
                libc::PROT_READ | libc::PROT_WRITE,
            );
            // SAFETY: as below.
            unsafe { data.cast::<u8>().write(1) };
            *open = (step + 1) % 2 * page;
        }
        for (step, left) in open.iter().enumerate() {
            let start = step * heap::PIECE;
            let had = if *left > 0 { 35 * page } else { heap::PIECE };
            shape.closes(start + left, start + had);
            is_now(start + left, start + had, libc::PROT_NONE);
        }
        let (counted, all_there) = (counts(), there());
        assert!(all_there >= 2 * open.len() - 2, "{all_there}");
        assert!(counted >= all_there, "{counted} for {all_there}");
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
                // All, or what the object had behind some pages of the first step.
                let left = next(2) * (1 + next(open[step] / page - 1)) * page;
                let had = heap::PIECE / page - left / page;
                let end = end - left.min(1) * next(had) * page;
                shape.closes(start + left, end);
                is_now(start + left, end, libc::PROT_NONE);
                open[steps].fill(0);
                open[step] = left;
            }
            let there = there();
            let counted = counts();
            assert!(counted >= there, "{counted} for {there}");
            most = most.max(there);
            nearest = nearest.min(counted - there);
        }
        // SAFETY: ours, and nobody has a reference into them.
        assert_eq!(unsafe { libc::munmap(all, ALL) }, 0);
        assert!(most > 50 && nearest < 5, "{most}, {nearest}");
    }
}
