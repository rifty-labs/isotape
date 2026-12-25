//! Who keeps the memory between the blocks that are in use.
//!
//! V8's `malloc` cuts small blocks from runs of pages of at most [`RUN`] bytes, and gives a run back only when no block
//! in it is in use. So whoever fills many of them and keeps one block in each makes the process hold far more than any
//! count of blocks says. What that is in all, only the system can say, and it does not say whose it is. This does,
//! nearly: a [`Picture`] is drawn when there is too much, to choose who has to go.
//!
//! **By place.** Memory is looked at in pieces of [`RUN`] bytes, the places. Each program knows how many bytes of its blocks lie
//! in each, and the most that ever did: [`Holes`]. The gap in a place is what no block there takes. If there is no block at
//! all, there is no gap: the pages have gone back. So work that is done costs nobody anything, however much it was.
//!
//! **Whose a gap is.** It takes two: somebody has filled the place and let go, and somebody keeps a block there. A gap is
//! of the tenants that have done both, by how much each has let go there and never more than that: this is what they
//! [keep](Made::keeps). What is over has been let go by others, who have nothing there any more. They cannot be blamed as
//! surely, since the place may have been empty between them and those that keep it now. But they are the first to look at
//! if nobody keeps too much: [`Made::let_go`].
//!
//! By tenant and not by program, because one program can fill the pages and another one keep the blocks in them. So a tenant
//! also has what its programs have let go that are gone, for as long as one is there: [`Past`].
//!
//! **Blocks can outlive their program**: V8 keeps some for ever, such as names of languages. What only those keep is
//! [left](Picture::left), and nobody can be stopped for it.
//!
//! **Less exact** than it looks: runs do not begin where places do, and a short run beside empty pages counts for the whole
//! place. Of blocks smaller than a page `malloc` looks only at some, see [`Small`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};

use crate::malloc::{self, Account, Block};

/// The most that one block can keep: the longest run of pages with more than one block in it. Four "partition pages", which are
/// four pages of the system: `MaxRegularSlotSpanSize` in `partition_alloc/partition_alloc_constants.h`.
pub(crate) const RUN: usize = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    256 * 1024
} else {
    64 * 1024
};

/// Two blocks of more do not fit into a run. One that is alone in it leaves nothing behind.
const LARGEST: usize = RUN / 2;

/// The places are numbered, and after 4 GiB (16 on a Mac with an Apple chip) the numbers begin anew. `malloc` takes the lowest
/// addresses that are free, so two places with one number are rare. Then a gap in one is hidden by as many bytes in
/// the other, which somebody has to pay for: nothing is won by it.
const PLACES: usize = PIECES * PIECE;

/// A program has a table only for those pieces of the numbers in which it has had a block.
const PIECES: usize = 128;
const PIECE: usize = 512;

/// Something for each place.
struct Table<T>([OnceLock<Box<[T]>>; PIECES]);

impl<T> Default for Table<T> {
    fn default() -> Self {
        Self([const { OnceLock::new() }; PIECES])
    }
}

impl<T: Default> Table<T> {
    fn get(&self, place: usize) -> Option<&T> {
        Some(&self.0[place / PIECE].get()?[place % PIECE])
    }

    fn get_or_make(&self, place: usize) -> &T {
        let piece = &self.0[place / PIECE];
        if piece.get().is_none() {
            malloc::reach_ahead();
        }
        let piece = piece.get_or_init(|| {
            // It is ours, and not the program's that has just got a block. Written where it stays, and not first on
            // the stack, which may be nearly at its end.
            malloc::uncounted(|| (0..PIECE).map(|_| T::default()).collect())
        });
        &piece[place % PIECE]
    }
}

/// The places in which a block lies, and how many of its `bytes` in each. One that stands for others of its size counts
/// where it begins.
fn parts(address: usize, size: usize, bytes: usize) -> impl Iterator<Item = (usize, u32)> {
    let first = if bytes == size {
        size.min(RUN - address % RUN)
    } else {
        bytes
    };
    let place = address / RUN;
    [(place, first), (place + 1, bytes - first)]
        .into_iter()
        .filter(|(_, bytes)| *bytes > 0)
        .map(|(place, bytes)| (place % PLACES, bytes as u32))
}

/// Where the small blocks of one program lie and have lain.
#[derive(Default)]
pub(crate) struct Holes(Table<Place>);

#[derive(Default)]
struct Place {
    held: AtomicU32,
    /// The most it has held here at once. Only the thread of the program writes it.
    most: AtomicU32,
}

// The numbers guard no other memory, so relaxed ordering is enough for all of them.
impl Holes {
    /// The program has got a block of `size` at `address`, which counts for `bytes`: `malloc` looks only at some of the
    /// small ones, and each stands for others of its size. On the program's own thread.
    pub(crate) fn add(&self, address: usize, size: usize, bytes: usize) {
        if size > LARGEST {
            return;
        }
        for (place, bytes) in parts(address, size, bytes) {
            let place = self.0.get_or_make(place);
            let held = place.held.fetch_add(bytes, Ordering::Relaxed) + bytes;
            if held > place.most.load(Ordering::Relaxed) {
                place.most.store(held, Ordering::Relaxed);
            }
        }
    }

    /// One is about to be freed, on any thread.
    pub(crate) fn take_off(&self, address: usize, size: usize, bytes: usize) {
        if size > LARGEST {
            return;
        }
        for (place, bytes) in parts(address, size, bytes) {
            if let Some(place) = self.0.get(place) {
                place.held.fetch_sub(bytes, Ordering::Relaxed);
            }
        }
    }
}

impl Place {
    /// What it holds here, and what it has let go.
    fn read(&self) -> (f64, f64) {
        let held = self.held.load(Ordering::Relaxed);
        let let_go = self.most.load(Ordering::Relaxed).saturating_sub(held);
        (f64::from(held), f64::from(let_go))
    }
}

/// What the programs of a tenant have let go in each place that are gone, all together.
#[derive(Default)]
pub(crate) struct Past(Table<AtomicU32>);

impl Past {
    /// One more is gone. What it had is no longer held, but for blocks that V8 keeps.
    pub(crate) fn add(&self, holes: &Holes) {
        for (piece, places) in holes.0.0.iter().enumerate() {
            let places = places.get().into_iter().flatten().enumerate();
            for (at, place) in places {
                let (_, let_go) = place.read();
                if let_go > 0.0 {
                    let sum = self.0.get_or_make(piece * PIECE + at);
                    let before = sum.load(Ordering::Relaxed);
                    sum.store(before.saturating_add(let_go as u32), Ordering::Relaxed);
                }
            }
        }
    }
}

/// Bytes between blocks, about.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Made {
    /// In places that it has filled, and where it has a block still.
    pub(crate) keeps: f64,
    /// These, and those where others have the blocks.
    pub(crate) let_go: f64,
}

/// See [`Picture::left`].
pub(crate) struct Left {
    pub(crate) bytes: f64,
    pub(crate) tenant: u32,
    /// Of this tenant.
    pub(crate) most: f64,
}

/// Whose the memory between the blocks is, at one time.
#[derive(Default)]
pub(crate) struct Picture {
    programs: Vec<(Arc<Account>, Made)>,
    tenants: HashMap<u32, Made>,
    left: HashMap<u32, f64>,
}

impl Picture {
    /// `programs` are all whose isolates are there, and `past` is that of their tenants. `blocks` shows all blocks of `malloc` that are
    /// on an account.
    ///
    /// Reads all of them, so it takes some milliseconds, and must not be drawn at each look.
    pub(crate) fn draw(
        programs: Vec<Arc<Account>>,
        past: &HashMap<u32, Arc<Past>>,
        blocks: impl FnOnce(&mut dyn FnMut(Block)),
    ) -> Self {
        // Bytes in use, by place.
        let mut used = vec![0_u32; PLACES];
        let mut small = Small::new();
        // Of programs that are gone.
        let mut stay: Vec<(usize, u32, u32)> = Vec::new();
        blocks(&mut |block| {
            if block.size > LARGEST {
                return;
            }
            if block.bytes != block.size {
                small.add(&block);
            }
            if block.is_closed {
                for (place, bytes) in parts(block.address, block.size, block.bytes) {
                    used[place] = used[place].saturating_add(bytes);
                    stay.push((place, block.tenant, bytes));
                }
            }
        });
        stay.sort_unstable();
        for program in &programs {
            for (piece, places) in program.holes.0.0.iter().enumerate() {
                let places = places.get().into_iter().flatten();
                for (used, place) in used[piece * PIECE..].iter_mut().zip(places) {
                    *used = used.saturating_add(place.held.load(Ordering::Relaxed));
                }
            }
        }
        let unseen = small.count();

        let mut numbers = HashMap::new();
        let tenants_of: Vec<usize> = programs
            .iter()
            .map(|program| {
                let next = numbers.len();
                *numbers.entry(program.tenant()).or_insert(next)
            })
            .collect();
        let mut made = vec![Made::default(); programs.len()];
        let mut tenants = vec![Made::default(); numbers.len()];
        let mut left: HashMap<u32, f64> = HashMap::new();
        let mut there = vec![There::default(); numbers.len()];
        for piece in 0..PIECES {
            let tables: Vec<_> = programs
                .iter()
                .enumerate()
                .filter_map(|(program, it)| Some((program, it.holes.0.0[piece].get()?)))
                .collect();
            let past: Vec<_> = numbers
                .iter()
                .filter_map(|(tenant, number)| Some((*number, past.get(tenant)?.0.0[piece].get()?)))
                .collect();
            for at in 0..PIECE {
                let place = piece * PIECE + at;
                let gap = RUN.saturating_sub(used[place] as usize) as f64;
                if used[place] == 0 || gap == 0.0 {
                    continue;
                }
                let times = unseen.times(place, used[place]);
                there.fill(There::default());
                for (program, table) in &tables {
                    let (held, let_go) = table[at].read();
                    let there = &mut there[tenants_of[*program]];
                    there.held += held;
                    there.let_go += let_go;
                }
                if there.iter().all(|tenant| tenant.held == 0.0) {
                    let from = stay.partition_point(|(other, ..)| *other < place);
                    let stay = stay[from..]
                        .iter()
                        .take_while(|(other, ..)| *other == place);
                    for (_, tenant, bytes) in stay {
                        *left.entry(*tenant).or_default() +=
                            gap * times * f64::from(*bytes) / f64::from(used[place]);
                    }
                    continue;
                }
                for (tenant, past) in &past {
                    there[*tenant].let_go += f64::from(past[at].load(Ordering::Relaxed));
                }
                // First those that have a block here.
                let mut rest = gap;
                for keeps in [true, false] {
                    let of = |it: &There| (it.held > 0.0) == keeps;
                    let sum: f64 = there.iter().filter(|it| of(it)).map(There::let_go).sum();
                    if rest <= 0.0 || sum == 0.0 {
                        continue;
                    }
                    let part = (rest / sum).min(1.0);
                    for (tenant, there) in there.iter().enumerate().filter(|(_, it)| of(it)) {
                        let bytes = there.let_go() * part * times;
                        tenants[tenant].let_go += bytes;
                        if keeps {
                            tenants[tenant].keeps += bytes;
                        }
                    }
                    for (program, table) in &tables {
                        let there = &there[tenants_of[*program]];
                        if !of(there) {
                            continue;
                        }
                        let (held, let_go) = table[at].read();
                        made[*program].let_go += let_go.min(RUN as f64) * part * times;
                        if keeps {
                            // Who has filled it may be gone. This is who keeps it.
                            made[*program].keeps +=
                                there.let_go() * part * times * (held / there.held).min(1.0);
                        }
                    }
                    rest -= sum * part;
                }
            }
        }
        Self {
            programs: programs.into_iter().zip(made).collect(),
            tenants: numbers
                .into_iter()
                .map(|(tenant, number)| (tenant, tenants[number]))
                .collect(),
            left,
        }
    }

    /// Nothing for one that has begun since.
    pub(crate) fn of(&self, program: &Arc<Account>) -> Made {
        let mut programs = self.programs.iter();
        let found = programs.find(|(other, _)| Arc::ptr_eq(other, program));
        found.map_or(Made::default(), |(_, made)| *made)
    }

    /// Of all its programs together, also of those that are gone.
    pub(crate) fn of_tenant(&self, tenant: u32) -> Made {
        self.tenants.get(&tenant).copied().unwrap_or_default()
    }

    /// What only blocks keep whose programs are gone, and the tenant with the most of it. Nobody frees them.
    pub(crate) fn left(&self) -> Option<Left> {
        let bytes = self.left.values().sum();
        let most = self.left.iter().map(|(tenant, bytes)| (*bytes, *tenant));
        let (most, tenant) = most.max_by(|one, other| one.partial_cmp(other).unwrap())?;
        Some(Left {
            bytes,
            tenant,
            most,
        })
    }
}

/// What the programs of one tenant have in one place.
#[derive(Clone, Copy, Default)]
struct There {
    held: f64,
    let_go: f64,
}

impl There {
    /// Two can have had the same bytes, one after the other.
    fn let_go(&self) -> f64 {
        self.let_go.min(RUN as f64)
    }
}

/// Blocks that stand for others of their size: only by chance does `malloc` look at a small one.
///
/// Of 41 blocks of 100 bytes one is looked at. If each keeps a run of its own, there are 40 more such runs; if they lie
/// together, there is one. How often two are found in one run tells which. With `n` blocks in each, the runs with one that is
/// looked at are `n / 40` times those with none, and those with two are `(n - 1) / 80` times those with one.
///
/// So a run with just one of them stands for others like it: 40 divided by `n`. If we know of nothing else in its place, that is
/// so for the places of those as well, and nothing has counted them yet.
struct Small {
    places: Vec<Seen>,
    /// By the place where a run begins, in shortest runs. Nearly: a longer one can begin elsewhere.
    runs: Vec<Seen>,
}

const SHORTEST: usize = RUN / 4;

/// Tenant, whether the program is gone, and the length of the run with the size of its blocks. All in a run have one size.
type Kind = (u32, bool, malloc::Run);

#[derive(Clone, Copy, Default)]
struct Seen {
    count: u32,
    /// Bytes that each counts for.
    bytes: u32,
    of: Kind,
    /// They are of more than one kind.
    is_mixed: bool,
}

impl Seen {
    fn add(&mut self, of: Kind, bytes: usize) {
        *self = Self {
            count: self.count + 1,
            bytes: bytes as u32,
            of,
            is_mixed: self.is_mixed || self.count > 0 && self.of != of,
        };
    }

    /// How many are not looked at for each one that is.
    fn others(&self) -> f64 {
        f64::from(self.bytes) / self.of.2.size as f64 - 1.0
    }
}

impl Small {
    fn new() -> Self {
        Self {
            places: vec![Seen::default(); PLACES],
            runs: vec![Seen::default(); PLACES * RUN / SHORTEST],
        }
    }

    fn add(&mut self, block: &Block) {
        let run = malloc::run_around(block.size);
        let of = (block.tenant, block.is_closed, run);
        self.places[block.address / RUN % PLACES].add(of, block.bytes);
        let begins = block.address / run.bytes * run.bytes / SHORTEST;
        let count = self.runs.len();
        self.runs[begins % count].add(of, block.bytes);
    }

    fn count(self) -> Unseen {
        let mut found: HashMap<Kind, (f64, f64)> = HashMap::new();
        for run in self.runs.iter().filter(|run| !run.is_mixed) {
            match run.count {
                1 => found.entry(run.of).or_default().0 += 1.0,
                2 => found.entry(run.of).or_default().1 += 1.0,
                _ => {}
            }
        }
        Unseen {
            places: self.places,
            found,
        }
    }
}

struct Unseen {
    places: Vec<Seen>,
    /// The runs in which one is looked at, and two.
    found: HashMap<Kind, (f64, f64)>,
}

impl Unseen {
    /// For how many places this one counts, in which `used` bytes are in use that we know of.
    fn times(&self, place: usize, used: u32) -> f64 {
        let seen = &self.places[place];
        if seen.count != 1 || used != seen.bytes {
            return 1.0;
        }
        let (ones, twos) = self.found.get(&seen.of).copied().unwrap_or_default();
        let in_each = 1.0 + 2.0 * twos * seen.others() / ones.max(1.0);
        1.0 + seen.others() / in_each * (seen.of.2.bytes as f64 / RUN as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: usize = 1024 * 1024;

    impl Holes {
        /// Bytes in all places together.
        pub(crate) fn held(&self) -> usize {
            let places = self.0.0.iter().filter_map(OnceLock::get).flatten();
            places
                .map(|place| place.held.load(Ordering::Relaxed) as usize)
                .sum()
        }
    }

    /// Blocks of `size`, one beside the other from `from` on, `bytes` in all.
    fn blocks(
        from: usize,
        size: usize,
        bytes: usize,
    ) -> impl Iterator<Item = (usize, usize)> + Clone {
        (0..bytes / size).map(move |n| (from + n * size, size))
    }

    fn take(of: &Account, blocks: impl Iterator<Item = (usize, usize)>) {
        blocks.for_each(|(at, size)| of.holes.add(at, size, size));
    }

    fn free(of: &Account, blocks: impl Iterator<Item = (usize, usize)>) {
        blocks.for_each(|(at, size)| of.holes.take_off(at, size, size));
    }

    /// One in each place.
    fn one_in_each(
        from: usize,
        size: usize,
        bytes: usize,
    ) -> impl Iterator<Item = (usize, usize)> + Clone {
        (0..bytes / RUN).map(move |n| (from + n * RUN, size))
    }

    fn program(tenant: u32) -> Arc<Account> {
        Arc::new(Account::of(tenant))
    }

    type PastOf = HashMap<u32, Arc<Past>>;

    fn draw(programs: &[&Arc<Account>], past: &PastOf) -> Picture {
        Picture::draw(programs.iter().copied().cloned().collect(), past, |_| {})
    }

    fn mib(bytes: f64) -> usize {
        (bytes / MIB as f64).round() as usize
    }

    /// What a program keeps and has let go, in MiB.
    fn of(picture: &Picture, program: &Arc<Account>) -> (usize, usize) {
        let made = picture.of(program);
        (mib(made.keeps), mib(made.let_go))
    }

    fn of_tenant(picture: &Picture, tenant: u32) -> (usize, usize) {
        let made = picture.of_tenant(tenant);
        (mib(made.keeps), mib(made.let_go))
    }

    #[test]
    fn a_block_counts_in_each_place_for_what_lies_there() {
        let all = |address, size, bytes| parts(address, size, bytes).collect::<Vec<_>>();
        assert_eq!(all(5 * RUN + 16, 1000, 1000), [(5, 1000)]);
        assert_eq!(all(6 * RUN - 1000, 1000, 1000), [(5, 1000)]);
        assert_eq!(all(6 * RUN - 400, 1000, 1000), [(5, 400), (6, 600)]);
        // It stands for others of its size.
        assert_eq!(all(6 * RUN - 16, 100, 4096), [(5, 4096)]);
        // The numbers begin anew.
        let last = PLACES * RUN;
        assert_eq!(all(last - 400, 1000, 1000), [(PLACES - 1, 400), (0, 600)]);
    }

    /// The program of <https://github.com/rifty-labs/isotape/issues/57> beside ones that do much more.
    #[test]
    fn whoever_keeps_a_block_in_each_place_keeps_what_lies_between() {
        let [hostile, works] = [1, 2].map(program);
        for size in [1000, 2000, 3000] {
            // Each time at the same place: the pages have gone back in between.
            let all = blocks(0, size, 100 * MIB);
            take(&works, all.clone());
            free(&works, all);
            // Others lie one beside the other.
            take(&works, blocks(400 * MIB + size * RUN, size, MIB));

            let at = 500 * MIB + size * MIB / 10;
            take(&hostile, blocks(at, size, 100 * MIB));
            let step = RUN / size;
            let gone = blocks(at, size, 100 * MIB).enumerate();
            free(
                &hostile,
                gone.filter(|(n, _)| n % step > 0).map(|(_, it)| it),
            );
        }
        let picture = draw(&[&hostile, &works], &PastOf::new());
        assert_eq!(of(&picture, &works), (0, 0));
        let (keeps, let_go) = of(&picture, &hostile);
        assert!((285..=295).contains(&keeps), "{keeps}");
        assert_eq!(keeps, let_go);
        assert_eq!(of_tenant(&picture, 1), (keeps, let_go));
        assert!(picture.left().is_none());
    }

    /// One fills, another one keeps. It counts for the tenant, and the one that keeps goes.
    #[test]
    fn a_tenant_cannot_share_the_work_among_its_programs() {
        let [fills, keeps, idles] = [1, 1, 1].map(program);
        let all = blocks(0, 1000, 64 * MIB);
        take(&fills, all.clone());
        take(&keeps, one_in_each(0, 1000, 64 * MIB));
        free(&fills, all.clone());
        let programs = [&fills, &keeps, &idles];
        let picture = draw(&programs, &PastOf::new());
        assert_eq!(of_tenant(&picture, 1), (63, 63));
        assert_eq!(programs.map(|it| of(&picture, it).0), [0, 63, 0]);

        // Also when the one that has filled is gone. However many there were, a place has no more than fits into it.
        let past = Arc::new(Past::default());
        (0..5).for_each(|_| past.add(&fills.holes));
        let past = PastOf::from([(1, past)]);
        let picture = draw(&[&keeps, &idles], &past);
        assert_eq!(of_tenant(&picture, 1), (63, 63));
        assert_eq!(of(&picture, &keeps), (63, 0));

        // Nor does it count for more beside another tenant that has filled the same places once.
        let other = program(2);
        take(&other, all.clone());
        free(&other, all);
        take(&other, one_in_each(2000, 1000, 64 * MIB));
        let picture = draw(&[&keeps, &other], &past);
        let [ours, others] = [1, 2].map(|tenant| picture.of_tenant(tenant).keeps);
        assert!((ours / others - 1.0).abs() < 0.05, "{ours} {others}");

        // And no more when that one has let go too.
        free(&keeps, one_in_each(0, 1000, 64 * MIB));
        assert_eq!(of_tenant(&draw(&[&keeps, &idles], &past), 1), (0, 0));
    }

    /// Whoever has a block between those of another tenant has not made the gaps. That one is the first to look at if nobody
    /// is above its part.
    #[test]
    fn a_neighbour_does_not_keep_what_others_have_let_go() {
        let [fills, neighbour] = [1, 2].map(program);
        let all = blocks(0, 1000, 64 * MIB);
        take(&fills, all.clone());
        take(&neighbour, one_in_each(0, 1000, 64 * MIB));
        free(&fills, all);
        let picture = draw(&[&fills, &neighbour], &PastOf::new());
        assert_eq!(of(&picture, &fills), (0, 63));
        assert_eq!(of(&picture, &neighbour), (0, 0));

        // It has let go a little there itself, and pays for no more than that.
        let its = blocks(1000, 1000, 64 * MIB).step_by(RUN / 1000 + 1);
        take(
            &neighbour,
            its.clone()
                .map(|(at, size)| (at / RUN * RUN + 1000, 8 * size)),
        );
        free(
            &neighbour,
            its.map(|(at, size)| (at / RUN * RUN + 1000, 8 * size)),
        );
        let picture = draw(&[&fills, &neighbour], &PastOf::new());
        assert_eq!(of(&picture, &neighbour), (8, 8));
        assert_eq!(of(&picture, &fills), (0, 55));
    }

    /// Both have filled the same places, one after the other, and both have blocks there.
    #[test]
    fn a_gap_is_shared_by_what_each_has_let_go() {
        let [much, less] = [1, 2].map(program);
        for (of, size) in [(&much, 60_000), (&less, 20_000)] {
            let its = (0..160).map(|n| (n * RUN + 1000, size / 4));
            (0..4).for_each(|_| take(of, its.clone()));
            (0..4).for_each(|_| free(of, its.clone()));
            take(of, one_in_each(0, 500, 10 * MIB));
        }
        let picture = draw(&[&much, &less], &PastOf::new());
        let [much, less] = [&much, &less].map(|it| picture.of(it).keeps);
        assert!((2.9..3.1).contains(&(much / less)), "{much} {less}");
        let gap = (RUN - 1000) as f64 * 160.0;
        assert!((much + less - gap).abs() < 1.0);
    }

    fn closed(tenant: u32, address: usize, size: usize) -> Block {
        Block {
            address,
            size,
            bytes: size,
            tenant,
            is_closed: true,
        }
    }

    /// V8 keeps blocks of programs that are gone. Nobody can be stopped for that.
    #[test]
    fn what_only_ended_programs_have_blocks_in_is_left() {
        let runs = program(1);
        let all = blocks(0, 1000, 192 * MIB);
        take(&runs, all.clone());
        free(&runs, all);
        // One that runs has a block in the last third.
        take(&runs, one_in_each(128 * MIB, 5000, 64 * MIB));
        let picture = Picture::draw(vec![runs.clone()], &PastOf::new(), |show| {
            for (at, _) in one_in_each(0, 5000, 192 * MIB) {
                show(closed(1, at, 5000));
                show(closed(1, at, LARGEST + 1));
            }
            for (at, _) in one_in_each(64 * MIB, 5000, 64 * MIB) {
                show(closed(2, at, 15_000));
            }
        });
        let left = picture.left().unwrap();
        // 59.1 of 64 in the first third, and a quarter of 44.5 in the second.
        assert_eq!((left.tenant, mib(left.most)), (1, 70));
        assert_eq!(mib(left.bytes), 104);
        assert_eq!(of(&picture, &runs), (54, 54));
    }

    /// Only one in 32 of these is looked at, if it is by chance. Their runs are a quarter of a place.
    #[cfg(feature = "ptrcomp")]
    #[test]
    fn blocks_that_are_not_looked_at_keep_places_too() {
        const SIZE: usize = 128;
        // How many MiB are left if there are so many blocks in each place of 512 MiB, spread over its runs.
        let left = |in_each: usize| {
            let mut random = 1_u64;
            let mut is_seen = || {
                random = random
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                (random >> 33) % 4096 < SIZE as u64
            };
            let picture = Picture::draw(Vec::new(), &PastOf::new(), |show| {
                for place in 0..512 * MIB / RUN {
                    for n in (0..in_each).filter(|_| is_seen()) {
                        show(Block {
                            bytes: 4096,
                            ..closed(1, place * RUN + n % 4 * SHORTEST + n / 4 * SIZE, SIZE)
                        });
                    }
                }
            });
            mib(picture.left().unwrap().bytes)
        };
        for (in_each, expected) in [(1, 128), (2, 256), (4, 512), (10, 512), (32, 512)] {
            let part = left(in_each) as f64 / f64::from(expected);
            assert!((0.8..=1.2).contains(&part), "{in_each}: {part}");
        }
        // They fill the place, so there is next to no gap.
        assert!(left(RUN / SIZE) < 80);
    }

    /// The runs of one size say nothing about those of another: names lie far from each other, and tables beside them are dense.
    #[cfg(feature = "ptrcomp")]
    #[test]
    fn dense_blocks_of_one_size_do_not_hide_places_with_one_of_another() {
        let picture = Picture::draw(Vec::new(), &PastOf::new(), |show| {
            let mut small = |place, n, size| {
                show(Block {
                    bytes: 4096,
                    ..closed(1, place * RUN + n * size, size)
                });
            };
            // One in 32 places: 400 MiB with a quarter of each kept. And 25 MiB in which there are two in most places.
            (0..200).for_each(|place| small(place * 32, 0, 128));
            for place in 6400..6800 {
                (0..=place % 3).for_each(|n| small(place, n, 64));
            }
        });
        let left = mib(picture.left().unwrap().bytes);
        assert!((110..=140).contains(&left), "{left}");
    }
}
