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
//! **What programs leave that are gone** cannot be given back by anybody. If that is much and it is not far to the mark, the
//! process takes no more runs, and those that are there go on: as for [what they leave of blocks](malloc::too_much_left).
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

use crate::holes::{self, Past, Picture};
use crate::malloc::{self, Account, Block};
use crate::{engine, heap, pages, threads};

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

/// Who went first is remembered until the process has fitted for so long. Threads empty their caches within it after the last
/// program, and less is allowed then: that can be too much again, and is still the same one's doing.
const REMEMBERED: Duration = threads::IDLE_AFTER.saturating_mul(2);

/// How many programs are stopped one by one: as many as a tenant has by default.
const STEPS: usize = 8;

/// If nobody is above its part, only a tenant that has let go more than this can have to give a program. Compiling and
/// the like let go of less.
const MUCH: usize = 16 * MIB;

/// What may come on top while a program is on its way out, before the next one goes. A tenant whose programs end again and
/// again, or do not hear, can keep the process past the mark by all of these together, and by no more: 960 MiB. Less
/// once two had to go, which is no accident any more.
const fn more_meanwhile(steps: usize) -> isize {
    if steps < 2 { NOT_FAR } else { NOT_FAR / 4 }
}

/// More than this between blocks that ended programs have left is a reason to replace the process, as it is with the blocks.
const MOST_LEFT: usize = 256 * MIB;
/// Fewer bytes than this in blocks cannot keep so much: the smallest have 16.
const KEEPS_THE_MOST: usize = MOST_LEFT / holes::RUN * 16;
/// How often a [`Picture`] is drawn only to see what is left: it takes some milliseconds.
const SELDOM: Duration = Duration::from_secs(1);

type Ask = Box<dyn FnMut() -> io::Result<u64> + Send>;

struct Bound {
    ask: Ask,
    mark: isize,
    next: Option<Instant>,
    /// The last look was past the mark too, and was not put off because somebody is on its way out. A step begins anew.
    is_past: bool,
    steps: usize,
    /// The least that the process was past the mark, since the last step if there was one.
    least: isize,
    /// Whose program was the first that had to stop since the process came past the mark, of those tenants of which we know that
    /// they have filled it. Forgotten when the process has fitted for as long as [`REMEMBERED`].
    first: Option<u32>,
    /// The process has fitted since that one had to stop. If it is too much again, somebody else may have done it.
    is_first_of_before: bool,
    /// The first look that found nothing too much, of those without a break until now.
    fits_since: Option<Instant>,
    /// What is only allowed and not counted: buffers of programs, and what threads can keep. At the last look, and when
    /// [`least`](Self::least) began.
    allowance: isize,
    allowed_then: isize,
    /// It was said that the process takes no more runs.
    is_worn_out: bool,
    /// When a [`Picture`] was drawn last.
    drawn: Option<Instant>,
}

/// The programs whose isolates are there, whether they run or not: until an isolate is gone it has its memory.
#[derive(Default)]
struct Here {
    accounts: Vec<Arc<Account>>,
    /// Of each tenant that has a program here and had others before.
    past: HashMap<u32, Arc<Past>>,
    /// There was no program for a while, so nobody looked: what [`Bound`] knows is of others.
    was_empty: bool,
    /// How many are gone, of all.
    gone: usize,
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
/// swap. It is asked a few times a second while programs run, on the thread that also ends programs whose time is over. So it
/// must neither wait nor panic. If it fails, the process ends as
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
    *lock(&BOUND) = Some(Bound::new(Box::new(held), mark));
    IS_BOUND.store(true, Ordering::Release);
}

/// When to look for the first time after programs have begun to run.
pub(crate) fn first_look(now: Instant) -> Option<Instant> {
    IS_BOUND.load(Ordering::Acquire).then(|| now + EVERY)
}

/// The `array_buffer_bytes` of all isolates that are there.
static ALLOWED: AtomicUsize = AtomicUsize::new(0);

/// The part of one program. Goes when its isolate is gone, and not before.
///
/// An isolate that was [made ahead](crate::keep_a_spare) has none until a run takes it: it is no tenant's, and has next to
/// nothing but its heap, which counts as open like any other.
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
            let here = here.get_or_insert_default();
            here.was_empty |= here.accounts.is_empty();
            here.accounts.push(account.clone());
        });
        let account = account.clone();
        Self { account, bytes }
    }
}

/// The `array_buffer_bytes` of all isolates that are there, and whose they are.
#[cfg(test)]
pub(crate) fn who_is_here() -> (usize, Vec<Arc<Account>>) {
    let accounts = lock(&HERE)
        .as_ref()
        .map_or(Vec::new(), |here| here.accounts.clone());
    (ALLOWED.load(Ordering::Relaxed), accounts)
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
        let after = match NonNull::new(moved) {
            Some(moved) => ours(moved.as_ptr(), size),
            // The old one is still there, but it may be on another account now.
            None => ours(block, layout.size()),
        };
        count(after - before);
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
/// nobody knows of. The sum in docs/api.md has each heap with its limit, and says that they can have more open, up to 4 GiB.
fn explained() -> isize {
    // Machine code of JavaScript with the whole range it can fill: nobody counts yet how much of it is used.
    let sum = heap::heap_range().1
        + malloc::held_and_left()
        + malloc::caches()
        + pages::code_range()
        + pages::code_left();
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
    fn new(ask: Ask, mark: isize) -> Self {
        Self {
            ask,
            mark,
            next: None,
            is_past: false,
            steps: 0,
            least: isize::MAX,
            first: None,
            is_first_of_before: false,
            fits_since: None,
            allowance: 0,
            allowed_then: 0,
            is_worn_out: false,
            drawn: None,
        }
    }

    /// How far the process is past what it may have; less than 0 if it is not.
    fn excess(&mut self) -> io::Result<isize> {
        let may_have = || explained() + self.mark + ALLOWED.load(Ordering::Relaxed).cast_signed();
        // From before and after: what comes or goes in between must not look as if nobody knew of it.
        let before = may_have();
        let held = (self.ask)()?;
        let may_have = before.max(may_have());
        self.allowance = (malloc::caches() + ALLOWED.load(Ordering::Relaxed)).cast_signed();
        Ok(isize::try_from(held).unwrap_or(isize::MAX) - may_have)
    }

    /// What follows from it. `is_leaving`: a program is on its way out and has its memory still.
    fn step(&mut self, excess: isize, is_leaving: bool, now: Instant) -> (Step, Instant) {
        let (step, next) = self.next_step(excess, is_leaving, now);
        self.next = Some(next);
        (step, next)
    }

    fn next_step(&mut self, excess: isize, is_leaving: bool, now: Instant) -> (Step, Instant) {
        if excess <= 0 {
            let first = self.first;
            self.begins_anew();
            let since = *self.fits_since.get_or_insert(now);
            self.first = first.filter(|_| now < since + REMEMBERED);
            self.is_first_of_before = true;
            let next = if excess > -NOT_FAR { SOON } else { EVERY };
            return (Step::Nothing, now + next);
        }
        self.fits_since = None;
        if self.least == isize::MAX {
            self.allowed_then = self.allowance;
        }
        // By what is allowed now, and by what was at the beginning. Nothing comes on top if a program goes, whose memory goes
        // first and then its part, nor if another one begins and takes what it may.
        let by_then = excess + self.allowance - self.allowed_then;
        self.least = self.least.min(excess.max(by_then));
        let on_top = excess.min(by_then) - self.least;
        if is_leaving && on_top <= more_meanwhile(self.steps) {
            // What it gives back shows at the next look.
            self.is_past = false;
            return (Step::Nothing, now + AGAIN);
        }
        if !std::mem::replace(&mut self.is_past, true) {
            return (Step::Nothing, now + AGAIN);
        }
        self.steps += 1;
        self.least = isize::MAX;
        // Two looks before the next one too.
        self.is_past = false;
        let step = if self.steps > STEPS {
            Step::All
        } else {
            Step::One
        };
        (step, now + AGAIN)
    }

    fn begins_anew(&mut self) {
        self.is_past = false;
        self.steps = 0;
        self.least = isize::MAX;
        self.first = None;
    }

    /// The programs that were there are gone, and others have come. If nobody was there to look for a while, the last look
    /// says nothing. But whoever only runs short programs, one after the other, must not put the second look off for ever.
    fn has_others(&mut self, now: Instant) {
        let was_past = self.is_past && self.next.is_some_and(|next| now < next + EVERY);
        self.begins_anew();
        self.is_past = was_past;
    }

    /// Whether a [`Picture`] is needed now: if a step can follow from this look, and now and then if it is not far to the mark
    /// and ended programs can have left much.
    fn has_to_draw(&mut self, excess: isize, left: usize, now: Instant) -> bool {
        let is_time = self.drawn.is_none_or(|last| now >= last + SELDOM);
        let may_wear_out = self.may_wear_out(excess) && left >= KEEPS_THE_MOST;
        let has_to = excess > 0 && self.is_past || may_wear_out && is_time;
        if has_to {
            self.drawn = Some(now);
        }
        has_to
    }

    fn may_wear_out(&self, excess: isize) -> bool {
        !self.is_worn_out && excess > -NOT_FAR
    }

    /// The tenant to name if the process shall take no more runs because of what ended programs have left. Once.
    fn wears_out(&mut self, excess: isize, picture: &Picture) -> Option<u32> {
        let left = picture
            .left()
            .filter(|left| left.bytes > MOST_LEFT as f64)?;
        if !self.may_wear_out(excess) {
            return None;
        }
        self.is_worn_out = true;
        Some(left.tenant)
    }

    /// Whom to name when all have to go. 0, which is none, if whoever has filled the process is not known: those that are left may
    /// only have the bad luck to keep a block in each page.
    fn who_filled_it(&self, picture: &Picture, room: isize) -> u32 {
        let left = || picture.left().filter(|left| left.most > half(room));
        (self.first.or_else(|| left().map(|left| left.tenant))).unwrap_or(0)
    }

    /// Which of `running` has to go. `None`: all have to. `room`: what may be there that nobody knows of.
    fn choose(
        &mut self,
        here: &Here,
        picture: &Picture,
        running: &[&Arc<Account>],
        room: isize,
    ) -> Option<Arc<Account>> {
        let (goes, is_known) = match here.furthest_above(picture, running) {
            Some(goes) => (goes, true),
            None => {
                let (goes, let_go) = here.most_let_go(picture, running)?;
                // One that has let go less can be an honest one, and somebody else has done it who is gone.
                (goes, let_go > half(room))
            }
        };
        if is_known && (self.first.is_none() || self.is_first_of_before) {
            self.first = Some(goes.tenant());
            self.is_first_of_before = false;
        }
        Some(goes)
    }
}

fn half(room: isize) -> f64 {
    room as f64 / 2.0
}

/// What a [`look`] has found.
pub(crate) enum Looked {
    /// It is not time to look before this.
    NotBefore(Instant),
    Found {
        /// How far the process is past what it may have.
        excess: isize,
        /// How many programs were gone before we asked. If there are more by now, the figure can be from before.
        gone: usize,
        /// If something may follow from it.
        picture: Option<Picture>,
    },
}

/// Looks if it is time to. While programs run, on the thread of the watchdog and without its lock: `held` asks
/// the system. `None` without a bound.
pub(crate) fn look(now: Instant) -> Option<Looked> {
    let mut bound = lock(&BOUND);
    let bound = bound.as_mut()?;
    if let Some(next) = bound.next.filter(|next| now < *next) {
        return Some(Looked::NotBefore(next));
    }
    let gone = lock(&HERE).as_ref().map_or(0, |here| here.gone);
    match bound.excess() {
        Ok(excess) => {
            let has_to = bound.has_to_draw(excess, malloc::left(), now);
            let picture = has_to.then(|| draw(|show| malloc::each_block(show)));
            Some(Looked::Found {
                excess,
                gone,
                picture,
            })
        }
        Err(error) => engine::die(format_args!(
            "the system does not say how much memory the process has: {error}"
        )),
    }
}

/// A [`Picture`] of now. Nobody waits for it but the watchdog: starts and ends need the lock, so it is free by then.
fn draw(blocks: impl FnOnce(&mut dyn FnMut(Block))) -> Picture {
    let (programs, past) = {
        let here = lock(&HERE);
        let here = here.as_ref();
        here.map_or_else(Default::default, |it| {
            (it.accounts.clone(), it.past.clone())
        })
    };
    Picture::draw(programs, &past, blocks)
}

/// The process takes no more runs.
#[derive(Clone, Copy)]
pub(crate) struct WornOut {
    /// The tenant to name for it, or 0.
    pub(crate) by: u32,
    /// All that run have to go too. That is left to whoever hears this.
    pub(crate) all_go: bool,
}

/// Does what has to happen then with the programs that are `running`, and says when to look again.
pub(crate) fn act(
    looked: Looked,
    running: &[&Arc<Account>],
    now: Instant,
) -> (Option<Instant>, Option<WornOut>) {
    let (excess, gone, picture) = match looked {
        Looked::NotBefore(next) => return (Some(next), None),
        Looked::Found {
            excess,
            gone,
            picture,
        } => (excess, gone, picture),
    };
    let mut bound = lock(&BOUND);
    let mut here = lock(&HERE);
    let (Some(bound), Some(here)) = (&mut *bound, &mut *here) else {
        return (None, None);
    };
    if running.is_empty() {
        return (None, None);
    }
    if std::mem::take(&mut here.was_empty) {
        bound.has_others(now);
    }
    let is_leaving = here.gone != gone || here.is_anybody_leaving();
    let (step, next) = bound.step(excess, is_leaving, now);
    // There is one before each step, see `has_to_draw`. It is never drawn here: starts and ends wait for these locks.
    let Some(picture) = picture else {
        return (Some(next), None);
    };
    let room = bound.mark + ALLOWED.load(Ordering::Relaxed).cast_signed();
    // Whoever is above its part is on its way out, all of it. What comes on top then comes from there, and it would not help if
    // somebody else had to go. The step counts all the same, so that this has an end.
    let waits = step == Step::One
        && here.furthest_above(&picture, running).is_none()
        && here.is_whoever_is_above_leaving(&picture);
    let goes = match step {
        Step::One if !waits => bound.choose(here, &picture, running, room),
        _ => None,
    };
    if let Some(goes) = &goes {
        goes.stop_for_all();
    }
    let all_go = step != Step::Nothing && goes.is_none() && !waits;
    let by = if all_go {
        bound.is_worn_out = true;
        Some(bound.who_filled_it(&picture, room))
    } else {
        bound.wears_out(excess, &picture)
    };
    (Some(next), by.map(|by| WornOut { by, all_go }))
}

impl Here {
    fn is_anybody_leaving(&self) -> bool {
        self.accounts.iter().any(|account| account.is_leaving())
    }

    /// The isolate of `account` is gone.
    fn is_gone(&mut self, account: &Arc<Account>) {
        self.accounts.retain(|other| !Arc::ptr_eq(other, account));
        self.gone += 1;
        let tenant = account.tenant();
        if self.accounts.iter().any(|other| other.tenant() == tenant) {
            self.past.entry(tenant).or_default().add(&account.holes);
        } else {
            // Nobody is left who could keep what they have filled.
            self.past.remove(&tenant);
        }
    }

    /// The program to stop first, of those `running` that do not stop yet. What a tenant is above its part is what it
    /// [keeps](holes::Made::keeps) between blocks, with the buffers of its programs, less their `array_buffer_bytes`. Of its
    /// programs the one that keeps most of it.
    fn furthest_above(&self, picture: &Picture, running: &[&Arc<Account>]) -> Option<Arc<Account>> {
        let tenants = self.above(picture);
        let candidates = self
            .accounts
            .iter()
            .filter(|account| tenants[&account.tenant()] > 0 && may_go(account, running));
        let furthest = candidates.max_by_key(|account| {
            let tenant = account.tenant();
            (
                tenants[&tenant],
                tenant,
                picture.of(account).keeps as usize,
                account.buffers().0,
            )
        });
        furthest.cloned()
    }

    /// How far each tenant is above its part.
    fn above(&self, picture: &Picture) -> HashMap<u32, isize> {
        let mut tenants: HashMap<u32, isize> = HashMap::new();
        for account in &self.accounts {
            let (used, limit) = account.buffers();
            let tenant = account.tenant();
            let above = tenants
                .entry(tenant)
                .or_insert_with(|| picture.of_tenant(tenant).keeps as isize);
            *above += used.cast_signed() - limit.cast_signed();
        }
        tenants
    }

    /// Whether a program is on its way out whose tenant is above its part.
    fn is_whoever_is_above_leaving(&self, picture: &Picture) -> bool {
        let tenants = self.above(picture);
        let mut accounts = self.accounts.iter();
        accounts.any(|account| account.is_leaving() && tenants[&account.tenant()] > 0)
    }

    /// Of the tenant that has [let go](holes::Made::let_go) the most, also by programs that are gone, the program that has. And
    /// how much that is.
    fn most_let_go(
        &self,
        picture: &Picture,
        running: &[&Arc<Account>],
    ) -> Option<(Arc<Account>, f64)> {
        let of = |account: &Arc<Account>| picture.of_tenant(account.tenant()).let_go;
        let candidates = self
            .accounts
            .iter()
            .filter(|account| of(account) > MUCH as f64 && may_go(account, running));
        let most = candidates.max_by_key(|account| {
            (
                of(account) as usize,
                account.tenant(),
                picture.of(account).let_go as usize,
            )
        });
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
    use crate::run::tests::is_alone;

    fn bound() -> Bound {
        Bound::new(Box::new(|| Ok(0)), MARK.cast_signed())
    }

    fn here<'a>(accounts: impl IntoIterator<Item = &'a (Arc<Account>, Held)>) -> Here {
        let accounts = accounts.into_iter().map(|it| it.0.clone()).collect();
        Here {
            accounts,
            ..Here::default()
        }
    }

    impl Here {
        /// With nothing left of others.
        fn picture(&self) -> Picture {
            Picture::draw(self.accounts.clone(), &self.past, |_| {})
        }

        /// As if all run that are there.
        fn furthest(&self) -> Option<Arc<Account>> {
            self.furthest_above(&self.picture(), &self.accounts.iter().collect::<Vec<_>>())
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
        assert_eq!(bound.next, Some(now + AGAIN));
    }

    #[test]
    fn two_looks_go_before_a_step_after_somebody_was_on_its_way_out() {
        let mut bound = bound();
        let mut step = |is_leaving| bound.step(1, is_leaving, Instant::now()).0;
        assert_eq!(step(false), Step::Nothing);
        assert_eq!(step(true), Step::Nothing);
        assert_eq!(step(false), Step::Nothing);
        assert_eq!(step(false), Step::One);
    }

    /// Between two programs there is none for a moment, or for long.
    #[test]
    fn what_is_known_of_others_is_forgotten_but_not_that_it_was_too_much_just_now() {
        let mut bound = bound();
        let now = Instant::now();
        let past = |bound: &mut Bound| {
            bound.first = Some(7);
            bound.steps = STEPS;
            assert_eq!(bound.step(1, false, now).0, Step::Nothing);
        };
        past(&mut bound);
        bound.has_others(now + AGAIN);
        assert_eq!((bound.first, bound.steps), (None, 0));
        // The second look, and a first step.
        assert_eq!(bound.step(1, false, now + AGAIN).0, Step::One);
        past(&mut bound);
        bound.has_others(now + 2 * EVERY);
        assert_eq!((bound.first, bound.steps), (None, 0));
        assert_eq!(bound.step(1, false, now + 2 * EVERY).0, Step::Nothing);
    }

    /// A program gives back its memory, and then what it was allowed goes too. That is nothing on top, and those that stay do not
    /// go for it. What really comes on top still counts.
    #[test]
    fn what_a_program_was_allowed_goes_with_it_and_nobody_else_does() {
        let mut bound = bound();
        let now = Instant::now();
        bound.steps = 2;
        bound.allowance = 500;
        let much = more_meanwhile(2);
        assert_eq!(bound.step(much, true, now).0, Step::Nothing);
        assert_eq!(bound.step(1, true, now).0, Step::Nothing);
        bound.allowance = 500 - 3 * much;
        for _ in 0..3 {
            assert_eq!(bound.step(1 + 4 * much, true, now).0, Step::Nothing);
        }
        assert_eq!(bound.step(2 + 4 * much, true, now).0, Step::Nothing);
        assert_eq!(bound.step(2 + 4 * much, true, now).0, Step::One);
    }

    /// Another one begins while somebody is on its way out, and takes what it may.
    #[test]
    fn nobody_goes_for_who_begins_meanwhile() {
        let mut bound = bound();
        let now = Instant::now();
        bound.steps = 2;
        let much = more_meanwhile(2);
        assert_eq!(bound.step(1, true, now).0, Step::Nothing);
        bound.allowance = 3 * much;
        for excess in [1 - 3 * much, 1, 1, 1 + much, 1 + much] {
            // It is still too much without the part of the new one.
            assert_eq!(bound.step(excess.max(1), true, now).0, Step::Nothing);
        }
        assert_eq!(bound.step(2 + much, true, now).0, Step::Nothing);
        assert_eq!(bound.step(2 + much, true, now).0, Step::One);
    }

    /// Whoever begins and ends programs all the time gets no more by it.
    #[test]
    fn what_comes_and_goes_does_not_hide_what_comes_on_top() {
        let mut bound = bound();
        let now = Instant::now();
        let much = more_meanwhile(0);
        let share = much / 2;
        bound.allowance = 10 * much;
        // It grows by a little each time, while one more is there for a moment.
        let grew = (1..100).find(|round| {
            let excess = much + round * much / 10;
            let mut step = |excess, allowance| {
                bound.allowance = allowance;
                bound.step(excess, true, now).0
            };
            step(excess, 10 * much) == Step::One
                || step(excess - share, 10 * much + share) == Step::One
                || step(excess, 10 * much) == Step::One
        });
        assert!(
            grew.is_some_and(|rounds| (11..=14).contains(&rounds)),
            "{grew:?}"
        );
    }

    fn found(excess: isize) -> Looked {
        let gone = lock(&HERE).as_ref().unwrap().gone;
        Looked::Found {
            excess,
            gone,
            picture: Some(draw(|show| malloc::each_block(show))),
        }
    }

    /// Two tenants: whatever the one has the watchdog read, programs of the other begin and end meanwhile, and take and free
    /// blocks, also one that is just being looked at.
    #[test]
    fn nobody_waits_while_a_picture_is_drawn() {
        const BLOCKS: usize = 100;
        /// All are counted.
        const SIZE: usize = 5000;
        if !is_alone("process::tests::nobody_waits_while_a_picture_is_drawn") {
            return;
        }
        fn take() -> Vec<usize> {
            // SAFETY: plain use of `malloc`.
            let take = |_| unsafe { libc::malloc(SIZE) }.expose_provenance();
            (0..BLOCKS).map(take).collect()
        }
        fn give(block: usize) {
            // SAFETY: `take` got it, and nobody else frees it.
            unsafe { libc::free(std::ptr::with_exposed_provenance_mut(block)) };
        }
        assert!(malloc::install());
        let hostile = program(1, 128, 120, 60);
        let _is_here = Allowed::new(&hostile.0, 0);
        let honest = Arc::new(Account::of(2));
        let mut blocks = {
            let _owner = malloc::Owner::enter(honest.clone());
            take()
        };
        let mut met = 0;
        let picture = draw(|show| {
            malloc::each_block(&mut |block| {
                let address = block.address;
                show(block);
                let Some(at) = blocks.iter().position(|other| *other == address) else {
                    return;
                };
                blocks.swap_remove(at);
                met += 1;
                let (says, hears) = std::sync::mpsc::channel();
                let honest = honest.clone();
                std::thread::spawn(move || {
                    let is_here = Allowed::new(&honest, 0);
                    give(address);
                    let _owner = malloc::Owner::enter(honest);
                    take().into_iter().for_each(give);
                    drop(is_here);
                    says.send(()).unwrap();
                });
                let is_done = hears.recv_timeout(Duration::from_secs(60));
                is_done.expect("the other tenant waits for the picture");
            });
        });
        assert_eq!(met, BLOCKS);
        assert!(picture.of(&hostile.0).keeps > 0.0);
    }

    /// Whatever a tenant does, there is no picture at two looks one after the other:
    /// one look finds it too much, and the next one draws.
    #[test]
    fn a_tenant_can_have_a_picture_drawn_at_every_other_look_at_most() {
        // Each bit: whether a program is on its way out at that look, and whether much has come on top.
        for pattern in 0..1_u32 << 16 {
            let (mut bound, now) = (bound(), Instant::now());
            let (mut was_drawn, mut excess) = (false, 1);
            for look in 0..8 {
                let bits = pattern >> (2 * look);
                excess += isize::from(bits & 2 > 0) * 2 * NOT_FAR;
                let is_drawn = bound.has_to_draw(excess, 0, now);
                assert!(!(was_drawn && is_drawn), "{pattern:b} at look {look}");
                was_drawn = is_drawn;
                bound.step(excess, bits & 1 > 0, now);
            }
        }
    }

    /// The system was asked while it was there, and it is gone before somebody acts on the answer.
    #[test]
    fn nobody_goes_for_who_is_gone_since_we_asked() {
        if !is_alone("process::tests::nobody_goes_for_who_is_gone_since_we_asked") {
            return;
        }
        bound_process_at(0, || Ok(0));
        let honest = program(1, 128, 120, 60);
        let _is_here = Allowed::new(&honest.0, 0);
        let goes = program(2, 128, 1, 1);
        let is_here = Allowed::new(&goes.0, 0);
        let excess = 100 * MIB.cast_signed();
        let look = |looked| act(looked, &[&honest.0], Instant::now()).1.is_some();
        assert!(!look(found(excess)));
        let looked = found(excess);
        drop(is_here);
        assert!(!look(looked) && !honest.0.is_leaving());
        // If it is too much without that one, somebody has to go.
        assert!(!look(found(excess)));
        assert!(!look(found(excess)) && honest.0.is_leaving());
    }

    /// Those that have filled the process are told to stop, and one of them takes more until it hears it. That is no reason to
    /// stop another tenant's program, which would not help. But it does not go on for ever.
    #[test]
    fn nobody_goes_in_place_of_who_is_on_its_way_out() {
        if !is_alone("process::tests::nobody_goes_in_place_of_who_is_on_its_way_out") {
            return;
        }
        bound_process_at(0, || Ok(0));
        let hostile = program(1, 10, 100, 10);
        // It is within its part, and has let go enough to be chosen if nobody is above.
        let honest = program(2, 128, 120, 60);
        let _are_here = [&hostile, &honest].map(|it| Allowed::new(&it.0, 0));
        hostile.0.stop_for_all();
        let mut steps = Vec::new();
        for look in 1..100 {
            let looked = found(look * 1024 * MIB.cast_signed());
            let (_, worn_out) = act(looked, &[&hostile.0, &honest.0], Instant::now());
            assert!(!honest.0.is_leaving(), "at look {look}");
            steps.push(lock(&BOUND).as_ref().unwrap().steps);
            if let Some(WornOut { by, all_go }) = worn_out {
                assert!(all_go);
                // It was stopped by hand here, so it is not known as the first.
                assert_eq!(by, 0);
                break;
            }
        }
        assert_eq!(steps.last(), Some(&(STEPS + 1)), "{steps:?}");
    }

    /// Looks while more and more comes on top, until there is one step.
    fn take_a_step(running: &[&Arc<Account>]) -> Option<WornOut> {
        for look in 1..10 {
            let looked = found(look * 1024 * MIB.cast_signed());
            let (_, worn_out) = act(looked, running, Instant::now());
            if lock(&BOUND).as_ref().unwrap().steps > 0 {
                return worn_out;
            }
        }
        panic!("no step");
    }

    /// Or a hostile one could have a small program stopped, or wait for one of another tenant, and be safe meanwhile.
    #[test]
    fn who_is_on_its_way_out_within_its_part_protects_nobody() {
        if !is_alone("process::tests::who_is_on_its_way_out_within_its_part_protects_nobody") {
            return;
        }
        bound_process_at(0, || Ok(0));
        let leaves = program(1, 128, 20, 10);
        let has_let_go = program(2, 128, 120, 60);
        let _are_here = [&leaves, &has_let_go].map(|it| Allowed::new(&it.0, 0));
        leaves.0.stop_for_all();
        assert!(take_a_step(&[&leaves.0, &has_let_go.0]).is_none());
        assert!(has_let_go.0.is_leaving());
    }

    /// Two hostile tenants: the one that is on its way out is no shelter for the other.
    #[test]
    fn who_is_above_its_part_goes_though_another_one_is_on_its_way_out() {
        if !is_alone(
            "process::tests::who_is_above_its_part_goes_though_another_one_is_on_its_way_out",
        ) {
            return;
        }
        bound_process_at(0, || Ok(0));
        let leaves = program(1, 10, 100, 10);
        let runs = program(2, 10, 60, 10);
        let honest = program(3, 128, 120, 60);
        let _are_here = [&leaves, &runs, &honest].map(|it| Allowed::new(&it.0, 0));
        leaves.0.stop_for_all();
        assert!(take_a_step(&[&leaves.0, &runs.0, &honest.0]).is_none());
        assert!(runs.0.is_leaving());
        assert!(!honest.0.is_leaving());
    }

    /// What is known of the first one to go is forgotten when the process was empty, and only then.
    #[test]
    fn whoever_acts_knows_that_the_process_was_empty() {
        if !is_alone("process::tests::whoever_acts_knows_that_the_process_was_empty") {
            return;
        }
        bound_process_at(0, || Ok(0));
        let first_after_a_look = |account: &Arc<Account>| {
            {
                let mut bound = lock(&BOUND);
                let bound = bound.as_mut().unwrap();
                bound.first = Some(7);
                // The next look is a first one, and nobody has to go.
                bound.is_past = false;
            }
            act(found(1), &[account], Instant::now());
            lock(&BOUND).as_ref().unwrap().first
        };
        let [one, other] = [1, 2].map(|tenant| program(tenant, 128, 0, 0).0);
        let one_is_here = Allowed::new(&one, 128 * MIB);
        assert_eq!(first_after_a_look(&one), None);
        let other_is_here = Allowed::new(&other, 128 * MIB);
        assert_eq!(first_after_a_look(&one), Some(7));
        drop(one_is_here);
        assert_eq!(first_after_a_look(&other), Some(7));
        drop(other_is_here);
        let _comes_again = Allowed::new(&one, 128 * MIB);
        assert_eq!(first_after_a_look(&one), None);
    }

    /// Nobody has to go for what ended programs have left in V8: that is known, and counts elsewhere.
    #[test]
    fn what_is_left_in_v8_is_explained() {
        if !is_alone("process::tests::what_is_left_in_v8_is_explained") {
            return;
        }
        let before = explained();
        malloc::pretend_left(100 * MIB);
        assert_eq!(explained() - before, 100 * MIB.cast_signed());
        pages::pretend_code_left(50 * MIB);
        assert_eq!(explained() - before, 150 * MIB.cast_signed());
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
        // When it fits, that is forgotten.
        step(1);
        step(0);
        for _ in 0..3 {
            assert_eq!(step(2 + NOT_FAR), Step::Nothing);
        }
    }

    #[test]
    fn two_looks_go_before_each_step() {
        let mut bound = bound();
        let now = Instant::now();
        for _ in 0..STEPS {
            assert_eq!(bound.step(1, false, now).0, Step::Nothing);
            assert_eq!(bound.step(1, false, now).0, Step::One);
        }
    }

    /// The figure of docs/api.md under "Placement".
    #[test]
    fn whoever_leaves_again_and_again_keeps_the_process_past_the_mark_by_less_than_1_gib() {
        let mut bound = bound();
        let now = Instant::now();
        let mut excess = 1;
        // Three looks for each step at most, and it has all of them.
        let all_go = (0..3 * STEPS + 3).any(|_| {
            let step = bound.step(excess, true, now).0;
            if step == Step::Nothing && !bound.is_past {
                // As much as goes without a step, and one byte.
                excess = bound.least + more_meanwhile(bound.steps) + 1;
            }
            step == Step::All
        });
        assert!(all_go && excess < 1024 * MIB.cast_signed(), "{excess}");
    }

    /// It is gone when all have to go, and nobody else is named for it.
    #[test]
    fn who_went_first_is_remembered_until_the_process_has_fitted_for_a_while() {
        let mut bound = bound();
        let now = Instant::now();
        for tenant in [7, 8] {
            let program = program(tenant, 10, 200, 10);
            let here = here([&program]);
            let goes = bound.choose(&here, &here.picture(), &[&program.0], ROOM);
            assert_eq!(goes.unwrap().tenant(), tenant);
        }
        bound.step(1, false, now);
        assert_eq!(bound.first, Some(7));
        // When a thread empties its cache, less is allowed. So it can be too much again.
        for (excess, after) in [(0, 0), (0, 1), (1, 2), (0, 3), (0, 4)] {
            bound.step(excess, false, now + Duration::from_secs(after));
            assert_eq!((bound.first, bound.steps), (Some(7), 0), "{after}");
        }
        bound.step(0, false, now + Duration::from_secs(5));
        assert_eq!(bound.first, None);
    }

    #[test]
    fn if_nobody_is_above_its_part_it_is_who_has_let_go_much() {
        let programs = [
            program(1, 128, 120, 0),
            program(1, 128, 60, 0),
            program(3, 128, 15, 0),
            // It has a block in each place where the others have let go.
            program(2, 128, 30, 30),
        ];
        let [first, second, _, keeps] = &programs;
        for (area, mib) in [120, 60, 15].into_iter().enumerate() {
            (0..mib * MIB / holes::RUN)
                .for_each(|n| keeps.0.holes.add(area * AREA + n * holes::RUN, 1000, 1000));
        }
        let here = here(&programs);
        let picture = here.picture();
        let running: Vec<_> = programs.iter().map(|it| &it.0).collect();
        let mut bound = bound();
        for expected in [first, second] {
            assert!(here.furthest_above(&picture, &running).is_none());
            let goes = bound
                .choose(&here, &picture, &running, 300 * MIB.cast_signed())
                .unwrap();
            assert!(Arc::ptr_eq(&goes, &expected.0));
            goes.stop_for_all();
        }
        // The one that keeps may not know what it does. Nobody is named for it who has not gone.
        assert!(bound.choose(&here, &picture, &running, ROOM).is_none());
        assert_eq!(bound.first, Some(1));
    }

    /// It has dropped much, as a program may that works. Somebody else has filled the process and is gone.
    #[test]
    fn who_has_let_go_less_than_half_is_not_named() {
        let honest = program(1, 128, 120, 20);
        let mut bound = bound();
        let here = here([&honest]);
        let goes = bound.choose(&here, &here.picture(), &[&honest.0], ROOM);
        assert_eq!(goes.unwrap().tenant(), 1);
        assert_eq!(bound.first, None);
    }

    /// Programs that are gone have left a block in each place of so many MiB, by tenant.
    fn left(by: &[(u32, usize)]) -> Picture {
        Picture::draw(Vec::new(), &HashMap::new(), |show| {
            for (area, (tenant, mib)) in by.iter().enumerate() {
                for n in 0..mib * MIB / holes::RUN {
                    show(malloc::Block {
                        address: area * AREA + n * holes::RUN,
                        size: 5000,
                        bytes: 5000,
                        tenant: *tenant,
                        is_closed: true,
                    });
                }
            }
        })
    }

    #[test]
    fn a_process_wears_out_when_gone_programs_have_left_much_and_it_is_near_the_mark() {
        let mut bound = bound();
        assert_eq!(bound.wears_out(0, &left(&[(1, 200)])), None);
        let much = left(&[(1, 200), (2, 120)]);
        assert_eq!(bound.wears_out(-NOT_FAR, &much), None);
        assert_eq!(bound.wears_out(1 - NOT_FAR, &much), Some(1));
        assert_eq!(bound.wears_out(1, &much), None, "said once");
    }

    #[test]
    fn who_has_filled_the_process_is_named_though_it_is_gone() {
        let mut bound = bound();
        let much = left(&[(1, 200)]);
        assert_eq!(bound.who_filled_it(&much, ROOM), 0, "less than half");
        let much = left(&[(1, 200), (2, 300)]);
        assert_eq!(bound.who_filled_it(&much, ROOM), 2);
        bound.first = Some(3);
        assert_eq!(bound.who_filled_it(&much, ROOM), 3);
    }

    /// It takes long, so it is not at each look. But there is one whenever a step follows.
    #[test]
    fn a_picture_is_drawn_before_each_step_and_now_and_then_near_the_mark() {
        let (mut bound, now) = (bound(), Instant::now());
        let mut steps = 0;
        let leaves = [
            false, false, false, true, true, false, false, true, true, true,
        ];
        for (look, is_leaving) in leaves.into_iter().cycle().take(100).enumerate() {
            // From time to time much comes on top.
            let excess = 1 + (look / 8).cast_signed() * NOT_FAR;
            let is_drawn = bound.has_to_draw(excess, 0, now);
            let step = bound.step(excess, is_leaving, now).0;
            assert!(is_drawn || step == Step::Nothing, "{look}");
            steps += u32::from(step != Step::Nothing);
        }
        assert!(steps > 10);

        let mut bound = Bound::new(Box::new(|| Ok(0)), 0);
        let mut has_to = |excess, left, after| {
            bound.has_to_draw(excess, left, now + Duration::from_millis(after))
        };
        assert!(!has_to(-NOT_FAR, usize::MAX, 0), "far from the mark");
        assert!(!has_to(0, KEEPS_THE_MOST - 1, 0), "too little is left");
        assert!(has_to(0, KEEPS_THE_MOST, 0));
        assert!(!has_to(0, KEEPS_THE_MOST, 999));
        assert!(has_to(0, KEEPS_THE_MOST, 1000));
        bound.is_worn_out = true;
        assert!(!bound.has_to_draw(0, usize::MAX, now + 2 * SELDOM));
    }

    /// It has gone, and the process has fitted. A moment later somebody else fills it, and nobody is to be named for what another
    /// one has done. If it is not known who, it can still be the first one's doing.
    #[test]
    fn who_goes_first_the_next_time_is_named_then() {
        let mut bound = bound();
        let now = Instant::now();
        let little = program(9, 128, 120, 20);
        for (goes, named) in [(7, 7), (0, 7), (8, 8), (9, 8), (6, 6)] {
            let program = program(goes, 10, 200, 10);
            let of = if goes == 0 { &little } else { &program };
            let here = here([of]);
            bound.step(1, false, now);
            assert_eq!(bound.step(1, false, now).0, Step::One);
            bound
                .choose(&here, &here.picture(), &[&of.0], ROOM)
                .unwrap();
            assert_eq!(bound.first, Some(named), "{goes}");
            if goes != 8 {
                assert_eq!(bound.step(0, false, now).0, Step::Nothing);
            }
        }
    }

    /// Else what a program was allowed would look like memory on top when both go.
    #[test]
    fn each_look_reads_what_is_allowed() {
        if !is_alone("process::tests::each_look_reads_what_is_allowed") {
            return;
        }
        let mut bound = bound();
        let mut allowance = || {
            bound.excess().unwrap();
            bound.allowance
        };
        let before = allowance();
        let is_here = Allowed::new(&Arc::new(Account::of(1)), 5 * MIB);
        assert_eq!(allowance() - before, 5 * MIB.cast_signed());
        drop(is_here);
        assert_eq!(allowance(), before);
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
        let goes = here.furthest_above(&here.picture(), &running).unwrap();
        assert!(Arc::ptr_eq(&goes, &runs.0));
    }

    /// Each program of a test has its blocks in areas of its own, and there are 16 of them.
    const AREA: usize = 256 * MIB;

    fn next_area() -> usize {
        thread_local! {
            static NEXT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        }
        let area = NEXT.get();
        NEXT.set(area + 1);
        area * AREA
    }

    /// Takes `takes` MiB in blocks of `size` and lets go of all but `keeps` MiB, which lie evenly between them.
    fn work(account: &Account, size: usize, takes: usize, keeps: usize) {
        let (area, blocks) = (next_area(), takes * MIB / size);
        (0..blocks).for_each(|n| account.holes.add(area + n * size, size, size));
        for n in (0..blocks).filter(|n| n * keeps / takes == (n + 1) * keeps / takes) {
            account.holes.take_off(area + n * size, size, size);
        }
    }

    /// A program with `limit` for its buffers that has done this [work] with 1000 bytes in each.
    fn program(tenant: u32, limit: usize, takes: usize, keeps: usize) -> (Arc<Account>, Held) {
        let account = Arc::new(Account::of(tenant));
        let budget = Budget::new(limit * MIB);
        budget.belongs_to(&account);
        work(&account, 1000, takes, keeps);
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
                work(account, size, 100, 2);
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
            let (short, area) = (Arc::new(Account::of(2)), next_area());
            here.accounts.push(short.clone());
            let its = || (0..60 * MIB / size).map(|n| area + n * size);
            its().for_each(|block| short.holes.add(block, size, size));
            let others = its().step_by(holes::RUN / size);
            others.for_each(|block| keeps.0.holes.add(block, size, size));
            its().for_each(|block| short.holes.take_off(block, size, size));
            here.is_gone(&short);
        }
        assert_eq!(here.furthest().unwrap().tenant(), 2);
    }
}
