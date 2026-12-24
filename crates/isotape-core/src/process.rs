//! What the whole process takes, as the system sees it.
//!
//! Every program has bounds for its heap, its buffers and what V8 takes for it from `malloc`. Their sum says too little:
//! `malloc` gives pages back only when no block in them is in use, so a program that takes many buffers and keeps one in each
//! page makes the process hold ten times what is counted. Only the system knows of that memory, so we ask it.
//!
//! **The rule.** What the process has, less what we can explain ([`explained`]), is at most [`MARK`] and the
//! `array_buffer_bytes` of all programs that are there. Buffers are not among what is explained: they are what
//! that part is for. So a program may leave holes where it has had buffers, as an honest cache does that has become
//! small, and all together stay within what their limits add up to.
//!
//! **Who goes** when it is more: the tenant that is furthest above its part, see [`Here::furthest_above`]. If none is, tenants
//! share the work: one takes and lets go, and another keeps the blocks between, maybe without knowing. Then it is the one that
//! has [let go the most](Here::most_let_go).
//!
//! One program goes, and we look again when it is gone. Nobody has to while another one is on its way out, for
//! whatever reason: what it has comes back. If it does not hear that it has to stop, the process ends a little
//! later, and until then the others go on: they have done nothing. Only if [much](more_meanwhile) comes on top meanwhile,
//! the next one goes.
//!
//! After [`STEPS`] of them, or if nobody has let go of much, all go, and the process takes no more runs.
//!
//! The watchdog looks, so the process can pass the mark by what programs take between two looks and until they have
//! stopped.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::io;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::holes::{Holes, Past};
use crate::malloc::{self, Account};
use crate::{engine, heap, pages};

const MIB: usize = 1024 * 1024;

/// For what neither we nor a limit know of: V8's own tables, stacks, what `malloc` keeps for the next block. Twenty
/// programs at once that do much with `Intl`, regular expressions and buffers had up to 470 MiB of it, with the
/// holes of their buffers, which have a part of their own here.
const MARK: usize = 512 * MIB;

/// How often we look while programs run.
const EVERY: Duration = Duration::from_millis(250);
/// If it is not far to the mark any more.
const SOON: Duration = Duration::from_millis(50);
const NOT_FAR: isize = (MARK / 2).cast_signed();
/// Past the mark, before we act and after each step: memory comes and goes between one count and the next.
const AGAIN: Duration = Duration::from_millis(20);

/// How many programs are stopped one by one: as many as a tenant has by default.
const STEPS: usize = 8;

/// If only the memory of a tenant that has let go more than this would fit, one of its programs has to go. Compiling
/// and the like let go of less.
const MUCH: usize = 16 * MIB;

/// What may come on top while a program is on its way out, before the next one goes. A tenant whose programs end again and
/// again, or do not hear, can keep the process past the mark by all of these together, and by no more: 960 MiB. Less
/// once two had to go, which is no accident any more.
const fn more_meanwhile(steps: usize) -> isize {
    if steps < 2 { NOT_FAR } else { NOT_FAR / 4 }
}

type Ask = Box<dyn FnMut() -> io::Result<u64> + Send>;

struct Bound {
    ask: Ask,
    mark: isize,
    next: Option<Instant>,
    /// The last look was past the mark too.
    is_past: bool,
    steps: usize,
    /// The least that the process was past the mark, since the last step if there was one.
    least: isize,
    /// Whose program was the first that had to stop since the process came past the mark, of those tenants of which we know that
    /// they have filled it.
    first: Option<u32>,
}

/// The programs whose isolates are there, whether they run or not: until an isolate is gone it has its memory.
#[derive(Default)]
struct Here {
    accounts: Vec<Arc<Account>>,
    past: Past,
}

static BOUND: Mutex<Option<Bound>> = Mutex::new(None);
/// Whether there is one, without the lock.
static IS_BOUND: AtomicBool = AtomicBool::new(false);
/// Taken after [`BOUND`], if both are.
static HERE: Mutex<Option<Here>> = Mutex::new(None);

fn lock<T>(of: &'static Mutex<T>) -> MutexGuard<'static, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Bounds what the whole process takes. `held` says how much that is, in bytes: private memory, also what is in
/// swap. It is asked a few times a second while programs run, on a thread of its own. If it fails, the process ends as
/// [`start_v8`](crate::start_v8) says.
///
/// All programs together may then take what their limits add up to, and what docs/api.md says under "Memory to plan
/// for" on top. If it is more, some end with the limit `process-memory`. Without this call nothing bounds the
/// memory that lies between blocks in use, and a hostile program can take all the machine has.
///
/// What the process holds for others than programs has to be known, or programs are stopped for it: use
/// [`CountsLarge`] as the global allocator.
///
/// Does nothing in a build that cannot count what V8 takes from `malloc`.
pub fn bound_process(held: impl FnMut() -> io::Result<u64> + Send + 'static) {
    bound_process_at(MARK.cast_signed(), held);
}

/// For tests: with another mark than 512 MiB, which can be less than 0.
#[doc(hidden)]
pub fn bound_process_at(mark: isize, held: impl FnMut() -> io::Result<u64> + Send + 'static) {
    if !cfg!(feature = "ptrcomp") {
        return;
    }
    *lock(&BOUND) = Some(Bound {
        ask: Box::new(held),
        mark,
        next: None,
        is_past: false,
        steps: 0,
        least: isize::MAX,
        first: None,
    });
    IS_BOUND.store(true, Ordering::Release);
}

/// When to look for the first time after programs have begun to run.
pub(crate) fn first_look(now: Instant) -> Option<Instant> {
    IS_BOUND.load(Ordering::Acquire).then(|| now + EVERY)
}

/// The `array_buffer_bytes` of all isolates that are there.
static ALLOWED: AtomicUsize = AtomicUsize::new(0);

/// The part of one program. Goes when its isolate is gone, and not before.
pub(crate) struct Allowed {
    account: Arc<Account>,
    bytes: usize,
}

impl Allowed {
    pub(crate) fn new(account: &Arc<Account>, bytes: usize) -> Self {
        ALLOWED.fetch_add(bytes, Ordering::Relaxed);
        // Others wait for the lock.
        malloc::uncounted(|| {
            let mut here = lock(&HERE);
            here.get_or_insert_default().accounts.push(account.clone());
        });
        let account = account.clone();
        Self { account, bytes }
    }
}

impl Drop for Allowed {
    fn drop(&mut self) {
        ALLOWED.fetch_sub(self.bytes, Ordering::Relaxed);
        malloc::uncounted(|| {
            if let Some(here) = &mut *lock(&HERE) {
                here.is_gone(&self.account);
            }
        });
    }
}

/// Large blocks of the process that are on no program's account, and what is mapped of shared bytes.
static OURS: AtomicIsize = AtomicIsize::new(0);

/// Memory that no program is charged for, for as long as this lives. As much as it can become: a program that writes to
/// shared bytes gets its own copy of each page.
#[derive(Default)]
pub(crate) struct Known(usize);

impl Known {
    /// For a block of `bytes` of the global allocator. A large one is known, see [`CountsLarge`].
    pub(crate) fn block(bytes: usize) -> Self {
        Self::new(if bytes < LARGE { bytes } else { 0 })
    }

    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        self.0
    }

    pub(crate) fn new(bytes: usize) -> Self {
        OURS.fetch_add(bytes.cast_signed(), Ordering::Relaxed);
        Self(bytes)
    }
}

impl Drop for Known {
    fn drop(&mut self) {
        OURS.fetch_sub(self.0.cast_signed(), Ordering::Relaxed);
    }
}

/// The allocator of the system, and it counts large blocks that belong to no program: messages, texts and states that
/// the process keeps. For [`bound_process`], in the program that calls it:
///
/// ```
/// #[global_allocator]
/// static ALLOCATOR: isotape_core::CountsLarge = isotape_core::CountsLarge;
/// ```
pub struct CountsLarge;

/// Of smaller ones there are not enough to matter, but for those that say so: [`Known::block`].
const LARGE: usize = 64 * 1024;

/// What `block` adds to [`OURS`]. Also asked when it goes, and the answer is the same then: a block is on an account
/// from the moment `malloc` returns it until it is freed.
fn ours(block: *mut u8, size: usize) -> isize {
    if size >= LARGE && !block.is_null() && !malloc::is_charged(block.addr()) {
        size.cast_signed()
    } else {
        0
    }
}

// SAFETY: passes everything on to `System` as it is.
unsafe impl GlobalAlloc for CountsLarge {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller keeps the rules of `alloc`.
        let block = unsafe { System.alloc(layout) };
        count(ours(block, layout.size()));
        block
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: as above.
        let block = unsafe { System.alloc_zeroed(layout) };
        count(ours(block, layout.size()));
        block
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        count(-ours(block, layout.size()));
        // SAFETY: as above.
        unsafe { System.dealloc(block, layout) };
    }

    unsafe fn realloc(&self, block: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let before = ours(block, layout.size());
        // SAFETY: as above.
        let moved = unsafe { System.realloc(block, layout, size) };
        // Else the old one is still there.
        if NonNull::new(moved).is_some() {
            count(ours(moved, size) - before);
        }
        moved
    }
}

fn count(bytes: isize) {
    if bytes != 0 {
        OURS.fetch_add(bytes, Ordering::Relaxed);
    }
}

/// What the process may have and we know why, but for buffers. Heaps count with the addresses they have open, and
/// machine code with those it can have. That is more than the memory behind them, so the process can hold as much more of what
/// nobody knows of. The sum in docs/api.md has them in full, and stays right.
fn explained() -> isize {
    // Machine code of JavaScript with the whole range it can fill: nobody counts yet how much of it is used.
    let sum =
        heap::heap_range().1 + malloc::held_and_left() + pages::code_range() + pages::code_left();
    sum.cast_signed() + OURS.load(Ordering::Relaxed).max(0)
}

/// What has to happen for the memory of the process.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Step {
    Nothing,
    /// One program has to stop.
    One,
    All,
}

impl Bound {
    /// How far the process is past what it may have; less than 0 if it is not.
    fn excess(&mut self) -> io::Result<isize> {
        let may_have = || explained() + self.mark + ALLOWED.load(Ordering::Relaxed).cast_signed();
        // From before and after: what comes or goes in between must not look as if nobody knew of it.
        let before = may_have();
        let held = (self.ask)()?;
        let may_have = before.max(may_have());
        Ok(isize::try_from(held).unwrap_or(isize::MAX) - may_have)
    }

    /// What follows from it. `is_leaving`: a program is on its way out and has its memory still.
    fn step(&mut self, excess: isize, is_leaving: bool, now: Instant) -> (Step, Instant) {
        if excess <= 0 {
            self.is_past = false;
            self.steps = 0;
            self.least = isize::MAX;
            self.first = None;
            let next = if excess > -NOT_FAR { SOON } else { EVERY };
            return (Step::Nothing, now + next);
        }
        self.least = self.least.min(excess);
        if is_leaving && excess <= self.least + more_meanwhile(self.steps) {
            // What it gives back shows at the next look.
            self.is_past = false;
            return (Step::Nothing, now + AGAIN);
        }
        if !std::mem::replace(&mut self.is_past, true) {
            return (Step::Nothing, now + AGAIN);
        }
        self.steps += 1;
        self.least = isize::MAX;
        let step = if self.steps > STEPS {
            Step::All
        } else {
            Step::One
        };
        (step, now + AGAIN)
    }

    /// Which of `running` has to go. `None`: all have to. `room`: what may be there that nobody knows of.
    fn choose(
        &mut self,
        here: &Here,
        running: &[&Arc<Account>],
        room: isize,
    ) -> Option<Arc<Account>> {
        let (goes, is_known) = match here.furthest_above(running) {
            Some(goes) => (goes, true),
            None => {
                let (goes, let_go) = here.most_let_go(running)?;
                // One that has let go less can be an honest one, and somebody else has done it who is gone.
                (goes, let_go.cast_signed() > room / 2)
            }
        };
        if is_known {
            self.first.get_or_insert(goes.tenant());
        }
        Some(goes)
    }
}

/// What a [`look`] has found.
#[derive(Clone, Copy)]
pub(crate) enum Looked {
    /// It is not time to look before this.
    NotBefore(Instant),
    /// How far the process is past what it may have.
    Excess(isize),
}

/// Looks if it is time to. While programs run, on the thread of the watchdog and without its lock: `held` asks
/// the system. `None` without a bound.
pub(crate) fn look(now: Instant) -> Option<Looked> {
    let mut bound = lock(&BOUND);
    let bound = bound.as_mut()?;
    if let Some(next) = bound.next.filter(|next| now < *next) {
        return Some(Looked::NotBefore(next));
    }
    match bound.excess() {
        Ok(excess) => Some(Looked::Excess(excess)),
        Err(error) => engine::die(format_args!(
            "the system does not say how much memory the process has: {error}"
        )),
    }
}

/// Does what has to happen then with the programs that are `running`, and says when to look again. If all have to go, that is left to
/// the caller, and here is the tenant to name for it, see [`Bound::first`]. 0, which is none, if whoever has filled the process
/// is gone or not known: those that are left may only have the bad luck to keep a block in each page.
pub(crate) fn act(
    looked: Looked,
    running: &[&Arc<Account>],
    now: Instant,
) -> (Option<Instant>, Option<u32>) {
    let excess = match looked {
        Looked::NotBefore(next) => return (Some(next), None),
        Looked::Excess(excess) => excess,
    };
    let mut bound = lock(&BOUND);
    let here = lock(&HERE);
    let (Some(bound), Some(here)) = (&mut *bound, &*here) else {
        return (None, None);
    };
    if running.is_empty() {
        return (None, None);
    }
    let is_leaving = here.accounts.iter().any(|account| account.is_leaving());
    let (step, next) = bound.step(excess, is_leaving, now);
    bound.next = Some(next);
    let room = bound.mark + ALLOWED.load(Ordering::Relaxed).cast_signed();
    let goes = match step {
        Step::Nothing => return (Some(next), None),
        Step::One => bound.choose(here, running, room),
        Step::All => None,
    };
    match goes {
        Some(goes) => {
            goes.stop_for_all();
            (Some(next), None)
        }
        None => (Some(next), Some(bound.first.unwrap_or(0))),
    }
}

impl Here {
    /// The isolate of `account` is gone.
    fn is_gone(&mut self, account: &Arc<Account>) {
        self.accounts.retain(|other| !Arc::ptr_eq(other, account));
        if IS_BOUND.load(Ordering::Acquire) {
            let tenant = account.tenant();
            let others = self.accounts.iter();
            let of_tenant = others
                .filter(|other| other.tenant() == tenant)
                .map(|other| &other.holes);
            self.past.end(tenant, &account.holes, of_tenant);
        }
    }

    /// The accounts with what is known of the memory between their blocks.
    fn programs(&self) -> Vec<(u32, &Holes)> {
        let accounts = self.accounts.iter();
        accounts
            .map(|account| (account.tenant(), &account.holes))
            .collect()
    }

    /// The program to stop first, of those `running` that do not stop yet. What a tenant is above its part is what lies between
    /// the blocks its programs hold, see [`Past::made`], with their buffers, less their `array_buffer_bytes`. Of its
    /// programs the one that keeps most of it.
    fn furthest_above(&self, running: &[&Arc<Account>]) -> Option<Arc<Account>> {
        let made = self.past.made(&self.programs());
        let mut tenants: HashMap<u32, isize> = HashMap::new();
        for (account, made) in self.accounts.iter().zip(&made) {
            let (used, limit) = account.buffers();
            *tenants
                .entry(account.tenant())
                .or_insert(made.by_tenant.cast_signed()) +=
                used.cast_signed() - limit.cast_signed();
        }
        let candidates = self
            .accounts
            .iter()
            .zip(&made)
            .filter(|(account, _)| tenants[&account.tenant()] > 0 && may_go(account, running));
        let furthest = candidates.max_by_key(|(account, made)| {
            let tenant = account.tenant();
            (
                tenants[&tenant],
                tenant,
                made.by_program,
                account.buffers().0,
            )
        });
        furthest.map(|(account, _)| account.clone())
    }

    /// Of the tenant that has let go the most, also by programs that are gone, the program that has. And how much that is.
    fn most_let_go(&self, running: &[&Arc<Account>]) -> Option<(Arc<Account>, usize)> {
        let let_go = self.past.let_go(&self.programs());
        let of = |account: &Arc<Account>| let_go[&account.tenant()];
        let candidates = self
            .accounts
            .iter()
            .filter(|account| of(account) > MUCH && may_go(account, running));
        let most = candidates
            .max_by_key(|account| (of(account), account.tenant(), account.holes.let_go()));
        most.map(|account| (account.clone(), of(account)))
    }
}

fn may_go(account: &Arc<Account>, running: &[&Arc<Account>]) -> bool {
    !account.is_leaving() && running.iter().any(|other| Arc::ptr_eq(other, account))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::allocator::{Budget, Held};

    fn bound() -> Bound {
        Bound {
            ask: Box::new(|| Ok(0)),
            mark: MARK.cast_signed(),
            next: None,
            is_past: false,
            steps: 0,
            least: isize::MAX,
            first: None,
        }
    }

    fn here<'a>(accounts: impl IntoIterator<Item = &'a (Arc<Account>, Held)>) -> Here {
        let accounts = accounts.into_iter().map(|it| it.0.clone()).collect();
        Here {
            accounts,
            past: Past::default(),
        }
    }

    impl Here {
        /// As if all run that are there.
        fn furthest(&self) -> Option<Arc<Account>> {
            self.furthest_above(&self.accounts.iter().collect::<Vec<_>>())
        }
    }

    const ROOM: isize = MARK.cast_signed();

    #[test]
    fn nobody_goes_for_one_look() {
        let mut bound = bound();
        let now = Instant::now();
        let mut step = |excess| bound.step(excess, false, now);
        assert_eq!(step(-NOT_FAR), (Step::Nothing, now + EVERY));
        assert_eq!(step(0), (Step::Nothing, now + SOON));
        assert_eq!(step(1), (Step::Nothing, now + AGAIN));
        assert_eq!(step(0).0, Step::Nothing);
        assert_eq!(step(1).0, Step::Nothing);
        assert_eq!(step(1).0, Step::One);
    }

    /// A block that comes or goes while the system is asked is on one side only.
    #[test]
    fn what_comes_or_goes_while_we_ask_counts_as_known() {
        // So much that nothing else in this process matters beside it.
        const MUCH: usize = 1 << 50;
        let goes = Mutex::new(Some(Known::new(MUCH)));
        let mut bound = bound();
        bound.ask = Box::new(move || {
            drop(goes.lock().unwrap().take());
            Ok(MUCH as u64)
        });
        assert!(bound.excess().unwrap() < 0);
        let (comes, came) = std::sync::mpsc::channel();
        bound.ask = Box::new(move || {
            comes.send(Known::new(MUCH)).unwrap();
            Ok(MUCH as u64)
        });
        assert!(bound.excess().unwrap() < 0);
        drop(came);
    }

    #[test]
    fn a_step_waits_for_whoever_leaves_and_after_the_last_step_all_go() {
        let mut bound = bound();
        let now = Instant::now();
        let mut step = |excess, is_leaving| bound.step(excess, is_leaving, now).0;
        for _ in 0..STEPS {
            for _ in 0..1000 {
                assert_eq!(step(1, true), Step::Nothing);
            }
            // Two looks again.
            assert_eq!(step(1, false), Step::Nothing);
            assert_eq!(step(1, false), Step::One);
        }
        assert_eq!(step(1, true), Step::Nothing);
        assert_eq!(step(1, false), Step::Nothing);
        assert_eq!(step(1, false), Step::All);
        // Below the mark once, and it begins anew.
        step(-1, false);
        step(1, false);
        assert_eq!(step(1, false), Step::One);
    }

    #[test]
    fn while_one_leaves_another_goes_only_if_much_comes_on_top() {
        let mut bound = bound();
        let now = Instant::now();
        let mut step = |excess| bound.step(excess, true, now).0;
        for excess in [1000, 2000, 500, 500 + NOT_FAR, 600] {
            assert_eq!(step(excess), Step::Nothing);
        }
        assert_eq!(step(501 + NOT_FAR), Step::Nothing);
        assert_eq!(step(501 + NOT_FAR), Step::One);
        // And as much again before the next.
        assert_eq!(step(501 + 2 * NOT_FAR), Step::Nothing);
        assert_eq!(step(501 + 3 * NOT_FAR), Step::Nothing);
        assert_eq!(step(502 + 3 * NOT_FAR), Step::Nothing);
        assert_eq!(step(502 + 3 * NOT_FAR), Step::One);
    }

    /// The figure of docs/api.md under "Placement".
    #[test]
    fn whoever_leaves_again_and_again_keeps_the_process_past_the_mark_by_less_than_1_gib() {
        let mut bound = bound();
        let now = Instant::now();
        let mut excess = 1;
        // Three looks for each step, and it has all of them.
        let all_go = (0..3 * STEPS + 3).any(|_| {
            let step = bound.step(excess, true, now).0;
            if !bound.is_past {
                // As much as goes without a step, and one byte.
                excess = bound.least + more_meanwhile(bound.steps) + 1;
            }
            step == Step::All
        });
        assert!(all_go && excess < 1024 * MIB.cast_signed(), "{excess}");
    }

    /// It is gone when all have to go, and nobody else is named for it.
    #[test]
    fn who_went_first_is_remembered_until_the_process_fits() {
        let mut bound = bound();
        let now = Instant::now();
        for tenant in [7, 8] {
            let program = program(tenant, 10, 200, 10);
            let goes = bound.choose(&here([&program]), &[&program.0], ROOM);
            assert_eq!(goes.unwrap().tenant(), tenant);
        }
        bound.step(1, false, now);
        assert_eq!(bound.first, Some(7));
        bound.step(0, false, now);
        assert_eq!(bound.first, None);
    }

    #[test]
    fn if_nobody_is_above_its_part_it_is_who_has_let_go_much() {
        let programs = [
            program(1, 128, 120, 0),
            program(1, 128, 60, 0),
            program(2, 128, 30, 30),
            program(3, 128, 15, 0),
        ];
        let [first, second, ..] = &programs;
        let here = here(&programs);
        let running: Vec<_> = programs.iter().map(|it| &it.0).collect();
        let mut bound = bound();
        for expected in [first, second] {
            let goes = bound
                .choose(&here, &running, 300 * MIB.cast_signed())
                .unwrap();
            assert!(Arc::ptr_eq(&goes, &expected.0));
            goes.stop_for_all();
        }
        // The one that keeps may not know what it does. Nobody is named for it who has not gone.
        assert!(bound.choose(&here, &running, ROOM).is_none());
        assert_eq!(bound.first, Some(1));
    }

    /// It has dropped much, as a program may that works. Somebody else has filled the process and is gone.
    #[test]
    fn who_has_let_go_less_than_half_is_not_named() {
        let honest = program(1, 128, 120, 20);
        let mut bound = bound();
        let goes = bound.choose(&here([&honest]), &[&honest.0], ROOM);
        assert_eq!(goes.unwrap().tenant(), 1);
        assert_eq!(bound.first, None);
    }

    /// One that has ended or stops has its memory until its isolate is gone. It counts for its tenant so long, and is not told
    /// again.
    #[test]
    fn who_is_on_its_way_out_counts_and_is_not_chosen() {
        let ended = program(1, 50, 100, 50);
        let stops = program(1, 40, 100, 40);
        let runs = program(1, 100, 1, 1);
        let neighbour = program(2, 10, 15, 10);
        let here = here([&ended, &stops, &runs, &neighbour]);
        ended.0.ends();
        stops.0.mark();
        assert!(ended.0.is_leaving() && stops.0.is_leaving() && !runs.0.is_leaving());
        // The first is no longer among those that run.
        let running = [&stops.0, &runs.0, &neighbour.0];
        let goes = here.furthest_above(&running).unwrap();
        assert!(Arc::ptr_eq(&goes, &runs.0));
    }

    /// A program with `limit` for its buffers has taken `takes` MiB of 1000 bytes each and keeps `keeps` MiB of them.
    fn program(tenant: u32, limit: usize, takes: usize, keeps: usize) -> (Arc<Account>, Held) {
        let account = Arc::new(Account::of(tenant));
        let budget = Budget::of(account.clone(), limit * MIB);
        account.has_buffers(&budget);
        for _ in 0..takes * MIB / 1000 {
            account.holes.add(1000, 1000);
        }
        for _ in 0..(takes - keeps) * MIB / 1000 {
            account.holes.take_off(1000, 1000);
        }
        let held = budget.hold(keeps * MIB).unwrap();
        (account, held)
    }

    /// The numbers are of real programs: the honest one has let go nearly as much as each hostile one, and they are three
    /// tenants, so that it had the most if it counted for itself what it has let go. It is within its limit.
    #[test]
    fn who_works_much_within_its_limit_does_not_go_for_who_keeps_holes() {
        let honest = program(1, 256, 200, 8);
        let hostile = [2, 3, 4].map(|tenant| program(tenant, 128, 128, 20));
        for (account, _) in &hostile {
            // And others of other sizes, one after the other, so that it never had more than its limit.
            for size in [2000, 4000] {
                (0..100 * MIB / size).for_each(|_| account.holes.add(size, size));
                (0..98 * MIB / size).for_each(|_| account.holes.take_off(size, size));
            }
        }
        let mut here = here([&honest].into_iter().chain(&hostile));
        while here.accounts.len() > 1 {
            let goes = here.furthest().unwrap();
            assert_ne!(goes.tenant(), 1);
            here.is_gone(&goes);
        }
        // All go before it goes alone.
        assert!(here.furthest().is_none());
    }

    /// Each has taken little and is gone. One goes on and keeps a few blocks of each.
    #[test]
    fn many_short_programs_count_for_their_tenant() {
        let honest = program(1, 128, 120, 60);
        let keeps = program(2, 128, 10, 10);
        let mut here = here([&honest, &keeps]);
        assert!(here.furthest().is_none());
        for size in [2000, 3000, 4000, 6000] {
            let short = Holes::default();
            (0..60 * MIB / size).for_each(|_| short.add(size, size));
            (0..1000).for_each(|_| keeps.0.holes.add(size, size));
            here.past.end(2, &short, [&keeps.0.holes].into_iter());
        }
        assert_eq!(here.furthest().unwrap().tenant(), 2);
    }
}
