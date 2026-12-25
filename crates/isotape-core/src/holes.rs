//! Who has made the memory between the blocks that are in use.
//!
//! V8's `malloc` cuts blocks of one size from runs of pages of at most [`RUN`] bytes, and gives a run back only when no block
//! in it is in use. So whoever fills many of them and keeps one block in each makes the process hold far more than any
//! count of blocks says. What that is in all, only the system can say, and it does not say whose it is. This does,
//! nearly: it is only asked when there is too much, to choose who has to go.
//!
//! **A gap belongs to the blocks that keep it.** They are there now, and somebody holds them. When they go, so does the
//! gap, and nobody has to remember who has filled the run once. What a tenant has made, for each size of block, is at most
//!
//! - what its programs that are there have let go: the most they held at once less what they hold now. Whoever frees
//!   and takes the same again all day fills the holes it has, so that does not grow with the work done;
//! - and what those have [left behind](Gap) that are gone, for as long as a block is there that can keep it;
//! - in all a run for each block it still holds. Whoever has let go of all has left nothing.
//!
//! The sizes are added up.
//!
//! **By tenant and not by program**, because one program can fill the pages and another one keep the blocks in them.
//!
//! **Blocks can outlive their program**: V8 keeps some for ever, such as names of languages. They keep their runs too, and
//! nobody can be stopped for that. See [`Gaps::left`].

use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The most that one block can keep: the longest run of pages with more than one block in it. Four "partition pages", which are
/// four pages of the system: `MaxRegularSlotSpanSize` in `partition_alloc/partition_alloc_constants.h`.
const RUN: usize = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    256 * 1024
} else {
    64 * 1024
};

/// Two blocks of more do not fit into a run. One that is alone in it leaves nothing behind.
pub(crate) const LARGEST: usize = RUN / 2;

/// A program that has never held more than this in blocks up to [`LARGEST`] is not looked at when it ends, if nothing is known
/// of its tenant. And a tenant without a program is forgotten if it has left less between its blocks.
const LITTLE: usize = 1024 * 1024;

/// The most gaps that are remembered for a tenant, by who keeps them. Programs that take turns as an honest service lets them
/// make a few. A hostile tenant could make one for each choice of its programs, and each costs memory and time.
const MOST_GAPS: usize = 64;

/// How many sizes `malloc` tells apart up to [`LARGEST`]. See [`class`].
const CLASSES: usize = 72 + 8 * (RUN / (64 * 1024)).ilog2() as usize;

/// Which blocks lie together, by the room they have, see [`malloc::size`](crate::malloc::size): 16 bytes more each up to
/// 256, then four steps for each power of two.
/// `GetIndexForNeutralBuckets` in `partition_alloc/bucket_lookup.h`. If a new V8 does it otherwise, this is less exact
/// and nothing else. `None` if a block of this size is alone.
fn class(size: usize) -> Option<usize> {
    if size > LARGEST {
        return None;
    }
    let last = size.saturating_sub(1);
    let step = (last | 128).ilog2() as usize - 3;
    let class = (step - 4) * 8 + (last >> step);
    Some(if class > 15 { class | 1 } else { class })
}

/// The least size of a block in a class.
fn least(class: usize) -> usize {
    match class {
        0..=15 => class * 16 + 1,
        // Two of the finer classes are one, and it has the number of the second.
        _ => {
            let first = class & !1;
            let step = (first / 8) + 3;
            ((first % 8 + 8) << step) + 1
        }
    }
}

/// A number for each size of block.
type Sizes = [usize; CLASSES];

const NONE: Sizes = [0; CLASSES];

fn read(of: &[AtomicUsize; CLASSES]) -> Sizes {
    std::array::from_fn(|class| of[class].load(Ordering::Relaxed))
}

fn add(to: &mut Sizes, more: &Sizes) {
    to.iter_mut().zip(more).for_each(|(sum, more)| *sum += more);
}

/// What one program holds of each size.
pub(crate) struct Holes {
    held: [AtomicUsize; CLASSES],
    /// The most it has held. Only the thread of the program writes this and the next one.
    most: [AtomicUsize; CLASSES],
    /// All it has ever taken.
    taken: [AtomicUsize; CLASSES],
    before: OnceLock<Box<Before>>,
    number: Keeper,
}

/// How things were when a program began, see [`Gaps::starts`].
#[derive(Default)]
struct Before {
    /// What the others of its tenant had taken.
    taken: Vec<(Keeper, Sizes)>,
    /// Blocks that programs of the tenant had left in V8.
    left: Vec<usize>,
}

/// Who holds blocks: a program, by a number that no other one gets, or [`V8`].
type Keeper = usize;

/// Blocks that are left of programs that are gone. Nobody frees them.
const V8: Keeper = 0;

impl Default for Holes {
    fn default() -> Self {
        static LAST: AtomicUsize = AtomicUsize::new(V8);
        let zeros = || [const { AtomicUsize::new(0) }; CLASSES];
        Self {
            held: zeros(),
            most: zeros(),
            taken: zeros(),
            before: OnceLock::new(),
            number: LAST.fetch_add(1, Ordering::Relaxed) + 1,
        }
    }
}

// The numbers guard no other memory, so relaxed ordering is enough for all of them.
impl Holes {
    /// The program has got a block of `size`, which counts for `bytes`: `malloc` looks only at some of the small ones,
    /// and each stands for others of its size. On the program's own thread.
    pub(crate) fn add(&self, size: usize, bytes: usize) {
        if let Some(class) = class(size) {
            let held = self.held[class].fetch_add(bytes, Ordering::Relaxed) + bytes;
            if held > self.most[class].load(Ordering::Relaxed) {
                self.most[class].store(held, Ordering::Relaxed);
            }
            let taken = self.taken[class].load(Ordering::Relaxed);
            self.taken[class].store(taken.wrapping_add(bytes), Ordering::Relaxed);
        }
    }

    /// One was freed, on any thread.
    pub(crate) fn take_off(&self, size: usize, bytes: usize) {
        if let Some(class) = class(size) {
            self.held[class].fetch_sub(bytes, Ordering::Relaxed);
        }
    }

    /// Bytes it had at once and has not any more, all sizes.
    pub(crate) fn let_go(&self) -> usize {
        self.let_go_by_size().iter().sum()
    }

    fn let_go_by_size(&self) -> Sizes {
        let (most, held) = (read(&self.most), read(&self.held));
        std::array::from_fn(|class| most[class].saturating_sub(held[class]))
    }
}

/// What programs have left behind that are gone, by tenant.
#[derive(Default)]
pub(crate) struct Gaps(HashMap<u32, Tenant>);

#[derive(Default)]
struct Tenant {
    /// At most [`MOST_GAPS`]. Those with the same keepers are one, but for the last, which can get others added.
    gaps: Vec<Gap>,
    /// Bytes in blocks that were there when the isolate of their program was gone. Who frees them later is not known here,
    /// and hardly any is freed.
    left: Option<Box<Sizes>>,
    /// For each program that is there, the most that all together can have held at once since it began, as far as others have
    /// ended since. So much and no more can they have filled: whoever takes a block gets one in a gap, if there is one. It is
    /// the sum of the most of each, and those can have been at other times: then it is too much, and does not grow with time.
    peaks: HashMap<Keeper, Box<Sizes>>,
}

/// What lies free since programs are gone that have filled the runs, because others took blocks there meanwhile. Whoever
/// has taken none while they were there keeps nothing of it. It goes with the last one that can keep it.
struct Gap {
    bytes: Sizes,
    /// With the number of blocks they took meanwhile, by the number of the keeper.
    kept_by: Vec<(Keeper, Sizes)>,
}

impl Gap {
    /// How much of it is kept by those blocks. `held`: how many the keeper has now.
    fn kept(&self, held: impl Fn(Keeper) -> Sizes) -> Kept {
        let mut blocks = NONE;
        let by = self.kept_by.iter().map(|(keeper, taken)| {
            let held = held(*keeper);
            let there: Sizes = std::array::from_fn(|class| taken[class].min(held[class]));
            blocks
                .iter_mut()
                .zip(&there)
                .for_each(|(sum, more)| *sum += more);
            (*keeper, there)
        });
        let by = by.collect();
        let bytes =
            std::array::from_fn(|class| self.bytes[class].min(blocks[class].saturating_mul(RUN)));
        Kept { bytes, blocks, by }
    }
}

struct Kept {
    bytes: Sizes,
    blocks: Sizes,
    by: Vec<(Keeper, Sizes)>,
}

/// How many blocks of its size `bytes` are, at most.
fn blocks(bytes: &Sizes) -> Sizes {
    std::array::from_fn(|class| bytes[class].div_ceil(least(class)))
}

impl Tenant {
    fn left(&self) -> Sizes {
        self.left.as_deref().copied().unwrap_or(NONE)
    }

    /// The gaps that are there, for each size: `programs` are those of this tenant.
    fn all<'a>(&self, programs: impl Iterator<Item = &'a Holes>) -> Sizes {
        let mut all = NONE;
        let mut add = |more: Sizes| {
            all.iter_mut()
                .zip(more)
                .for_each(|(sum, more)| *sum += more)
        };
        let mut held = HashMap::from([(V8, blocks(&self.left()))]);
        for program in programs {
            add(program.let_go_by_size());
            held.insert(program.number, blocks(&read(&program.held)));
        }
        for gap in &self.gaps {
            add(gap
                .kept(|keeper| held.get(&keeper).copied().unwrap_or(NONE))
                .bytes);
        }
        all
    }

    /// `keeper` is gone. Of its blocks `left` are there still.
    fn lets_go(&mut self, keeper: Keeper, left: &Sizes) {
        for gap in &mut self.gaps {
            let Some(at) = gap.kept_by.iter().position(|(other, _)| *other == keeper) else {
                continue;
            };
            let (_, taken) = gap.kept_by.remove(at);
            let left: Sizes = std::array::from_fn(|class| taken[class].min(left[class]));
            if left != NONE {
                gap.is_kept_by(V8, &left);
            }
        }
    }

    /// Forgets what no block keeps any more that is `held` now: those runs have gone back, and a block that is taken later
    /// brings none of them again. Without this the gaps of many programs, one after the other, would add up.
    fn forget_what_is_gone(&mut self, held: &HashMap<Keeper, Sizes>) {
        for gap in std::mem::take(&mut self.gaps) {
            let Kept { bytes, mut by, .. } =
                gap.kept(|keeper| held.get(&keeper).copied().unwrap_or(NONE));
            by.retain(|(_, blocks)| *blocks != NONE);
            self.add(Gap { bytes, kept_by: by });
        }
    }

    fn add(&mut self, new: Gap) {
        // Not worth to remember.
        if new.bytes.iter().sum::<usize>() < RUN {
            return;
        }
        let is_same = |gap: &Gap| {
            let keepers = gap.kept_by.iter().map(|(keeper, _)| keeper);
            keepers.eq(new.kept_by.iter().map(|(keeper, _)| keeper))
        };
        let at = self.gaps.iter().position(is_same);
        // One too many goes to the last one: then it stays until the keepers of both are gone.
        let gap = match at {
            Some(at) => &mut self.gaps[at],
            None if self.gaps.len() < MOST_GAPS => return self.gaps.push(new),
            None => &mut self.gaps[MOST_GAPS - 1],
        };
        gap.bytes
            .iter_mut()
            .zip(new.bytes)
            .for_each(|(sum, more)| *sum += more);
        for (keeper, taken) in new.kept_by {
            gap.is_kept_by(keeper, &taken);
        }
    }
}

impl Gap {
    fn is_kept_by(&mut self, keeper: Keeper, more: &Sizes) {
        match self
            .kept_by
            .binary_search_by_key(&keeper, |(keeper, _)| *keeper)
        {
            Ok(at) => {
                let blocks = &mut self.kept_by[at].1;
                blocks
                    .iter_mut()
                    .zip(more)
                    .for_each(|(sum, more)| *sum = sum.saturating_add(*more));
            }
            Err(at) => self.kept_by.insert(at, (keeper, *more)),
        }
    }
}

impl Gaps {
    /// A program of `tenant` with these `holes` begins, which has taken nothing yet. `others` are those of this tenant that
    /// are there.
    pub(crate) fn starts<'a>(
        &self,
        tenant: u32,
        holes: &Holes,
        others: impl Iterator<Item = &'a Holes>,
    ) {
        let others: Vec<&Holes> = others.collect();
        let known = self.0.get(&tenant);
        // Most are alone, and there is nothing to know.
        if others.is_empty() && known.is_none() {
            return;
        }
        let empty = Tenant::default();
        let known = known.unwrap_or(&empty);
        holes.before.get_or_init(|| {
            Box::new(Before {
                taken: (others.iter())
                    .map(|other| (other.number, read(&other.taken)))
                    .collect(),
                left: known.left().to_vec(),
            })
        });
    }

    /// The isolate of a program of `tenant` with these `holes` is gone. `others` are those of this tenant that are there.
    pub(crate) fn ends<'a>(
        &mut self,
        tenant: u32,
        holes: &Holes,
        others: impl Iterator<Item = &'a Holes>,
    ) {
        let others: Vec<&Holes> = others.collect();
        let (most, left) = (read(&holes.most), read(&holes.held));
        // So that short programs, which most are, cost little here.
        let is_little = most.iter().sum::<usize>() < LITTLE;
        if is_little && !self.0.contains_key(&tenant) {
            return;
        }
        let this = self.0.entry(tenant).or_default();
        this.lets_go(holes.number, &blocks(&left));
        let mut all_left = this.left();
        add(&mut all_left, &left);
        if all_left != NONE {
            this.left = Some(Box::new(all_left));
        }

        let nothing = Before::default();
        let before = holes.before.get().map_or(&nothing, |before| before);
        let was_left = |class: usize| before.left.get(class).copied().unwrap_or(0);
        // What they have filled together, and nobody holds now, lies free. A part of it is known: the rest is new. But no more
        // than this one has had itself: what is missing beyond that has gone back to the system, with the blocks that kept it.
        let mut peak = most;
        for other in &others {
            add(&mut peak, &read(&other.most));
        }
        for other in &others {
            let known = this
                .peaks
                .entry(other.number)
                .or_insert_with(|| Box::new(NONE));
            known
                .iter_mut()
                .zip(&peak)
                .for_each(|(known, peak)| *known = (*known).max(*peak));
        }
        if let Some(before) = this.peaks.remove(&holes.number) {
            peak.iter_mut()
                .zip(*before)
                .for_each(|(peak, before)| *peak = (*peak).max(before));
        }
        let mut there = this.all(others.iter().copied());
        add(&mut there, &left);
        for other in &others {
            add(&mut there, &read(&other.held));
        }
        let bytes = std::array::from_fn(|class| {
            let its_own = most[class].saturating_sub(left[class]);
            peak[class].saturating_sub(there[class]).min(its_own)
        });
        let mut gap = Gap {
            bytes,
            kept_by: Vec::new(),
        };
        for other in &others {
            let known = before
                .taken
                .iter()
                .find(|(keeper, _)| *keeper == other.number);
            let known = known.map_or(NONE, |(_, taken)| *taken);
            let taken = read(&other.taken);
            let meanwhile = std::array::from_fn(|class| taken[class].wrapping_sub(known[class]));
            if meanwhile != NONE {
                gap.is_kept_by(other.number, &blocks(&meanwhile));
            }
        }
        let meanwhile = std::array::from_fn(|class| all_left[class] - was_left(class));
        if meanwhile != NONE {
            gap.is_kept_by(V8, &blocks(&meanwhile));
        }
        this.gaps.push(gap);
        let held = others
            .iter()
            .map(|other| (other.number, blocks(&read(&other.held))));
        this.forget_what_is_gone(&held.chain([(V8, blocks(&all_left))]).collect());
        if others.is_empty() && this.all([].into_iter()).iter().sum::<usize>() < LITTLE {
            self.0.remove(&tenant);
        }
    }

    /// About how many bytes lie between blocks that programs have left which are gone, and the tenant with the most of it.
    /// At most: that a block was taken while another program was there does not say that it lies among those of that one.
    /// Tenants that have filled the same holes one after the other count for them twice.
    pub(crate) fn left(&self) -> Option<Left> {
        let made = self.0.iter().map(|(tenant, it)| {
            let left = blocks(&it.left());
            let kept = |gap: &Gap| gap.kept(|keeper| if keeper == V8 { left } else { NONE });
            let bytes = it
                .gaps
                .iter()
                .flat_map(|gap| kept(gap).bytes)
                .sum::<usize>();
            (bytes, *tenant)
        });
        let made: Vec<(usize, u32)> = made.collect();
        let bytes = made.iter().map(|(bytes, _)| bytes).sum();
        let (most, tenant) = made.into_iter().max().filter(|(most, _)| *most > 0)?;
        Some(Left {
            bytes,
            tenant,
            most,
        })
    }

    /// For each tenant of `programs`, how much it has let go that can still be there.
    pub(crate) fn let_go(&self, programs: &[(u32, &Holes)]) -> HashMap<u32, usize> {
        let tenants = by_tenant(programs).into_iter();
        let sum = |tenant, its: Vec<&Holes>| -> usize {
            match self.0.get(&tenant) {
                Some(known) => known.all(its.into_iter()).iter().sum(),
                None => its.into_iter().map(Holes::let_go).sum(),
            }
        };
        tenants
            .map(|(tenant, its)| (tenant, sum(tenant, its)))
            .collect()
    }

    /// For each of `programs`, given with its tenant, what its tenant has made and how much of that this one keeps.
    pub(crate) fn made(&self, programs: &[(u32, &Holes)]) -> Vec<Made> {
        let mut made = HashMap::new();
        let empty = Tenant::default();
        for (tenant, its) in by_tenant(programs) {
            self.0.get(&tenant).unwrap_or(&empty).made(&its, &mut made);
        }
        programs
            .iter()
            .map(|(_, holes)| made[&holes.number])
            .collect()
    }
}

fn by_tenant<'a>(programs: &[(u32, &'a Holes)]) -> HashMap<u32, Vec<&'a Holes>> {
    let mut tenants: HashMap<u32, Vec<&Holes>> = HashMap::new();
    for (tenant, program) in programs {
        tenants.entry(*tenant).or_default().push(program);
    }
    tenants
}

impl Tenant {
    /// Adds to `made` what each of `programs` keeps, which are all of this tenant.
    fn made(&self, programs: &[&Holes], made: &mut HashMap<Keeper, Made>) {
        let held = programs
            .iter()
            .map(|it| (it.number, blocks(&read(&it.held))));
        let held: HashMap<Keeper, Sizes> = held.chain([(V8, blocks(&self.left()))]).collect();
        let gaps = self.gaps.iter();
        let gaps = gaps.map(|gap| gap.kept(|keeper| held.get(&keeper).copied().unwrap_or(NONE)));
        let gaps: Vec<Kept> = gaps.collect();
        let let_go: Vec<Sizes> = programs.iter().map(|it| it.let_go_by_size()).collect();

        let mut by_keeper: HashMap<Keeper, usize> = HashMap::new();
        for class in 0..CLASSES {
            let blocks: usize = held.values().map(|blocks| blocks[class]).sum();
            let runs = blocks.saturating_mul(RUN);
            // What is free of those that are there can be between any of their blocks.
            let of_live = let_go.iter().map(|it| it[class]).sum::<usize>().min(runs);
            let all = of_live + gaps.iter().map(|gap| gap.bytes[class]).sum::<usize>();
            let part =
                |of: usize, mine: usize, all: usize| of as f64 * mine as f64 / all.max(1) as f64;
            for (keeper, mine) in &held {
                let mut keeps = part(of_live, mine[class], blocks);
                for gap in &gaps {
                    let mine = gap.by.iter().find(|(other, _)| other == keeper);
                    keeps += part(
                        gap.bytes[class],
                        mine.map_or(0, |(_, mine)| mine[class]),
                        gap.blocks[class],
                    );
                }
                // A block keeps one run, whatever the reasons.
                *by_keeper.entry(*keeper).or_default() +=
                    part(all.min(runs), keeps as usize, all) as usize;
            }
        }
        let by_tenant = by_keeper.values().sum();
        for program in programs {
            let by_program = by_keeper[&program.number];
            made.insert(
                program.number,
                Made {
                    by_tenant,
                    by_program,
                },
            );
        }
    }
}

/// See [`Gaps::left`].
pub(crate) struct Left {
    pub(crate) bytes: usize,
    pub(crate) tenant: u32,
    /// Of this tenant.
    pub(crate) most: usize,
}

/// Bytes between blocks in use, about.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Made {
    pub(crate) by_tenant: usize,
    pub(crate) by_program: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: usize = 1024 * 1024;

    impl Holes {
        /// Bytes in all sizes together.
        pub(crate) fn held(&self) -> usize {
            let sizes = self.held.iter();
            sizes.map(|held| held.load(Ordering::Relaxed)).sum()
        }

        /// Takes blocks of `size`, `bytes` in all.
        fn fill(&self, size: usize, bytes: usize) {
            for _ in 0..bytes / size {
                self.add(size, size);
            }
        }

        fn keep(&self, size: usize, blocks: usize) {
            let class = class(size).unwrap();
            while self.held[class].load(Ordering::Relaxed) > blocks * size {
                self.take_off(size, size);
            }
        }
    }

    fn made(gaps: &Gaps, programs: &[(u32, &Holes)]) -> Vec<(usize, usize)> {
        let made = gaps.made(programs);
        made.iter()
            .map(|it| (it.by_tenant / MIB, it.by_program / MIB))
            .collect()
    }

    #[test]
    fn sizes_that_lie_together_have_one_number() {
        let mut last = 0;
        for size in 1..=LARGEST {
            let class = class(size).unwrap();
            assert!(class < CLASSES);
            assert!(class >= last, "{size}");
            if class != last || size == 1 {
                assert_eq!(least(class), size, "{class}");
            }
            last = class;
        }
        assert_eq!(
            [class(16), class(17), class(256)],
            [Some(0), Some(1), Some(15)]
        );
        assert_eq!(class(5 * 1024), class(4 * 1024 + 1));
        assert_ne!(class(5 * 1024), class(5 * 1024 + 1));
        assert_eq!(class(LARGEST + 1), None);
    }

    /// Against the `malloc` that we have: blocks for which it has the same place have one number. It shows no places, only the
    /// room in them, and that is a little less from `calloc` than from `malloc`. So one place follows after the other as the
    /// room grows, in both.
    #[cfg(feature = "ptrcomp")]
    #[test]
    fn blocks_that_get_the_same_place_have_one_number() {
        fn from_malloc(size: usize) -> *mut std::ffi::c_void {
            // SAFETY: takes any size.
            unsafe { libc::malloc(size) }
        }
        fn from_calloc(size: usize) -> *mut std::ffi::c_void {
            // SAFETY: as above.
            unsafe { libc::calloc(size, 1) }
        }
        fn rooms(get: fn(usize) -> *mut std::ffi::c_void) -> Vec<usize> {
            let mut rooms = Vec::new();
            for asked in 1..LARGEST {
                let block = get(asked);
                rooms.push(crate::malloc::size(block));
                // SAFETY: it has just come from there.
                unsafe { libc::free(block) };
            }
            rooms.dedup();
            // Those with more lie alone, and have no number.
            rooms.retain(|room| *room <= LARGEST);
            rooms
        }
        assert!(crate::malloc::install());
        let [malloc, calloc] = [rooms(from_malloc), rooms(from_calloc)];
        println!("{malloc:?}\n{calloc:?}");
        for room in calloc {
            // The least that has room for as much is the same place.
            let same = malloc.iter().find(|other| **other >= room).unwrap();
            assert!(same - room <= 8, "{same} {room}");
            assert_eq!(class(*same), class(room), "{same} {room}");
        }
    }

    /// The program of <https://github.com/rifty-labs/isotape/issues/57> beside ones that do much more.
    #[test]
    fn whoever_keeps_holes_goes_before_whoever_works_much() {
        let hostile = Holes::default();
        for size in [500, 1000, 2000, 4000, 8000] {
            hostile.fill(size, 100 * MIB);
            hostile.keep(size, 100 * MIB / RUN);
        }
        let busy = Holes::default();
        for _ in 0..50 {
            for size in [500, 1000, 2000, 4000, 8000] {
                busy.fill(size, 20 * MIB);
                busy.keep(size, 10 * MIB / size);
            }
        }
        // Has filled and dropped more than the other one keeps from everybody, and holds one block of it.
        let done = Holes::default();
        done.fill(700, 700 * MIB);
        done.keep(700, 1);
        let made = made(&Gaps::default(), &[(1, &hostile), (2, &busy), (3, &done)]);
        assert!(made[0].0 > 450, "{made:?}");
        assert!(made[1].0 <= 100, "{made:?}");
        assert_eq!(made[2].0, 0);
    }

    #[test]
    fn a_tenant_cannot_share_the_work_among_its_programs() {
        let fills = Holes::default();
        fills.fill(1000, 200 * MIB);
        let keeps = Holes::default();
        keeps.fill(1000, 200 * MIB / RUN * 1000);
        fills.keep(1000, 0);
        let honest = Holes::default();
        honest.fill(1000, 30 * MIB);
        honest.keep(1000, 1000);
        let programs = [(1, &fills), (1, &keeps), (2, &honest)];
        let made = made(&Gaps::default(), &programs);
        assert!(made[0].0 > 190 && made[1].0 > 190, "{made:?}");
        // Only the one that keeps them can give them back.
        assert_eq!(made[0].1, 0);
        assert!(made[1].1 > 190, "{made:?}");
        assert!(made[2].0 < 30, "{made:?}");
    }

    #[test]
    fn what_ended_programs_have_filled_stays_with_the_tenant_whose_blocks_keep_it() {
        let mut gaps = Gaps::default();
        let keeps = Holes::default();
        for size in [500, 1000, 2000] {
            // Each takes little, and there are many.
            for _ in 0..10 {
                let short = Holes::default();
                short.fill(size, 100 * MIB);
                keeps.fill(size, 100 * MIB / RUN / 10 * size);
                // The isolate takes its buffers along.
                short.keep(size, 0);
                gaps.ends(1, &short, [&keeps].into_iter());
            }
        }
        let made_by = |gaps: &Gaps| made(gaps, &[(1, &keeps)])[0].0;
        assert!(made_by(&gaps) > 250, "{}", made_by(&gaps));
        // With the last one all of it is gone, and nothing is held against the next.
        for size in [500, 1000, 2000] {
            keeps.keep(size, 0);
        }
        gaps.ends(1, &keeps, [].into_iter());
        assert!(gaps.0.is_empty());
    }

    /// Dense ones that stay, and waves of others, each of another size. The runs of those have gone back.
    #[test]
    fn a_tenant_has_not_made_what_its_ended_programs_have_given_back() {
        const WAVES: [usize; 6] = [700, 850, 1000, 1200, 1500, 1750];
        let mut gaps = Gaps::default();
        let stays = [(); 4].map(|()| Holes::default());
        for (at, one) in stays.iter().enumerate() {
            gaps.starts(1, one, stays[..at].iter());
        }
        for size in WAVES {
            stays.iter().for_each(|one| one.fill(size, 10 * MIB));
        }
        let of_1 = stays.each_ref().map(|one| (1, one));
        for size in WAVES {
            let wave = [(); 4].map(|()| Holes::default());
            for (at, one) in wave.iter().enumerate() {
                gaps.starts(1, one, stays.iter().chain(&wave[..at]));
                one.fill(size, 115 * MIB);
            }
            for (at, one) in wave.iter().enumerate() {
                one.keep(size, 0);
                gaps.ends(1, one, stays.iter().chain(&wave[at + 1..]));
            }
        }
        assert_eq!(made(&gaps, &of_1)[0].0, 0);
        assert_eq!(gaps.let_go(&of_1)[&1], 0);
        assert!(gaps.left().is_none());
    }

    /// Eight at a time that hold on to all they take, and when one goes the next one comes and fills its gaps.
    #[test]
    fn programs_that_take_turns_have_no_more_gaps_than_one_leaves() {
        let mut gaps = Gaps::default();
        let mut there: Vec<Holes> = Vec::new();
        for _ in 0..40 {
            let next = Holes::default();
            gaps.starts(1, &next, there.iter());
            there.push(next);
            // Each takes while the others do.
            for one in there.iter().rev().take(4) {
                for size in [500, 1000, 2000] {
                    one.fill(size, 5 * MIB);
                }
            }
            if there.len() == 8 {
                let first = there.remove(0);
                for size in [500, 1000, 2000] {
                    first.keep(size, 0);
                }
                gaps.ends(1, &first, there.iter());
            }
            let programs: Vec<(u32, &Holes)> = there.iter().map(|one| (1, one)).collect();
            let made = made(&gaps, &programs)[0].0;
            assert!(made <= 60, "{made}");
        }
    }

    /// Eight programs stay, and each that comes and goes beside them has its blocks between those of another choice of them.
    #[test]
    fn a_tenant_cannot_have_any_number_of_gaps_remembered() {
        let mut gaps = Gaps::default();
        let stay = [(); 8].map(|()| Holes::default());
        let mut made_before = 0;
        for choice in 1..256 {
            let short = Holes::default();
            gaps.starts(1, &short, stay.iter());
            short.fill(1000, (8 + choice) * 2 * RUN);
            for (at, one) in stay.iter().enumerate() {
                if choice & (1 << at) != 0 {
                    one.fill(1000, 2 * 1000);
                }
            }
            short.keep(1000, 0);
            gaps.ends(1, &short, stay.iter());
            let programs = stay.each_ref().map(|one| (1, one));
            let made = made(&gaps, &programs)[0].0;
            assert!(
                made >= made_before,
                "{made} after {made_before}: some is forgotten"
            );
            made_before = made;
        }
        assert_eq!(gaps.0[&1].gaps.len(), MOST_GAPS);
        assert!(made_before >= 255 * 2 * RUN / MIB, "{made_before}");
        for (at, one) in stay.iter().enumerate() {
            one.keep(1000, 0);
            gaps.ends(1, one, stay[at + 1..].iter());
        }
        assert!(gaps.0.is_empty(), "all are gone, and so is what they kept");
    }

    /// Two were there at once and are gone one after the other: the gaps of both are there.
    #[test]
    fn what_was_held_at_once_can_lie_free_at_once() {
        let mut gaps = Gaps::default();
        let [one, two, keeps] = [(); 3].map(|()| Holes::default());
        gaps.starts(1, &one, [].into_iter());
        gaps.starts(1, &two, [&one].into_iter());
        gaps.starts(1, &keeps, [&one, &two].into_iter());
        one.fill(1000, 100 * MIB);
        two.fill(1000, 100 * MIB);
        keeps.fill(1000, 200 * MIB / RUN * 1000);
        one.keep(1000, 0);
        gaps.ends(1, &one, [&two, &keeps].into_iter());
        two.keep(1000, 0);
        gaps.ends(1, &two, [&keeps].into_iter());
        let made = made(&gaps, &[(1, &keeps)])[0].0;
        assert!((190..=205).contains(&made), "{made}");
    }

    /// Each fills, one of the others takes a block in each run meanwhile, and then the first is gone. What lies between
    /// belongs to that one, and goes with it.
    #[test]
    fn what_an_ended_program_leaves_belongs_to_whoever_took_blocks_meanwhile() {
        let mut gaps = Gaps::default();
        let [dense, keeps, next] = [(); 3].map(|()| Holes::default());
        dense.fill(1000, 60 * MIB);
        gaps.starts(1, &keeps, [&dense].into_iter());
        for size in [1000, 2000] {
            // The second one fills the gaps of the first.
            for _ in 0..2 {
                let fills = Holes::default();
                gaps.starts(1, &fills, [&dense, &keeps].into_iter());
                fills.fill(size, 100 * MIB);
                keeps.fill(size, 100 * MIB / RUN * size);
                fills.keep(size, 0);
                gaps.ends(1, &fills, [&dense, &keeps].into_iter());
            }
        }
        // It began later.
        gaps.starts(1, &next, [&dense, &keeps].into_iter());
        next.fill(1000, 10 * MIB);
        let made = made(&gaps, &[(1, &dense), (1, &keeps), (1, &next)]);
        assert!((190..=210).contains(&made[0].0), "{made:?}");
        assert!(made[1].1 > 180, "{made:?}");
        assert!(made[0].1 < 10 && made[2].1 < 10, "{made:?}");
        for size in [1000, 2000] {
            keeps.keep(size, 0);
        }
        gaps.ends(1, &keeps, [&dense, &next].into_iter());
        assert!(
            self::made(&gaps, &[(1, &dense), (1, &next)])[0].0 < 10,
            "{made:?}"
        );
    }

    /// The one that takes a block in each run has ended before the one that fills them, or right after another began.
    #[test]
    fn a_keeper_that_goes_takes_no_gap_of_others_along() {
        let mut gaps = Gaps::default();
        let [fills, keeps, first] = [(); 3].map(|()| Holes::default());
        gaps.starts(1, &first, [].into_iter());
        first.fill(1000, 100 * MIB);
        first.keep(1000, 100 * MIB / RUN);
        gaps.starts(1, &keeps, [&first].into_iter());
        // It finds the gaps of the first one, and they are gone before it fills them.
        gaps.starts(1, &fills, [&first, &keeps].into_iter());
        first.keep(1000, 0);
        gaps.ends(1, &first, [&fills, &keeps].into_iter());
        fills.fill(1000, 100 * MIB);
        keeps.fill(1000, 100 * MIB / RUN * 1000);
        fills.keep(1000, 0);
        gaps.ends(1, &fills, [&keeps].into_iter());
        let made = made(&gaps, &[(1, &keeps)]);
        assert!(made[0].0 > 90, "{made:?}");
    }

    /// A long program beside short ones, one after the other. The pages of each have gone back when the next one fills its own,
    /// but for the few that the long one has blocks in. So the sum must not grow, also when it takes many blocks in the end.
    #[test]
    fn waves_whose_pages_have_gone_back_do_not_add_up() {
        // How many blocks it takes in each wave, and how many it keeps of all.
        for (takes, keeps) in [(2, 40), (16_000, 0)] {
            let mut gaps = Gaps::default();
            let long = Holes::default();
            gaps.starts(1, &long, [].into_iter());
            for wave in 1..=20 {
                let short = Holes::default();
                gaps.starts(1, &short, [&long].into_iter());
                short.fill(1000, 60 * MIB);
                long.fill(1000, takes * 1000);
                long.keep(1000, keeps.min(wave * takes));
                short.keep(1000, 0);
                gaps.ends(1, &short, [&long].into_iter());
            }
            let last = Holes::default();
            gaps.starts(1, &last, [&long].into_iter());
            last.fill(1000, 60 * MIB);
            long.fill(1000, 16 * MIB);
            last.keep(1000, 0);
            gaps.ends(1, &last, [&long].into_iter());
            let made = made(&gaps, &[(1, &long)])[0].0;
            // What the last one has filled, and what the long one had let go.
            assert!((55..=80).contains(&made), "{made}");
        }
    }

    /// Each block that goes can take a run along, and one that is taken later brings none back.
    #[test]
    fn a_keeper_that_frees_blocks_keeps_less() {
        let mut gaps = Gaps::default();
        let [fills, keeps, other] = [(); 3].map(|()| Holes::default());
        gaps.starts(1, &keeps, [].into_iter());
        gaps.starts(1, &fills, [&keeps].into_iter());
        fills.fill(1000, 100 * MIB);
        keeps.fill(1000, 100 * MIB / RUN * 1000);
        fills.keep(1000, 0);
        gaps.ends(1, &fills, [&keeps].into_iter());
        let made_now = |gaps: &Gaps| made(gaps, &[(1, &keeps)])[0].0;
        assert!((95..=102).contains(&made_now(&gaps)), "{}", made_now(&gaps));
        keeps.keep(1000, 25 * MIB / RUN);
        assert!((24..=27).contains(&made_now(&gaps)), "{}", made_now(&gaps));
        gaps.starts(1, &other, [&keeps].into_iter());
        other.fill(2000, 2 * MIB);
        other.keep(2000, 0);
        gaps.ends(1, &other, [&keeps].into_iter());
        keeps.fill(1000, 75 * MIB / RUN * 1000);
        assert!((24..=27).contains(&made_now(&gaps)), "{}", made_now(&gaps));
    }

    /// V8 keeps the blocks of a keeper that has ended, and with them the gaps of the one that had filled the runs.
    #[test]
    fn what_a_keeper_leaves_in_v8_keeps_the_gaps_too() {
        let mut gaps = Gaps::default();
        let [fills, keeps, next] = [(); 3].map(|()| Holes::default());
        gaps.starts(1, &keeps, [].into_iter());
        gaps.starts(1, &fills, [&keeps].into_iter());
        fills.fill(1000, 100 * MIB);
        keeps.fill(1000, 100 * MIB / RUN * 1000);
        fills.keep(1000, 0);
        gaps.ends(1, &fills, [&keeps].into_iter());
        assert!(gaps.left().is_none());
        gaps.starts(1, &next, [&keeps].into_iter());
        gaps.ends(1, &keeps, [&next].into_iter());
        let left = gaps.left().unwrap().bytes / MIB;
        assert!((95..=102).contains(&left), "{left}");
        // And they are known, so they are nothing new when another one goes.
        next.fill(1000, 50 * MIB);
        next.keep(1000, 0);
        gaps.ends(1, &next, [].into_iter());
        let left = gaps.left().unwrap().bytes / MIB;
        assert!((95..=102).contains(&left), "{left}");
    }

    /// One holds much all the time. The others are small, and V8 keeps blocks of each.
    #[test]
    fn what_is_left_is_no_more_than_the_ended_programs_had() {
        let mut gaps = Gaps::default();
        let long = Holes::default();
        gaps.starts(1, &long, [].into_iter());
        long.fill(1000, 200 * MIB);
        for _ in 0..16 {
            let short = Holes::default();
            gaps.starts(1, &short, [&long].into_iter());
            short.fill(1000, 2 * MIB);
            short.keep(1000, 200);
            gaps.ends(1, &short, [&long].into_iter());
        }
        let left = gaps.left().unwrap().bytes / MIB;
        assert!((1..=4).contains(&left), "{left}");
    }

    /// Blocks that were left before a program began keep none of its gaps: it was not there when they were taken.
    #[test]
    fn what_was_left_before_keeps_nothing_of_a_later_program() {
        let mut gaps = Gaps::default();
        let [leaves, later] = [(); 2].map(|()| Holes::default());
        leaves.fill(1000, 3 * MIB);
        // And gaps of another size, or nothing of the tenant is remembered.
        leaves.fill(2000, 10 * MIB);
        leaves.keep(2000, 100);
        gaps.ends(1, &leaves, [].into_iter());
        let before = gaps.left().unwrap().bytes;
        gaps.starts(1, &later, [].into_iter());
        later.fill(1000, 100 * MIB);
        later.keep(1000, 0);
        gaps.ends(1, &later, [].into_iter());
        assert_eq!(gaps.left().unwrap().bytes, before);
    }

    /// V8 keeps some blocks for ever. Those keep the holes of a program that is gone, and it stays known whose they are.
    #[test]
    fn what_blocks_keep_that_nobody_frees_stays_known_when_the_last_program_is_gone() {
        let mut gaps = Gaps::default();
        assert!(gaps.left().is_none());
        for size in [500, 1000, 2000] {
            let program = Holes::default();
            program.fill(size, 100 * MIB);
            program.keep(size, 100 * MIB / RUN);
            gaps.ends(1, &program, [].into_iter());
        }
        // This one leaves a few.
        let honest = Holes::default();
        honest.fill(500, 100 * MIB);
        honest.keep(500, 50 * MIB / RUN);
        gaps.ends(2, &honest, [].into_iter());
        let left = gaps.left().unwrap();
        assert!((280..=300).contains(&(left.most / MIB)), "{}", left.most);
        assert!(
            (45..=60).contains(&((left.bytes - left.most) / MIB)),
            "{}",
            left.bytes
        );
        assert_eq!(left.tenant, 1);
        // It counts for the next program of the tenant, and what went back does not.
        let next = Holes::default();
        next.fill(500, MIB);
        assert!((280..=300).contains(&made(&gaps, &[(1, &next)])[0].0));
        let let_go = gaps.let_go(&[(2, &next)])[&2] / MIB;
        assert!((45..=60).contains(&let_go), "{let_go}");
    }
}
