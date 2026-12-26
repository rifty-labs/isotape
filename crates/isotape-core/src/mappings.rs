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

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::malloc::{self, PIECE};
use crate::run::Running;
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
/// When it is not far to `most`, [`Outlet::worn_out`](crate::Outlet::worn_out) comes. Later all programs of the [tenant](crate::Program::tenant) that
/// has the most mappings end with the limit `process-memory`, if there are others and it has more than a small equal part. After that programs get no more
/// buffers but larger ones, and no more memories and WebAssembly modules. (If most of it is `malloc`'s, small buffers can be refused before a tenant
/// goes.) If that is not enough, all of them end before `most` is reached, with the same limit, or with `process-memory-of-all`
/// [among strangers](crate::Program::among_strangers). Without this call V8 ends the process when the system refuses it a mapping.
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

/// By slot, what each program has that goes with it, but for its [heap](heap::mappings_of_programs). Not its larger buffers, which count for each alike,
/// nor its shared bytes, which it has from the service. A little less if its isolate was made ahead.
static OF_PROGRAMS: [AtomicIsize; heap::SLOTS] = [const { AtomicIsize::new(0) }; heap::SLOTS];
/// By slot, the tenant of the program that has it, or had it last.
static TENANTS: [AtomicU32; heap::SLOTS] = [const { AtomicU32::new(0) }; heap::SLOTS];
/// What the programs of each tenant have taken past the first mark that does not go with them, also those that are gone. It is why the process is near its
/// end, whatever else they have. No tenant shares a number with another. Each that is in here has opened a piece at least, and
/// there are no more than 8,192 of them in all, so never more tenants. Mostly far fewer: the process takes no more runs by then.
static FOR_EVER: Mutex<BTreeMap<u32, usize>> = Mutex::new(BTreeMap::new());

fn for_ever() -> MutexGuard<'static, BTreeMap<u32, usize>> {
    FOR_EVER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A program of this tenant has this slot from now on.
pub(crate) fn begins(slot: usize, tenant: u32) {
    TENANTS[slot].store(tenant, Ordering::Relaxed);
}

/// As [`come`], and `slot` is that of the program they are for, if there is one.
pub(crate) fn come_for(slot: Option<usize>, count: usize) {
    if let Some(slot) = slot {
        OF_PROGRAMS[slot].fetch_add(count as isize, Ordering::Relaxed);
    }
    come(count);
}

pub(crate) fn go_for(slot: Option<usize>, count: usize) {
    if let Some(slot) = slot {
        OF_PROGRAMS[slot].fetch_sub(count as isize, Ordering::Relaxed);
    }
    go(count);
}

/// There now, and `was` before.
pub(crate) fn changes_for(slot: Option<usize>, was: usize, is: usize) {
    if is > was {
        come_for(slot, is - was);
    } else if is < was {
        go_for(slot, was - is);
    }
}

/// The program in this slot made `malloc` open a piece, past the first mark. It never gives that back. Only where no program can be lost: see
/// [`malloc::uncounted`].
pub(crate) fn takes_for_ever(slot: Option<usize>) {
    if let Some(slot) = slot {
        let tenant = TENANTS[slot].load(Ordering::Relaxed);
        *for_ever().entry(tenant).or_default() += FOR_A_PIECE;
    }
}

/// These have been counted already, and go with the program that has this slot now.
pub(crate) fn are_of(slot: usize, count: usize) {
    OF_PROGRAMS[slot].fetch_add(count as isize, Ordering::Relaxed);
}

/// Another program can have its slot from now on. Also as soon as its isolate is gone: else what is no longer there would seem to go soon.
pub(crate) fn has_gone(slot: usize) {
    OF_PROGRAMS[slot].store(0, Ordering::Relaxed);
}

/// If they are so short that a tenant has to go, stops all programs of the one that has the most, with what its programs took for ever. So who does nothing for it keeps its runs,
/// though what there is stays near the mark: most of it can be what `malloc` keeps for ever. Returns whether to look again soon.
pub(crate) fn stop_a_tenant(running: &[Arc<Running>]) -> bool {
    // Else the programs of one tenant would end with another reason than all others, who go with them.
    if addresses::are_used_up() {
        return false;
    }
    let Some(too_many) = addresses::too_many_for_a_tenant(!running.is_empty()) else {
        return false;
    };
    let mut tenants = running.iter().map(|run| run.control.memory.tenant());
    let first = tenants.next();
    // Nobody can go for another one. Another one may come.
    if tenants.all(|tenant| Some(tenant) == first) {
        return true;
    }
    let mut have = heap::mappings_of_programs();
    for (has, others) in have.iter_mut().zip(&OF_PROGRAMS) {
        *has += others.load(Ordering::Relaxed).max(0) as usize;
    }
    let mut programs = Vec::with_capacity(running.len());
    let mut goes = 0;
    for run in running {
        let account = &run.control.memory;
        let has = std::mem::take(&mut have[account.javascript.slot()]);
        if account.is_leaving() || run.control.is_stopped() {
            goes += has;
        } else {
            programs.push((account.tenant(), has));
        }
    }
    // Of programs that have ended, whose isolates are not gone yet.
    goes += have.iter().sum::<usize>();
    let tenant = who_goes(&programs, &for_ever(), goes, too_many);
    for run in running {
        if tenant == Some(run.control.memory.tenant()) {
            run.control.memory.stop_for_all();
        }
    }
    true
}

/// Of these programs the tenant that has the most, with what is there `for_ever` of each, if there are `too_many` also without what `goes` anyway.
///
/// But what goes takes its time, and the others grow meanwhile. So a third of the way to where all have to go, the next tenant does not wait for
/// that any more. Else a few tenants that grow together would get there.
///
/// Not if that is no more than an equal part of what comes between the last two marks: at the first of these a program is refused all that can be
/// refused, so with no more than that in all nobody gets the process to the last one. And nobody if there is only one, for then all others are its
/// own.
fn who_goes(
    programs: &[(u32, usize)],
    for_ever: &BTreeMap<u32, usize>,
    goes: usize,
    too_many: usize,
) -> Option<u32> {
    const SHARED: usize = (addresses::ALL_GO - addresses::NO_MORE_BUFFERS) / PIECE * FOR_A_PIECE;
    const IN_TIME: usize = (addresses::ALL_GO - addresses::A_TENANT_GOES) / PIECE / 3 * FOR_A_PIECE;
    let mut tenants: HashMap<u32, usize> = HashMap::new();
    for (tenant, has) in programs {
        let of_tenant = tenants.entry(*tenant);
        *of_tenant.or_insert_with(|| for_ever.get(tenant).copied().unwrap_or(0)) += has;
    }
    if too_many <= goes.min(IN_TIME) || tenants.len() < 2 {
        return None;
    }
    let part = SHARED / tenants.len();
    let (tenant, most) = tenants.into_iter().max_by_key(|(_, has)| *has)?;
    (most > part).then_some(tenant)
}

/// How many too many the others have, in bytes of `malloc`, or how many more fit, as a negative number.
pub(crate) fn nearer() -> isize {
    let more = COUNT
        .load(Ordering::Relaxed)
        .saturating_sub(ROOM.load(Ordering::Relaxed));
    (more.div_euclid(FOR_A_PIECE as isize)).saturating_mul(PIECE as isize)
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
    so_many_more_fit(0);
}

#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) fn so_many_more_fit(more: isize) {
    ROOM.store(count() + more, Ordering::Relaxed);
}

/// What goes with the program in this slot, but for its heap.
#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) fn of_program(slot: usize) -> isize {
    OF_PROGRAMS[slot].load(Ordering::Relaxed)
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
/// closed ones too, so a step that something began in once counts for all time. What was never open goes with a neighbour when that is closed, so
/// an end can move from where one object began to where the one before it ended. So the last step of each object counts like its first, and no
/// other mapping can end at a place that is not beside one of these.
///
/// V8 writes to steps as soon as it has opened them, and opens what a large object has at once. And it closes all of what it has opened, or the
/// end of it: when an object of several pages was cut short, V8 closes what the object had, and leaves open what is behind that in the last step.
///
/// Many threads open and close steps at the same time. So all that the count of a word depends on is in that word.
pub(crate) struct Shape<const WORDS: usize>([AtomicU64; WORDS]);

/// A word has three bits for each step, one behind the other: from 0 whether a piece that was opened or closed began or ended with it, from [`CUT`] whether it is closed in a part, and from
/// [`WHOLE`] whether all of it is open, and V8 can have small objects there.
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
        if steps.len() > 1 {
            // One large object, and no segment for what is in it. The system has it as one mapping, so within it no other begins. Where one began
            // before it still can.
            self.can_end_at(steps.start);
            self.can_end_at(steps.end - 1);
            self.change(steps, |word, bits| word & !(bits << CUT));
        } else {
            self.change(steps, |word, bit| {
                (word | bit | bit << WHOLE) & !(bit << CUT)
            });
        }
        self.is_cut_at(end);
    }

    /// From `start` to `end` it is about to be closed.
    pub(crate) fn closes(&self, start: usize, end: usize) {
        self.is_cut_at(start);
        self.is_cut_at(end);
        // A large object can be cut short there. V8 never closes the front of one and keeps the rest: its header is there.
        if start.is_multiple_of(heap::PIECE) {
            self.can_end_at(start / heap::PIECE);
        }
        let steps = start.div_ceil(heap::PIECE)..end / heap::PIECE;
        self.change(steps, |word, bits| word & !(bits << CUT | bits << WHOLE));
    }

    /// What this step counts for no more once it is closed.
    pub(crate) fn goes_with(&self, step: usize) -> usize {
        let bits = self.0[step / STEPS].load(Ordering::Relaxed) >> (step % STEPS);
        (2 * (bits >> CUT & 1) + (bits >> WHOLE & 1)) as usize
    }

    /// From now on: before this step, and behind it if that is not so for the next.
    fn can_end_at(&self, step: usize) {
        self.change(step..step + 1, |word, bit| word | bit);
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
/// mapping at the most. For that each step that is open counts for one more. Not those that were opened together, and not one that V8 has closed in
/// a part: there is a single large object. The 8,192 buffers or objects with a C++ half that a segment has room for need more than a step, but for some of `Temporal`, and what V8
/// keeps of those outside counts for far more. Of the smallest functions 2,048 need a little less, see [`SMALLEST_FUNCTION`], and if all heaps
/// were full of them, the rest would be in [`SPARE`].
fn for_steps(word: u64) -> usize {
    ends(word) + (word >> WHOLE & ALL).count_ones() as usize
}

/// At how many places of these steps a mapping can end: before each that something began in, once behind it if nothing began in the next, and around
/// what is closed in a part of one.
fn ends(word: u64) -> usize {
    let (open, cut) = (word & ALL, word >> CUT & ALL);
    (open.count_ones() + (open & !(open >> 1)).count_ones() + 2 * cut.count_ones()) as usize
}

#[cfg(all(test, feature = "ptrcomp"))]
mod tests {
    use super::*;
    use crate::run::tests::{evaluate, is_alone, running, with_webassembly_in};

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

    #[test]
    fn the_tenant_with_the_most_goes_if_that_is_more_than_its_part() {
        let hostile = [(1, 300); 7];
        let who_goes =
            |programs: &[_], goes, too_many| who_goes(programs, &BTreeMap::new(), goes, too_many);
        let with = |other, goes| who_goes(&[&hostile[..], &[other]].concat(), goes, 100);
        // No program of the first has as many as that of the second.
        assert_eq!(with((2, 2_000), 0), Some(1));
        assert_eq!(with((2, 2_200), 0), Some(2));
        assert_eq!(with((2, 2_000), 99), Some(1));
        assert_eq!(with((2, 2_000), 100), None);
        // It does not go in time.
        assert_eq!(who_goes(&hostile, 9_000, 3_072), None);
        let two = [(1, 2_000), (2, 1_000)];
        assert_eq!(who_goes(&two, 9_000, 3_072), None);
        assert_eq!(who_goes(&two, 9_000, 3_073), Some(1));
        // The others are its own.
        assert_eq!(who_goes(&[(1, 9_000), (1, 100)], 0, 100), None);
        // Nobody has much. An equal part is 1,536.
        assert_eq!(who_goes(&[(1, 1_000), (2, 1_536)], 0, 100), None);
    }

    /// Once for a tenant, however many programs it has. The third has none there any more, so nobody would go.
    #[test]
    fn what_a_tenant_took_for_ever_counts_with_what_its_programs_have() {
        let programs = [(1, 100), (1, 100), (2, 2_000)];
        let with = |of_the_first| {
            let for_ever = BTreeMap::from([(1, of_the_first), (3, 9_000)]);
            super::who_goes(&programs, &for_ever, 0, 100)
        };
        assert_eq!(with(1_790), Some(2));
        assert_eq!(with(1_810), Some(1));
    }

    /// Else another tenant could have to go for it, or nobody.
    #[test]
    fn what_goes_with_a_program_counts_for_it() {
        if !is_alone("mappings::tests::what_goes_with_a_program_counts_for_it") {
            return;
        }
        let (running, _hears) = running(1);
        let mut had_slot = usize::MAX;
        with_webassembly_in(&running, |scope, account| {
            let slot = account.javascript.slot();
            let has = || {
                let others = OF_PROGRAMS[slot].load(Ordering::Relaxed);
                heap::mappings_of_programs()[slot] as isize + others
            };
            evaluate(
                scope,
                "const kept = [], module = Uint8Array.of(0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 0x60, 0, 0, 3, 2, 1, 0, 10, 4, 1, 2, 0, 0x0b); 0",
            );
            for (least, make) in [
                (
                    300,
                    "for (let i = 0; i < 100; i++) kept.push(new WebAssembly.Memory({ initial: 1 }))",
                ),
                (
                    200,
                    "for (let i = 0; i < 100; i++) kept.push(new WebAssembly.Module(module))",
                ),
                (
                    200,
                    "for (let i = 0; i < 200_000; i++) kept.push(new Temporal.Duration(1))",
                ),
                // 400,000 functions. Their pages of the heap are fewer than 190.
                (
                    190,
                    "for (let i = 0; i < 100; i++) kept.push((0, eval)(`[${'() => 1,'.repeat(4000)}${i}]`))",
                ),
                (
                    600,
                    "for (let i = 0; i < 300; i++) { kept.push(new Array(20_000).fill(1.1)); kept.at(-1).length = 1 }",
                ),
            ] {
                scope.low_memory_notification();
                let (had, counted) = (has(), count());
                evaluate(scope, &format!("{make}; 0"));
                scope.low_memory_notification();
                let (more, all) = (has() - had, count() - counted);
                assert!(more >= least && more <= all, "{more} of {all}: {make}");
                evaluate(scope, "kept.length = 0; 0");
                for _ in 0..3 {
                    scope.low_memory_notification();
                }
                let left = has() - had;
                assert!(left < least / 4, "{left} of {more} are left: {make}");
            }
            had_slot = slot;
        });
        // Another one can have the slot.
        assert_eq!(of_program(had_slot), 0);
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
        // A large object has no segments. Its first step counts and its last, however many are between them.
        shape.opens(PIECE, 11 * PIECE);
        assert_eq!(counts(), 3 + 3);
        // It is cut short, with one end in its first step and one in its last. Each counts for two: we do not look whether there are more.
        shape.closes(PIECE + 4096, 10 * PIECE + 8192);
        assert_eq!(counts(), 3 + 3 + 2 * 2);
        // It goes, and then the page before it.
        shape.closes(PIECE, 11 * PIECE);
        assert_eq!(counts(), 3 + 3);
        shape.closes(0, PIECE);
        assert_eq!(counts(), 2 + 3);
        // One in the same place counts for nothing more. It can also end between two steps.
        shape.opens(PIECE, 11 * PIECE);
        assert_eq!(counts(), 2 + 3);
        shape.closes(8 * PIECE, 11 * PIECE);
        assert_eq!(counts(), 2 + 3 + 2);
        // Pages where it was. Each can begin a mapping again.
        shape.closes(PIECE, 8 * PIECE);
        shape.opens(5 * PIECE, 6 * PIECE);
        assert_eq!(counts(), 2 + 3 + 2 + 3);
        shape.opens(6 * PIECE, 7 * PIECE);
        assert_eq!(counts(), 2 + 3 + 2 + 3 + 2);
        // An end that V8 has not opened.
        shape.opens(13 * PIECE, 13 * PIECE + 4096);
        assert_eq!(counts(), 2 + 3 + 2 + 3 + 2 + 4);
        // The object grows from there, and has no end inside any more.
        shape.opens(13 * PIECE + 4096, 16 * PIECE);
        assert_eq!(counts(), 2 + 3 + 2 + 3 + 2 + 4);
    }

    /// Real addresses, and what we count for them.
    #[cfg(target_os = "linux")]
    struct Place<const WORDS: usize> {
        start: *mut libc::c_void,
        shape: Shape<WORDS>,
    }

    #[cfg(target_os = "linux")]
    impl<const WORDS: usize> Place<WORDS> {
        const ALL: usize = WORDS * STEPS * heap::PIECE;

        fn new() -> Self {
            let flags = libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE;
            let none = std::ptr::null_mut();
            // SAFETY: new pages at a place that the system chooses, so nobody else's change.
            let start = unsafe { libc::mmap(none, Self::ALL, libc::PROT_NONE, flags, -1, 0) };
            assert_ne!(start, libc::MAP_FAILED);
            let shape = Shape::new();
            Self { start, shape }
        }

        fn becomes(&self, from: usize, to: usize, access: i32) -> *mut u8 {
            assert!(from < to && to <= Self::ALL);
            let start = self.start.wrapping_byte_add(from);
            // SAFETY: a part of our pages, and nobody has a reference into them.
            assert_eq!(unsafe { libc::mprotect(start, to - from, access) }, 0);
            start.cast()
        }

        fn opens(&self, from: usize, to: usize) {
            self.shape.opens(from, to);
            let data = self.becomes(from, to, libc::PROT_READ | libc::PROT_WRITE);
            // SAFETY: open now. V8 writes there at once, too.
            unsafe { data.write(1) };
        }

        fn closes(&self, from: usize, to: usize) {
            self.shape.closes(from, to);
            self.becomes(from, to, libc::PROT_NONE);
        }

        fn counted(&self) -> usize {
            let words = self.shape.0.iter();
            words.map(|word| ends(word.load(Ordering::Relaxed))).sum()
        }

        fn there(&self) -> usize {
            let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
            let inside = self.start.addr() + 1..self.start.addr() + Self::ALL;
            let ours = maps.lines().filter(|line| {
                let from = line.split_once('-').unwrap().0;
                inside.contains(&usize::from_str_radix(from, 16).unwrap())
            });
            ours.count()
        }
    }

    #[cfg(target_os = "linux")]
    impl<const WORDS: usize> Drop for Place<WORDS> {
        fn drop(&mut self) {
            // SAFETY: ours, and nobody has a reference into them.
            assert_eq!(unsafe { libc::munmap(self.start, Self::ALL) }, 0);
        }
    }

    /// A closed neighbour that was never open goes with one side or the other, so an end can be where nothing was opened.
    #[cfg(target_os = "linux")]
    #[test]
    fn ends_beside_what_was_never_open_count_too() {
        for (every, first, then, cut) in [
            (4, 3, 2, 0),
            (3, 2, 1, 0),
            (3, 2, 2, 1),
            (5, 4, 2, 0),
            (5, 4, 4, 2),
            (7, 5, 5, 3),
        ] {
            for is_backwards in [false, true] {
                let place = Place::<10>::new();
                let mut starts: Vec<usize> = (1..10 * STEPS - every).step_by(every).collect();
                for start in &starts {
                    place.opens(start * heap::PIECE, (start + first) * heap::PIECE);
                }
                if is_backwards {
                    starts.reverse();
                }
                for start in &starts {
                    place.closes(start * heap::PIECE, (start + first) * heap::PIECE);
                }
                for start in &starts {
                    let end = start + then;
                    place.opens(start * heap::PIECE, end * heap::PIECE);
                    if cut > 0 {
                        place.closes((end - cut) * heap::PIECE, end * heap::PIECE);
                    }
                }
                let (counted, there) = (place.counted(), place.there());
                assert!(
                    counted >= there,
                    "{counted} for {there}: {first}, {then} and {cut} of {every}, {is_backwards}"
                );
            }
        }
    }

    /// Opens and closes at random as V8 does, and looks how many mappings the system makes of it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_shape_counts_at_least_as_many_ends_as_the_system_has() {
        let (most, nearest) = opens_and_closes(1, 4000, true);
        assert!(most > 50 && nearest < 10, "{most}, {nearest}");
        // Where nothing was before, a large object leaves other traces than where pages were.
        for random in 2..50 {
            let (most, nearest) = opens_and_closes(random, 150, false);
            assert!(most > 10 && nearest < 10, "{random}: {most}, {nearest}");
        }
    }

    /// The most mappings that there were, and by how many more we counted at the least. First each step is used once, if they are `used`.
    #[cfg(target_os = "linux")]
    fn opens_and_closes(mut random: u64, times: usize, used: bool) -> (usize, usize) {
        const WORDS: usize = 3;
        // SAFETY: asks for a number.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let place = Place::<WORDS>::new();
        // To where each step is open.
        let mut open = [0; WORDS * STEPS];
        let mut next = |below: usize| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            (random % below as u64) as usize
        };
        if used {
            // The most that there can be: each second step has an object that was cut short, and the others are closed again.
            for (step, open) in open.iter_mut().enumerate() {
                let start = step * heap::PIECE;
                place.opens(start, start + heap::PIECE);
                *open = (step + 1) % 2 * page;
            }
            for (step, left) in open.iter().enumerate() {
                let start = step * heap::PIECE;
                let had = if *left > 0 { 35 * page } else { heap::PIECE };
                place.closes(start + left, start + had);
            }
            let (counted, all_there) = (place.counted(), place.there());
            assert!(all_there >= 2 * open.len() - 2, "{all_there}");
            assert!(counted >= all_there, "{counted} for {all_there}");
        }
        // What V8 has open: from where, to where, and up to which step others have to keep off.
        let mut pieces: Vec<(usize, usize, usize)> = open
            .iter()
            .enumerate()
            .filter(|(_, left)| **left > 0)
            .map(|(step, left)| (step * heap::PIECE, step * heap::PIECE + left, step + 1))
            .collect();
        let (mut most, mut nearest) = (0, usize::MAX);
        for _ in 0..times {
            let step = next(open.len());
            // Pages, and large objects of up to 12 steps. Where nothing was open yet mostly those.
            let more = if used { next(2) * next(12) } else { next(5) };
            let end = (step + 1 + more).min(open.len());
            let at =
                (pieces.iter()).position(|piece| piece.0 / heap::PIECE < end && step < piece.2);
            match at {
                None => {
                    let (start, to) = (step * heap::PIECE, end * heap::PIECE);
                    place.opens(start, to);
                    pieces.push((start, to, end));
                }
                Some(at) => {
                    let (start, to, last) = pieces[at];
                    let all = last * heap::PIECE;
                    match next(4) {
                        // It is cut short, and what is behind it in the last step stays open or not.
                        0 if to - start > page => {
                            let left = start + (1 + next((to - start) / page - 1)) * page;
                            let behind = next(2) * next(heap::PIECE.min(to - left) / page) * page;
                            place.closes(left, to - behind);
                            pieces[at].1 = left;
                            // Behind that the steps are free, if nothing of the object is open there.
                            if behind == 0 {
                                pieces[at].2 = left.div_ceil(heap::PIECE);
                            }
                        }
                        // It grows where it is.
                        1 if to == all && last < open.len() => {
                            let more = last + 1 + next(3).min(open.len() - last - 1);
                            if pieces
                                .iter()
                                .all(|it| it.2 <= last || it.0 / heap::PIECE >= more)
                            {
                                place.opens(all, more * heap::PIECE);
                                pieces[at] = (start, more * heap::PIECE, more);
                            }
                        }
                        2 => {}
                        _ => {
                            place.closes(start, all);
                            pieces.swap_remove(at);
                        }
                    }
                }
            }
            let (counted, there) = (place.counted(), place.there());
            assert!(counted >= there, "{counted} for {there}");
            most = most.max(there);
            nearest = nearest.min(counted - there);
        }
        (most, nearest)
    }
}
