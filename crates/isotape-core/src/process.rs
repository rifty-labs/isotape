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
//! **Who goes** when it is more: the tenant that is furthest above its part, see [`furthest_above`]. One program, then we
//! look again. After [`STEPS`] of them, or if nobody is above its part, all go, and the process takes no more
//! runs. That happens when tenants share the work: one takes and lets go, and another keeps the blocks between.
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

use crate::holes::Past;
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

/// How long a step waits for a program to be gone with its isolate. One that does not stop ends the process later.
const GONE_WITHIN: Duration = Duration::from_millis(500);

type Ask = Box<dyn FnMut() -> io::Result<u64> + Send>;

struct Bound {
    ask: Ask,
    mark: isize,
    next: Option<Instant>,
    /// The last look was past the mark too.
    is_past: bool,
    steps: usize,
    /// Told to stop, and until when we wait for it.
    going: Option<(Arc<Account>, Instant)>,
    /// Whose program was told to stop first since the process came past the mark.
    first: Option<u32>,
}

static BOUND: Mutex<Option<Bound>> = Mutex::new(None);
/// Whether there is one, without the lock.
static IS_BOUND: AtomicBool = AtomicBool::new(false);
static PAST: Mutex<Option<Past>> = Mutex::new(None);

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
        going: None,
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

/// The part of one program. Goes when its isolate is gone, and not before: until then it has its memory.
pub(crate) struct Allowed(usize);

impl Allowed {
    pub(crate) fn new(bytes: usize) -> Self {
        ALLOWED.fetch_add(bytes, Ordering::Relaxed);
        Self(bytes)
    }
}

impl Drop for Allowed {
    fn drop(&mut self) {
        ALLOWED.fetch_sub(self.0, Ordering::Relaxed);
    }
}

/// Large blocks of the process that are on no program's account, and what is mapped of shared bytes.
static OURS: AtomicIsize = AtomicIsize::new(0);

/// Memory that no program is charged for, for as long as this lives. As much as it can become: a program that writes to
/// shared bytes gets its own copy of each page.
pub(crate) struct Known(usize);

impl Known {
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

/// Of smaller ones there are not enough to matter.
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

/// What the process may have and we know why, but for buffers.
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
    /// The program that is furthest above has to stop.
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

    /// What follows from it.
    fn step(&mut self, excess: isize, now: Instant) -> (Step, Instant) {
        if excess <= 0 {
            self.is_past = false;
            self.steps = 0;
            self.going = None;
            self.first = None;
            let next = if excess > -NOT_FAR { SOON } else { EVERY };
            return (Step::Nothing, now + next);
        }
        let is_going =
            |(account, until): &(Arc<Account>, Instant)| !account.is_closed() && now < *until;
        if !std::mem::replace(&mut self.is_past, true) || self.going.as_ref().is_some_and(is_going)
        {
            return (Step::Nothing, now + AGAIN);
        }
        // What the last one has given back shows at the next look.
        if self.going.take().is_some() {
            self.is_past = false;
            return (Step::Nothing, now + AGAIN);
        }
        self.steps += 1;
        let step = if self.steps > STEPS {
            Step::All
        } else {
            Step::One
        };
        (step, now + AGAIN)
    }

    fn told(&mut self, account: &Arc<Account>, now: Instant) {
        self.going = Some((account.clone(), now + GONE_WITHIN));
        self.first.get_or_insert(account.tenant());
    }
}

/// Looks if it is time to. While programs run, on the thread of the watchdog and without its lock: `held` asks
/// the system. Says what to do and when to look again; `None` without a bound.
pub(crate) fn look(now: Instant) -> Option<(Step, Instant)> {
    let mut bound = lock(&BOUND);
    let bound = bound.as_mut()?;
    if let Some(next) = bound.next.filter(|next| now < *next) {
        return Some((Step::Nothing, next));
    }
    let excess = match bound.excess() {
        Ok(excess) => excess,
        Err(error) => engine::die(format_args!(
            "the system does not say how much memory the process has: {error}"
        )),
    };
    let (step, next) = bound.step(excess, now);
    bound.next = Some(next);
    Some((step, next))
}

/// Tells the one program to stop that is [`furthest_above`]. False if there is none.
pub(crate) fn stop_one(running: &[&Arc<Account>], now: Instant) -> bool {
    let past = lock(&PAST);
    let none = Past::default();
    let Some(goes) = furthest_above(past.as_ref().unwrap_or(&none), running) else {
        return false;
    };
    goes.stop_for_all();
    if let Some(bound) = &mut *lock(&BOUND) {
        bound.told(goes, now);
    }
    true
}

/// Tells all to stop. Returns the tenant to name for it: whose program had to go first, for it was the furthest above its
/// part. If there was none, the one that has let go the most, of those that are there.
pub(crate) fn stop_all(running: &[&Arc<Account>]) -> Option<u32> {
    for account in running {
        account.stop_for_all();
    }
    let first = lock(&BOUND).as_ref().and_then(|bound| bound.first);
    first.or_else(|| {
        let programs: Vec<_> = running
            .iter()
            .map(|account| (account.tenant(), &account.holes))
            .collect();
        let past = lock(&PAST);
        malloc::most(past.as_ref().unwrap_or(&Past::default()).let_go(&programs))
    })
}

/// The program to stop first. What a tenant is above its part is what lies between the blocks its programs hold,
/// see [`Past::made`], with their buffers, less their `array_buffer_bytes`. Of its programs the one that keeps most of it.
fn furthest_above<'a>(past: &Past, running: &[&'a Arc<Account>]) -> Option<&'a Arc<Account>> {
    let programs: Vec<_> = running
        .iter()
        .map(|account| (account.tenant(), &account.holes))
        .collect();
    let made = past.made(&programs);
    let mut tenants: HashMap<u32, isize> = HashMap::new();
    for (account, made) in running.iter().zip(&made) {
        let (used, limit) = account.buffers();
        *tenants
            .entry(account.tenant())
            .or_insert(made.by_tenant.cast_signed()) += used.cast_signed() - limit.cast_signed();
    }
    let candidates = running
        .iter()
        .zip(&made)
        .filter(|(account, _)| !account.is_over() && tenants[&account.tenant()] > 0);
    let furthest = candidates.max_by_key(|(account, made)| {
        let tenant = account.tenant();
        (
            tenants[&tenant],
            tenant,
            made.by_program,
            account.buffers().0,
        )
    });
    furthest.map(|(account, _)| *account)
}

/// The program of `account` runs no more; `others` are the accounts of all that do.
pub(crate) fn ended<'a>(account: &Account, others: impl Iterator<Item = &'a Account>) {
    if !IS_BOUND.load(Ordering::Acquire) {
        return;
    }
    let tenant = account.tenant();
    let of_tenant = others
        .filter(|other| other.tenant() == tenant)
        .map(|other| &other.holes);
    lock(&PAST)
        .get_or_insert_default()
        .end(tenant, &account.holes, of_tenant);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bound() -> Bound {
        Bound {
            ask: Box::new(|| Ok(0)),
            mark: MARK.cast_signed(),
            next: None,
            is_past: false,
            steps: 0,
            going: None,
            first: None,
        }
    }

    #[test]
    fn nobody_goes_for_one_look() {
        let mut bound = bound();
        let now = Instant::now();
        assert_eq!(bound.step(-NOT_FAR, now), (Step::Nothing, now + EVERY));
        assert_eq!(bound.step(0, now), (Step::Nothing, now + SOON));
        assert_eq!(bound.step(1, now), (Step::Nothing, now + AGAIN));
        assert_eq!(bound.step(0, now).0, Step::Nothing);
        assert_eq!(bound.step(1, now).0, Step::Nothing);
        assert_eq!(bound.step(1, now).0, Step::One);
    }

    #[test]
    fn a_step_waits_until_the_last_one_is_gone_and_after_the_last_step_all_go() {
        let mut bound = bound();
        let mut now = Instant::now();
        bound.step(1, now);
        for _ in 0..STEPS {
            assert_eq!(bound.step(1, now).0, Step::One);
            bound.told(&Arc::default(), now);
            assert_eq!(bound.step(1, now + GONE_WITHIN / 2).0, Step::Nothing);
            now += GONE_WITHIN;
            // It is not gone, and the next one is not kept waiting. But first two looks again.
            assert_eq!(bound.step(1, now).0, Step::Nothing);
            assert_eq!(bound.step(1, now).0, Step::Nothing);
        }
        assert_eq!(bound.step(1, now).0, Step::All);
        // Below the mark once, and it begins anew.
        bound.step(-1, now);
        bound.step(1, now);
        assert_eq!(bound.step(1, now).0, Step::One);
    }

    /// It may be gone when all have to go, and the others would be named for it.
    #[test]
    fn who_went_first_is_remembered_until_the_process_fits() {
        let mut bound = bound();
        let now = Instant::now();
        bound.told(&Arc::new(Account::of(7)), now);
        bound.told(&Arc::new(Account::of(8)), now);
        bound.step(1, now);
        assert_eq!(bound.first, Some(7));
        bound.step(0, now);
        assert_eq!(bound.first, None);
    }
}
