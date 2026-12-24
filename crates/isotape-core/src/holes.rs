//! Who has made the memory between the blocks that are in use.
//!
//! V8's `malloc` cuts blocks of one size from runs of pages of at most [`RUN`] bytes, and gives a run back only when no block
//! in it is in use. So whoever fills many of them and keeps one block in each makes the process hold far more than any
//! count of blocks says. What that is in all, only the system can say, and it does not say whose it is. This does,
//! nearly: it is only asked when there is too much, to choose who has to go.
//!
//! **What a tenant has made**, for each size of block, is at most
//!
//! - what its programs have let go: the most they held at once less what they hold now. Whoever frees and takes the
//!   same again all day fills the holes it has, so that does not grow with the work done;
//! - a run for each block they still hold. Whoever has let go of all has left nothing.
//!
//! The smaller of the two counts, and the sizes are added up.
//!
//! **By tenant and not by program**, because one program can fill the pages and another one keep the blocks in them.
//! The first may even have ended by then, so what each program held stays known as long as its tenant has others.
//!
//! **When a tenant has no program any more**, blocks of it can still be there: V8 keeps some for ever, such as names of
//! languages. They keep their runs, and nobody can be stopped for that. So it is known too, see [`Past::left`].

use std::collections::HashMap;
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

/// A program that has never held more than this in blocks up to [`LARGEST`] is forgotten when it ends.
const LITTLE: usize = 1024 * 1024;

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

/// What one program holds of each size.
pub(crate) struct Holes {
    held: [AtomicUsize; CLASSES],
    /// The most it has held. Only the thread of the program writes it.
    most: [AtomicUsize; CLASSES],
}

impl Default for Holes {
    fn default() -> Self {
        Self {
            held: [const { AtomicUsize::new(0) }; CLASSES],
            most: [const { AtomicUsize::new(0) }; CLASSES],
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
        let sizes = self.most.iter().zip(&self.held);
        sizes
            .map(|(most, held)| {
                let held = held.load(Ordering::Relaxed);
                most.load(Ordering::Relaxed).saturating_sub(held)
            })
            .sum()
    }
}

/// What is known of programs whose isolates are gone, by tenant.
#[derive(Default)]
pub(crate) struct Past(HashMap<u32, Gone>);

/// All programs of a tenant that are gone, for each size.
struct Gone {
    /// The most that the tenant held at once, with programs that were still there.
    most: [usize; CLASSES],
    /// Blocks that were there when the isolate was gone. Who frees them later is not known here, and hardly any is freed.
    left: [usize; CLASSES],
}

impl Past {
    /// The isolate of a program of `tenant` with these `holes` is gone. `others` are those of this tenant that are there.
    pub(crate) fn end<'a>(
        &mut self,
        tenant: u32,
        holes: &Holes,
        others: impl Iterator<Item = &'a Holes>,
    ) {
        let read = |of: &[AtomicUsize; CLASSES]| -> [usize; CLASSES] {
            std::array::from_fn(|class| of[class].load(Ordering::Relaxed))
        };
        let mut together = read(&holes.most);
        // So that short programs, which most are, cost little here.
        if !self.0.contains_key(&tenant) && together.iter().sum::<usize>() < LITTLE {
            return;
        }
        let gone = self.0.entry(tenant).or_insert(Gone {
            most: [0; CLASSES],
            left: [0; CLASSES],
        });
        let mut is_last = true;
        for program in others {
            is_last = false;
            for (sum, most) in together.iter_mut().zip(&program.most) {
                *sum += most.load(Ordering::Relaxed);
            }
        }
        for (class, held) in read(&holes.held).into_iter().enumerate() {
            // Not added up: the next program of the same kind fills the holes of the last one. But not the blocks that are left.
            gone.most[class] = gone.most[class].max(gone.left[class] + together[class]);
            gone.left[class] += held;
        }
        if is_last {
            // Runs without a block that is left have gone back.
            let mut made = 0;
            for (class, size) in gone.sizes().enumerate() {
                let kept = size.made(class);
                gone.most[class] = size.held + kept;
                made += kept;
            }
            if made < LITTLE {
                self.0.remove(&tenant);
            }
        }
    }

    /// About how many bytes lie between blocks that programs have left which are gone, and the tenant with the most of it.
    /// Tenants that have filled the same holes one after the other count for them twice.
    pub(crate) fn left(&self) -> Option<Left> {
        let made = self.0.iter().map(|(tenant, gone)| {
            let sizes = gone.sizes().enumerate();
            (sizes.map(|(class, size)| size.made(class)).sum(), *tenant)
        });
        let made: Vec<(usize, u32)> = made.collect();
        let bytes = made.iter().map(|(bytes, _)| bytes).sum();
        let (most, tenant) = made.into_iter().max()?;
        Some(Left {
            bytes,
            tenant,
            most,
        })
    }

    /// For each tenant of `programs`, how much it has let go that it held at once.
    pub(crate) fn let_go(&self, programs: &[(u32, &Holes)]) -> HashMap<u32, usize> {
        let tenants = self.sizes(programs).into_iter();
        let sum = |sizes: [Size; CLASSES]| sizes.iter().map(|size| size.let_go()).sum();
        tenants
            .map(|(tenant, sizes)| (tenant, sum(sizes)))
            .collect()
    }

    fn sizes(&self, programs: &[(u32, &Holes)]) -> HashMap<u32, [Size; CLASSES]> {
        let mut tenants: HashMap<u32, [Size; CLASSES]> = HashMap::new();
        for (tenant, program) in programs {
            let sizes = tenants.entry(*tenant).or_insert([Size::default(); CLASSES]);
            for (class, size) in sizes.iter_mut().enumerate() {
                size.held += program.held[class].load(Ordering::Relaxed);
                size.most += program.most[class].load(Ordering::Relaxed);
            }
        }
        for (tenant, sizes) in &mut tenants {
            if let Some(gone) = self.0.get(tenant) {
                for (size, gone) in sizes.iter_mut().zip(gone.sizes()) {
                    size.most = gone.most.max(gone.held + size.most);
                    size.held += gone.held;
                }
            }
        }
        tenants
    }

    /// For each of `programs`, given with its tenant, what its tenant has made and how much of that this one keeps.
    pub(crate) fn made(&self, programs: &[(u32, &Holes)]) -> Vec<Made> {
        let tenants = self.sizes(programs);
        let made = |(tenant, program): &(u32, &Holes)| {
            let mut made = Made::default();
            for (class, size) in tenants[tenant].iter().enumerate() {
                let all = size.made(class);
                made.by_tenant += all;
                let held = program.held[class].load(Ordering::Relaxed);
                // Blocks may have come and gone since the sum.
                made.by_program +=
                    (all as u128 * held.min(size.held) as u128 / size.held.max(1) as u128) as usize;
            }
            made
        };
        programs.iter().map(made).collect()
    }
}

impl Gone {
    fn sizes(&self) -> impl Iterator<Item = Size> + use<> {
        let sizes: [Size; CLASSES] = std::array::from_fn(|class| Size {
            held: self.left[class],
            most: self.most[class],
        });
        sizes.into_iter()
    }
}

/// See [`Past::left`].
pub(crate) struct Left {
    pub(crate) bytes: usize,
    pub(crate) tenant: u32,
    /// Of this tenant.
    pub(crate) most: usize,
}

/// Bytes between blocks in use, about.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Made {
    /// First, so that the tenant decides and then the program.
    pub(crate) by_tenant: usize,
    pub(crate) by_program: usize,
}

/// One size, all programs of a tenant together.
#[derive(Clone, Copy, Default)]
struct Size {
    held: usize,
    most: usize,
}

impl Size {
    fn let_go(self) -> usize {
        self.most.saturating_sub(self.held)
    }

    fn made(self, class: usize) -> usize {
        self.let_go()
            .min(self.held.div_ceil(least(class)).saturating_mul(RUN))
    }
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

        /// Takes blocks of `size`, `bytes` in all, and keeps one of each `RUN` if it `keeps`.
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

    fn made(past: &Past, programs: &[(u32, &Holes)]) -> Vec<(usize, usize)> {
        let made = past.made(programs);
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
        let made = made(&Past::default(), &[(1, &hostile), (2, &busy), (3, &done)]);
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
        let made = made(&Past::default(), &programs);
        assert!(made[0].0 > 190 && made[1].0 > 190, "{made:?}");
        // Only the one that keeps them can give them back.
        assert_eq!(made[0].1, 0);
        assert!(made[1].1 > 190, "{made:?}");
        assert!(made[2].0 < 30, "{made:?}");
    }

    #[test]
    fn what_ended_programs_have_filled_stays_with_the_tenant_whose_blocks_keep_it() {
        let mut past = Past::default();
        let keeps = Holes::default();
        for size in [500, 1000, 2000] {
            // Each takes little, and there are many.
            for _ in 0..10 {
                let short = Holes::default();
                short.fill(size, 100 * MIB);
                keeps.fill(size, 100 * MIB / RUN / 10 * size);
                // The isolate takes its buffers along.
                short.keep(size, 0);
                past.end(1, &short, [&keeps].into_iter());
            }
        }
        let made_by = |past: &Past| made(past, &[(1, &keeps)])[0].0;
        assert!(made_by(&past) > 250, "{}", made_by(&past));
        // With the last one all of it is gone, and nothing is held against the next.
        for size in [500, 1000, 2000] {
            keeps.keep(size, 0);
        }
        past.end(1, &keeps, [].into_iter());
        assert!(past.0.is_empty());
    }

    /// V8 keeps some blocks for ever. Those keep the holes of a program that is gone, and it stays known whose they are.
    #[test]
    fn what_blocks_keep_that_nobody_frees_stays_known_when_the_last_program_is_gone() {
        let mut past = Past::default();
        assert!(past.left().is_none());
        for size in [500, 1000, 2000] {
            let program = Holes::default();
            program.fill(size, 100 * MIB);
            program.keep(size, 100 * MIB / RUN);
            past.end(1, &program, [].into_iter());
        }
        // This one leaves a few.
        let honest = Holes::default();
        honest.fill(500, 100 * MIB);
        honest.keep(500, 50 * MIB / RUN);
        past.end(2, &honest, [].into_iter());
        let left = past.left().unwrap();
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
        assert!((280..=300).contains(&made(&past, &[(1, &next)])[0].0));
        let let_go = past.let_go(&[(2, &next)])[&2] / MIB;
        assert!((45..=60).contains(&let_go), "{let_go}");
    }
}
