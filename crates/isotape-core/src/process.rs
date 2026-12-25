//! What the whole process takes, as the system sees it.
//!
//! Every program has bounds for its heap, its buffers and what V8 takes for it from `malloc`. Their sum says too little:
//! `malloc` gives pages back only when no block in them is in use, so a program that takes many buffers and keeps one in each
//! page makes the process hold ten times what is counted. Only the system knows of that memory, so we ask it.
//!
//! **The rule.** What the process has, less what we can explain ([`explained`]), is at most [`MARK`] and the
//! most that the `array_buffer_bytes` of all programs came to since there was none. Buffers are not among what is explained: they are what
//! that part is for. So a program may leave holes where it has had buffers, as an honest cache does that has become
//! small, and all together stay within what their limits add up to.
//!
//! **Nobody is accused.** Programs share the pages of `malloc`, so there is no saying whose a hole is: one takes and lets go,
//! another keeps the block between, and neither may know. A guess would stop an honest one sooner or later. So [among
//! strangers](crate::Program::among_strangers) nobody is chosen. If it is not far to the bound, the process takes no more
//! runs, and those that are there go on. Past it all have to stop, with a limit of its own: the service then gives each of
//! their tenants processes of its own for a while.
//!
//! If all are of one tenant, it does not matter whom we stop, so one goes at a time, whoever has let go of the most bytes. After
//! [`STEPS`] of them, or if there is only one, all go, and the process takes no more runs.
//!
//! **Whoever is on its way out** gives back what it has. Until then nobody else has to go: if it does not hear that it has to
//! stop, the process ends a little later. It goes on only if [much](MEANWHILE) comes on top meanwhile, or if that [takes too
//! long](PATIENCE): there can always be somebody on its way out.
//!
//! The watchdog looks, so the process can pass the bound by what programs take between two looks and until they have
//! stopped.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::allocator::Budget;
use crate::malloc::{self, Account};
use crate::{engine, heap, pages};

const MIB: usize = 1024 * 1024;

/// For what neither we nor a limit know of: V8's own tables, stacks, what `malloc` keeps for the next block. Twenty
/// programs at once that do much with `Intl`, regular expressions and buffers had up to 470 MiB of it, with the
/// holes of their buffers, which have a part of their own here.
const MARK: usize = 512 * MIB;

/// How often we look while programs run.
const EVERY: Duration = Duration::from_millis(250);
/// If it is not far to the bound any more.
const SOON: Duration = Duration::from_millis(50);
const NOT_FAR: isize = (MARK / 2).cast_signed();
/// Past the bound: memory comes and goes between one count and the next, so nothing happens for one look.
const AGAIN: Duration = Duration::from_millis(20);

/// How many programs of one tenant are stopped one by one: as many as it has by default.
const STEPS: usize = 8;

/// What may come on top while a program is on its way out, before others go for it.
const MEANWHILE: isize = NOT_FAR;

/// How long others wait for programs on their way out while the process is past its bound. After that they go too, whoever
/// leaves: programs that end one after the other could keep it there else. A program that does not hear that it has to stop takes
/// the process with it before that.
const PATIENCE: Duration = Duration::from_secs(12);

type Ask = Box<dyn FnMut() -> io::Result<u64> + Send>;

struct Bound {
    ask: Ask,
    mark: isize,
    /// When to look again.
    next: Option<Instant>,
    /// What the last look has found.
    was: Where,
    /// How many programs had to stop one by one since the process came past the bound.
    steps: usize,
    /// The least that was found since then.
    least: Option<Found>,
    /// When that was.
    since: Option<Instant>,
    /// It was said that the process takes no more runs.
    is_worn_out: bool,
}

/// How far the process is from its bound.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Where {
    Far,
    Near,
    Past,
}

/// What a look has found.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Found {
    /// How far the process is past what it may have; less than 0 if it is not.
    excess: isize,
    /// The same if nothing were [allowed](Bound::ask_how_much) for programs that are there.
    unexplained: isize,
}

impl Found {
    /// What has come on top since `least`. A program that goes gives back its memory first, and then what its thread could keep goes
    /// too, and with the last one what all were allowed: that is nothing on top. Nor is what a new one takes of what it may.
    fn on_top_of(self, least: Self) -> isize {
        (self.excess - least.excess).min(self.unexplained - least.unexplained)
    }

    fn least(self, other: Self) -> Self {
        Self {
            excess: self.excess.min(other.excess),
            unexplained: self.unexplained.min(other.unexplained),
        }
    }
}

/// A program whose isolate is there, whether it runs or not: until the isolate is gone it has its memory.
struct Program {
    account: Arc<Account>,
    buffers: Arc<Budget>,
    /// Its end was said, so another one may run in its place already.
    has_ended: bool,
}

impl Program {
    /// Its `array_buffer_bytes`. Those can be any number, and here they are added up: a limit above 1 TiB is none.
    fn may_have(&self) -> usize {
        self.buffers.limit().min(1 << 40)
    }
}

#[derive(Default)]
struct Here {
    programs: Vec<Program>,
    /// How many are gone, of all.
    gone: usize,
    /// The `array_buffer_bytes` of all whose end was not said.
    allowed: usize,
}

static BOUND: Mutex<Option<Bound>> = Mutex::new(None);
/// Whether there is one, without the lock.
static IS_BOUND: AtomicBool = AtomicBool::new(false);
/// Taken after [`BOUND`], if both are.
static HERE: Mutex<Here> = Mutex::new(Here {
    programs: Vec::new(),
    gone: 0,
    allowed: 0,
});

/// See [`heap::get_ready`]: the end of a run whose thread is lost takes this lock.
pub(crate) fn get_ready() {
    drop(lock(&HERE));
}

fn lock<T>(of: &'static Mutex<T>) -> MutexGuard<'static, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Bounds what the whole process takes. `held` says how much that is, in bytes: private memory, also what is in
/// swap. It is asked a few times a second while programs run, on the thread that also ends programs whose time is over. So it
/// must neither wait nor panic. If it fails, the process ends as
/// [`start_v8`](crate::start_v8) says.
///
/// All programs together may then take what their limits add up to, and what docs/api.md says under "Memory to plan
/// for" on top. If it is more, programs end with the limit `process-memory`: one after the other if all are of one tenant, and
/// all at once if they run [among strangers](crate::Program::among_strangers), because nobody can say whose doing it is. Without
/// this call nothing bounds the memory that lies between blocks in use, and a hostile program can take all the machine has.
///
/// What the process holds for others than programs has to be known, or programs are stopped for it: use
/// [`CountsLarge`] as the global allocator.
///
/// Does nothing in a build that cannot count what V8 takes from `malloc`.
///
/// ```
/// use std::io;
///
/// #[global_allocator]
/// static ALLOCATOR: isotape_core::CountsLarge = isotape_core::CountsLarge;
///
/// /// On Linux: `RssAnon` and `VmSwap` of `/proc/self/status`.
/// fn held() -> io::Result<u64> {
/// #   if !cfg!(target_os = "linux") { return Ok(0); }
///     let status = std::fs::read_to_string("/proc/self/status")?;
///     let kib = |name| -> Option<u64> {
///         let line = status.lines().find_map(|line| line.strip_prefix(name))?;
///         line.split_whitespace().next()?.parse().ok()
///     };
///     match (kib("RssAnon:"), kib("VmSwap:")) {
///         (Some(memory), Some(swap)) => Ok((memory + swap) * 1024),
///         _ => Err(io::Error::other("no figure for the memory")),
///     }
/// }
///
/// isotape_core::start_v8(|why| {
///     eprintln!("{why}");
///     std::process::exit(1)
/// });
/// isotape_core::bound_process(held);
/// ```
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

/// The most that the `array_buffer_bytes` of all programs came to at one time since no isolate was there. It does not fall when a
/// program goes: whoever stays may keep a block in each of its pages, and would pay for what its neighbours were allowed. The
/// sum that users plan with has the limits of all that run at once anyway. Written with the lock of [`HERE`].
///
/// Those whose end was said are not in it, or a tenant could raise it as it likes with programs whose isolates take long to go:
/// for them see [`allowed`].
static ALLOWED: AtomicUsize = AtomicUsize::new(0);

/// What the process may have for buffers: [`ALLOWED`], and what those still have whose end was said.
fn allowed() -> isize {
    let here = lock(&HERE);
    let ended = here.programs.iter().filter(|program| program.has_ended);
    let still: usize = ended.map(|program| program.buffers.used()).sum();
    (ALLOWED.load(Ordering::Relaxed) + still).cast_signed()
}

/// The end of the program is about to be said, and its isolate may still be there. Before the next one can begin in its place.
pub(crate) fn has_ended(account: &Arc<Account>) {
    let mut here = lock(&HERE);
    let Here {
        programs, allowed, ..
    } = &mut *here;
    let is_it = |program: &&mut Program| Arc::ptr_eq(&program.account, account);
    if let Some(program) = programs.iter_mut().find(is_it)
        && !std::mem::replace(&mut program.has_ended, true)
    {
        *allowed -= program.may_have();
    }
}

/// The part of one program. It is [there](HERE) until its isolate is gone, and not before.
///
/// An isolate that was [made ahead](crate::keep_a_spare) has none until a run takes it: it is nobody's, and what it has is
/// [`Known`].
pub(crate) struct Allowed(Arc<Budget>);

impl Allowed {
    pub(crate) fn new(account: &Arc<Account>, buffers: &Arc<Budget>) -> Self {
        let program = Program {
            account: account.clone(),
            buffers: buffers.clone(),
            has_ended: false,
        };
        // Others wait for the lock.
        malloc::uncounted(|| {
            let mut here = lock(&HERE);
            here.allowed += program.may_have();
            ALLOWED.fetch_max(here.allowed, Ordering::Relaxed);
            here.programs.push(program);
        });
        Self(buffers.clone())
    }
}

impl Drop for Allowed {
    fn drop(&mut self) {
        malloc::uncounted(|| {
            let mut here = lock(&HERE);
            let is_it = |program: &Program| Arc::ptr_eq(&program.buffers, &self.0);
            if let Some(at) = here.programs.iter().position(is_it) {
                let program = here.programs.swap_remove(at);
                if !program.has_ended {
                    here.allowed -= program.may_have();
                }
            }
            here.gone += 1;
            if here.programs.is_empty() {
                ALLOWED.store(0, Ordering::Relaxed);
            }
        });
    }
}

/// What is [`ALLOWED`], and whose isolates are there.
#[cfg(test)]
pub(crate) fn who_is_here() -> (usize, Vec<Arc<Account>>) {
    let here = lock(&HERE);
    let accounts = here.programs.iter().map(|it| it.account.clone());
    (ALLOWED.load(Ordering::Relaxed), accounts.collect())
}

/// What those have that count toward the peak: whose end was not said.
#[cfg(test)]
pub(crate) fn allowed_now() -> usize {
    lock(&HERE).allowed
}

#[cfg(test)]
pub(crate) fn all_known() -> isize {
    OURS.load(Ordering::Relaxed)
}

/// Large blocks of the process that are on no program's account, and what is mapped of shared bytes.
static OURS: AtomicIsize = AtomicIsize::new(0);

/// Memory that no program is charged for, for as long as this lives. As much as it can become: a program that writes to
/// shared bytes gets its own copy of each page.
#[derive(Default)]
pub(crate) struct Known(usize);

impl Known {
    /// For `bytes` that lie in a block of `size` of the global allocator. A large one is known, see [`CountsLarge`].
    pub(crate) fn in_block(bytes: usize, size: usize) -> Self {
        Self::new(if size < LARGE { bytes } else { 0 })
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

/// Part of a message in which a program has a buffer: buffers have their own part in the bound, so for as long as this lives
/// it does not count as [known](OURS).
pub(crate) struct IsBuffer(usize);

impl IsBuffer {
    /// `bytes` of `message`.
    pub(crate) fn part_of(message: &Vec<u8>, bytes: usize) -> Self {
        let is_known = ours(message.as_ptr().cast_mut(), message.capacity()) != 0;
        let bytes = if is_known { bytes } else { 0 };
        count(-bytes.cast_signed());
        Self(bytes)
    }
}

impl Drop for IsBuffer {
    fn drop(&mut self) {
        count(self.0.cast_signed());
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

/// Of smaller ones there are not enough to matter, but for those that say so: [`Known::in_block`].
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

/// What the process may have and we know why, but for buffers. Heaps count with the addresses they have open, less what V8 has given
/// back of arrays that were made shorter, and machine code with those it can have. That is more than the memory behind them, so the process can hold as much more of what
/// nobody knows of. The sum in docs/api.md has each heap with its limit, and says that they can have more open, up to 4 GiB.
fn explained() -> isize {
    // Machine code of JavaScript with the whole range it can fill: nobody counts yet how much of it is used.
    let sum = heap::open_bytes()
        + malloc::held_and_left()
        + malloc::caches()
        + pages::code_range()
        + pages::code_left();
    sum.cast_signed() + OURS.load(Ordering::Relaxed).max(0)
}

/// What has to happen for the memory of the process.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Nothing,
    /// The process takes no more runs.
    NoMore,
    /// One program has to stop.
    One,
    /// All have to, and the process takes no more.
    All,
}

impl Bound {
    fn new(ask: Ask, mark: isize) -> Self {
        Self {
            ask,
            mark,
            next: None,
            was: Where::Far,
            steps: 0,
            least: None,
            since: None,
            is_worn_out: false,
        }
    }

    fn ask_how_much(&mut self) -> io::Result<Found> {
        let may_have = || explained() + self.mark + allowed();
        // From before and after: what comes or goes in between must not look as if nobody knew of it.
        let before = may_have();
        let held = (self.ask)()?;
        let may_have = before.max(may_have());
        let excess = isize::try_from(held).unwrap_or(isize::MAX) - may_have;
        Ok(Found {
            excess,
            // What threads may keep goes with the programs too, a little later.
            unexplained: excess + allowed() + malloc::caches().cast_signed(),
        })
    }

    /// What follows from it. `is_leaving`: a program is on its way out and has its memory still. `are_strangers`: the programs may
    /// be of several tenants.
    fn step(
        &mut self,
        found: Found,
        is_leaving: bool,
        are_strangers: bool,
        now: Instant,
    ) -> (Step, Instant) {
        // Nobody was there to look for a while, so the last look says nothing. But short programs, one after the other, do not
        // put the second look off.
        if self.next.is_none_or(|next| now >= next + EVERY) {
            self.was = Where::Far;
            self.since = None;
        }
        let is = match found.excess {
            1.. => Where::Past,
            excess if excess > -NOT_FAR => Where::Near,
            _ => Where::Far,
        };
        let was = std::mem::replace(&mut self.was, is);
        if is != Where::Past {
            self.steps = 0;
            self.least = None;
            self.since = None;
        }
        let step = if is == Where::Past && self.has_to_act(found, was, is_leaving, now) {
            if are_strangers || self.steps == STEPS {
                Step::All
            } else {
                self.steps += 1;
                // Others wait for this one too.
                self.since = Some(now);
                Step::One
            }
        } else if is != Where::Far && was != Where::Far && are_strangers && !self.is_worn_out {
            Step::NoMore
        } else {
            Step::Nothing
        };
        let next = now
            + match is {
                Where::Far => EVERY,
                Where::Near => SOON,
                Where::Past => AGAIN,
            };
        self.next = Some(next);
        (step, next)
    }

    /// The process is past its bound: whether that has been so for two looks, and nobody is about to give back memory.
    fn has_to_act(&mut self, found: Found, was: Where, is_leaving: bool, now: Instant) -> bool {
        let least = self.least.map_or(found, |least| least.least(found));
        self.least = Some(least);
        let is_patient = now < *self.since.get_or_insert(now) + PATIENCE;
        if is_leaving && is_patient && found.on_top_of(least) <= MEANWHILE {
            // What it gives back shows at the next look, and then there are two again.
            self.was = Where::Near;
            return false;
        }
        was == Where::Past
    }
}

/// What a [`look`] has found.
pub(crate) enum Looked {
    /// It is not time to look before this.
    NotBefore(Instant),
    Found(LookedAt),
}

pub(crate) struct LookedAt {
    found: Found,
    /// How many programs were gone before we asked. If there are more by now, the figure can be from before.
    gone: usize,
}

/// Looks if it is time to. While programs run, on the thread of the watchdog and without its lock: `held` asks
/// the system. `None` without a bound.
pub(crate) fn look(now: Instant) -> Option<Looked> {
    let mut bound = lock(&BOUND);
    let bound = bound.as_mut()?;
    if let Some(next) = bound.next.filter(|next| now < *next) {
        return Some(Looked::NotBefore(next));
    }
    let gone = lock(&HERE).gone;
    match bound.ask_how_much() {
        Ok(found) => Some(Looked::Found(LookedAt { found, gone })),
        Err(error) => engine::die(format_args!(
            "the system does not say how much memory the process has: {error}"
        )),
    }
}

/// The process takes no more runs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WornOut {
    /// All that run have to go too. That is left to whoever hears this, with [`Account::stop_with_all`].
    pub(crate) all_go: bool,
}

/// Does what has to happen then with the programs that are `running`, and says when to look again.
pub(crate) fn act(
    looked: Looked,
    running: &[&Arc<Account>],
    now: Instant,
) -> (Option<Instant>, Option<WornOut>) {
    let LookedAt { found, gone } = match looked {
        Looked::NotBefore(next) => return (Some(next), None),
        Looked::Found(looked) => looked,
    };
    let mut bound = lock(&BOUND);
    let Some(bound) = &mut *bound else {
        return (None, None);
    };
    if running.is_empty() {
        return (None, None);
    }
    let here = lock(&HERE);
    let are_strangers = running.iter().any(|account| account.is_among_strangers());
    let is_leaving = here.gone != gone || here.is_anybody_leaving();
    let (step, next) = bound.step(found, is_leaving, are_strangers, now);
    let all_go = match step {
        Step::Nothing => return (Some(next), None),
        Step::NoMore => false,
        Step::One => match here.who_goes(running) {
            Some(goes) => {
                goes.stop_for_all();
                return (Some(next), None);
            }
            None => true,
        },
        Step::All => true,
    };
    bound.is_worn_out = true;
    (Some(next), Some(WornOut { all_go }))
}

impl Here {
    fn is_anybody_leaving(&self) -> bool {
        self.programs.iter().any(|it| it.account.is_leaving())
    }

    /// Of those `running` that do not stop yet, the one that has let go of the most. `None` if there is only one: then the process
    /// is to be replaced, because whatever it has is that program's or stays when it is gone.
    fn who_goes(&self, running: &[&Arc<Account>]) -> Option<Arc<Account>> {
        let may_go = |program: &&Program| {
            let is_it = |account: &&Arc<Account>| Arc::ptr_eq(account, &program.account);
            !program.account.is_leaving() && running.iter().any(is_it)
        };
        let candidates: Vec<&Program> = self.programs.iter().filter(may_go).collect();
        if candidates.len() < 2 {
            return None;
        }
        let most = (candidates.iter()).max_by_key(|program| program.buffers.let_go());
        most.map(|program| program.account.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outcome::Limit;
    use crate::run::tests::is_alone;

    fn bound() -> Bound {
        Bound::new(Box::new(|| Ok(0)), MARK.cast_signed())
    }

    /// With nothing allowed.
    fn at(excess: isize) -> Found {
        Found {
            excess,
            unexplained: excess,
        }
    }

    #[test]
    fn nobody_goes_for_one_look() {
        let (mut bound, now) = (bound(), Instant::now());
        let mut step = |excess| bound.step(at(excess), false, false, now);
        assert_eq!(step(-NOT_FAR), (Step::Nothing, now + EVERY));
        assert_eq!(step(0), (Step::Nothing, now + SOON));
        assert_eq!(step(1), (Step::Nothing, now + AGAIN));
        assert_eq!(step(0).0, Step::Nothing);
        assert_eq!(step(1).0, Step::Nothing);
        assert_eq!(step(1), (Step::One, now + AGAIN));
        assert_eq!(bound.next, Some(now + AGAIN));
    }

    /// One tenant can pay with all it has there. Of several nobody is chosen.
    #[test]
    fn strangers_get_no_company_near_the_bound_and_go_together_past_it() {
        let (mut bound, now) = (bound(), Instant::now());
        let mut step = |excess| bound.step(at(excess), false, true, now).0;
        assert_eq!(step(-NOT_FAR), Step::Nothing);
        assert_eq!(step(1 - NOT_FAR), Step::Nothing);
        assert_eq!(step(-NOT_FAR), Step::Nothing);
        assert_eq!(step(1 - NOT_FAR), Step::Nothing);
        assert_eq!(step(1 - NOT_FAR), Step::NoMore);
        bound.is_worn_out = true;
        let mut step = |excess| bound.step(at(excess), false, true, now).0;
        assert_eq!(step(0), Step::Nothing, "said once");
        assert_eq!(step(1), Step::Nothing);
        assert_eq!(step(1), Step::All);
    }

    /// Whoever hangs keeps all others from going, and nobody is to come to them meanwhile.
    #[test]
    fn strangers_get_no_company_while_somebody_leaves_past_the_bound() {
        let (mut bound, now) = (bound(), Instant::now());
        let mut step = |excess| bound.step(at(excess), true, true, now).0;
        assert_eq!(step(1), Step::Nothing);
        assert_eq!(step(1), Step::NoMore);
    }

    #[test]
    fn a_step_waits_for_whoever_leaves_and_after_the_last_step_all_go() {
        let (mut bound, now) = (bound(), Instant::now());
        let mut step = |excess, is_leaving| bound.step(at(excess), is_leaving, false, now).0;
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
        // It fits once, and all begins anew.
        assert_eq!(step(0, false), Step::Nothing);
        assert_eq!(step(1, false), Step::Nothing);
        assert_eq!(step(1, false), Step::One);
    }

    /// Whoever had to stop when that was over is on its way out too, and may be all that was too much.
    #[test]
    fn when_the_patience_is_over_programs_still_go_one_at_a_time() {
        let (mut bound, start) = (bound(), Instant::now());
        let (mut now, mut went) = (start, Vec::new());
        while went.len() < 2 {
            let (step, next) = bound.step(at(1), true, false, now);
            if step != Step::Nothing {
                assert_eq!(step, Step::One);
                went.push(now);
            }
            now = next;
        }
        assert!(went[1] - went[0] >= PATIENCE);
    }

    /// Programs that end one after the other, others before them and others behind: somebody is always on its way out.
    #[test]
    fn nobody_holds_the_process_past_the_bound_by_leaving_again_and_again() {
        for (are_strangers, goes) in [(false, Step::One), (true, Step::All)] {
            let (mut bound, start) = (bound(), Instant::now());
            bound.is_worn_out = true;
            let mut now = start;
            let mut looks = 0;
            loop {
                let (step, next) = bound.step(at(1), true, are_strangers, now);
                if step != Step::Nothing {
                    assert_eq!(step, goes);
                    break;
                }
                looks += 1;
                assert!(looks < 1000, "it stays there");
                now = next;
            }
            assert!(now - start >= PATIENCE);
        }
    }

    #[test]
    fn while_one_leaves_others_go_only_if_much_comes_on_top() {
        for (are_strangers, goes) in [(false, Step::One), (true, Step::All)] {
            let (mut bound, now) = (bound(), Instant::now());
            bound.is_worn_out = true;
            let mut step = |excess| bound.step(at(excess), true, are_strangers, now).0;
            for excess in [1000, 2000, 500, 500 + MEANWHILE, 600] {
                assert_eq!(step(excess), Step::Nothing);
            }
            assert_eq!(step(501 + MEANWHILE), Step::Nothing);
            assert_eq!(step(501 + MEANWHILE), goes);
            // When it fits, that is forgotten.
            step(0);
            for _ in 0..3 {
                assert_eq!(step(2 + MEANWHILE), Step::Nothing);
            }
        }
    }

    /// A program gives back its memory, and then what it was allowed goes too. Those that stay do not go for that, nor for what a new
    /// one takes of what it may. What really comes on top still counts.
    #[test]
    fn what_is_allowed_comes_and_goes_and_is_nothing_on_top() {
        const MUCH: isize = MEANWHILE;
        for then in [(1 + 4 * MUCH, MUCH), (1, 9 * MUCH)] {
            let (mut bound, now) = (bound(), Instant::now());
            let mut step = |(excess, allowed)| {
                let unexplained = excess + allowed;
                let found = Found {
                    excess,
                    unexplained,
                };
                bound.step(found, true, false, now).0
            };
            step((1, 5 * MUCH));
            for _ in 0..3 {
                assert_eq!(step(then), Step::Nothing);
            }
            let (excess, allowed) = then;
            let more = (excess + 5 * MUCH + 1, allowed);
            assert_eq!(step(more), Step::Nothing);
            assert_eq!(step(more), Step::One);
        }
    }

    /// If nobody was there to look for a while, the last look says nothing. But whoever only runs short programs, one after the
    /// other, does not put the second look off for ever.
    #[test]
    fn a_look_of_long_ago_does_not_count() {
        let (mut bound, now) = (bound(), Instant::now());
        let mut step = |after| bound.step(at(1), false, false, now + after).0;
        assert_eq!(step(Duration::ZERO), Step::Nothing);
        assert_eq!(step(AGAIN + EVERY), Step::Nothing);
        assert_eq!(step(2 * AGAIN + EVERY * 3 / 2), Step::One);
    }

    #[test]
    fn whoever_has_let_go_the_most_goes_and_the_last_one_with_the_process() {
        let program = |let_go: usize, keeps: usize| {
            let (account, buffers) = (Arc::new(Account::of(1)), Budget::new(1000 * MIB));
            for _ in 0..let_go {
                drop(buffers.hold(MIB).unwrap());
            }
            assert!(buffers.charge(keeps * MIB));
            Program {
                account,
                buffers,
                has_ended: false,
            }
        };
        let programs = vec![
            program(20, 1),
            program(50, 1),
            program(40, 1),
            program(1, 800),
            program(60, 1),
        ];
        let accounts: Vec<_> = programs.iter().map(|it| it.account.clone()).collect();
        let here = Here {
            programs,
            ..Here::default()
        };
        // The last one no longer runs. Its isolate is still there.
        let running: Vec<_> = accounts[..4].iter().collect();
        for expected in [1, 2, 0] {
            let goes = here.who_goes(&running).unwrap();
            assert!(Arc::ptr_eq(&goes, &accounts[expected]), "{expected}");
            goes.stop_for_all();
        }
        assert!(here.who_goes(&running).is_none());
    }

    #[test]
    fn only_strangers_hear_that_it_may_have_been_another() {
        for (are_strangers, limit) in [
            (true, Limit::ProcessMemoryOfAll),
            (false, Limit::ProcessMemory),
        ] {
            let account = Account::of(1).among_strangers(are_strangers);
            account.stop_with_all();
            assert_eq!(account.limit(), Some(limit));
        }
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
        assert!(bound.ask_how_much().unwrap().excess < 0);
        let (comes, came) = std::sync::mpsc::channel();
        bound.ask = Box::new(move || {
            comes.send(Known::new(MUCH)).unwrap();
            Ok(MUCH as u64)
        });
        assert!(bound.ask_how_much().unwrap().excess < 0);
        drop(came);
    }

    /// Blocks of several programs lie in the same pages, and whoever stays keeps those of its neighbours that have gone.
    #[test]
    fn nobody_goes_because_its_neighbours_have_gone() {
        if !is_alone("process::tests::nobody_goes_because_its_neighbours_have_gone") {
            return;
        }
        let mut bound = bound();
        let mut excess = || bound.ask_how_much().unwrap().excess;
        let nobody = excess();
        let come = |mib: usize| {
            let (account, buffers) = (Arc::new(Account::of(1)), Budget::new(mib * MIB));
            Allowed::new(&account, &buffers)
        };
        let [stays, goes, last] = [100, 20, 3].map(come);
        let with_all = excess();
        assert_eq!(nobody - with_all, 123 * MIB.cast_signed());
        drop((goes, last));
        assert_eq!(excess(), with_all);
        // Not more for others in their place.
        let next = come(20);
        assert_eq!(excess(), with_all);
        let more = come(10);
        assert_eq!(nobody - excess(), 130 * MIB.cast_signed());
        drop((stays, next, more));
        assert_eq!(excess(), nobody, "the process is empty");
    }

    /// The next one can begin as soon as the end is said, and an isolate with many small buffers takes long to go. Whoever ends such
    /// programs one after the other does not get room for all their limits.
    #[test]
    fn a_program_that_has_ended_is_allowed_only_what_it_still_has() {
        if !is_alone("process::tests::a_program_that_has_ended_is_allowed_only_what_it_still_has") {
            return;
        }
        let mut bound = bound();
        let mut excess = || bound.ask_how_much().unwrap().excess;
        let nobody = excess();
        let mut leaving = Vec::new();
        for n in 0..5 {
            let (account, buffers) = (Arc::new(Account::of(1)), Budget::new(100 * MIB));
            let allowed = Allowed::new(&account, &buffers);
            assert!(buffers.charge(7 * MIB));
            assert_eq!(nobody - excess(), (100 + 7 * n) * MIB.cast_signed());
            // It can be said by two.
            has_ended(&account);
            has_ended(&account);
            leaving.push((allowed, buffers));
        }
        assert_eq!(nobody - excess(), (100 + 5 * 7) * MIB.cast_signed());
        leaving.truncate(1);
        assert_eq!(nobody - excess(), 107 * MIB.cast_signed());
        drop(leaving);
        assert_eq!(excess(), nobody);
    }

    #[test]
    fn programs_without_a_limit_for_buffers_can_be_there_together() {
        if !is_alone("process::tests::programs_without_a_limit_for_buffers_can_be_there_together") {
            return;
        }
        let mut bound = bound();
        let mut excess = || bound.ask_how_much().unwrap().excess;
        let nobody = excess();
        let without = || {
            let account = Arc::new(Account::of(1));
            (Allowed::new(&account, &Budget::new(usize::MAX)), account)
        };
        let (first, second) = (without(), without());
        assert!(excess() < nobody - 1000 * MIB.cast_signed());
        has_ended(&first.1);
        drop((first, second));
        assert_eq!(excess(), nobody);
    }

    /// What the system says is from before then, and its memory may be in it.
    #[test]
    fn nobody_goes_if_a_program_has_gone_since_the_system_was_asked() {
        if !is_alone("process::tests::nobody_goes_if_a_program_has_gone_since_the_system_was_asked")
        {
            return;
        }
        const MUCH: u64 = 1 << 50;
        bound_process(|| Ok(MUCH));
        let come = || {
            let account = Arc::new(Account::of(1));
            (Allowed::new(&account, &Budget::new(MIB)), account)
        };
        let (stays, mut now) = (come(), Instant::now());
        let mut looks = |goes: Option<Allowed>| {
            let looked = look(now).unwrap();
            drop(goes);
            let (next, worn_out) = act(looked, &[&stays.1], now);
            now = next.unwrap();
            worn_out
        };
        assert_eq!(looks(None), None);
        for _ in 0..5 {
            assert_eq!(looks(Some(come().0)), None);
        }
        assert_eq!(looks(None), None);
        assert_eq!(looks(None), Some(WornOut { all_go: true }));
    }

    /// Else what a program was allowed would look like memory on top when it goes.
    #[test]
    fn what_is_allowed_makes_room_and_explains_nothing() {
        if !is_alone("process::tests::what_is_allowed_makes_room_and_explains_nothing") {
            return;
        }
        let mut bound = bound();
        let before = bound.ask_how_much().unwrap();
        let is_here = Allowed::new(&Arc::new(Account::of(1)), &Budget::new(5 * MIB));
        let with_it = bound.ask_how_much().unwrap();
        assert_eq!(before.excess - with_it.excess, 5 * MIB.cast_signed());
        assert_eq!(before.unexplained, with_it.unexplained);
        drop(is_here);
        assert_eq!(bound.ask_how_much().unwrap(), before);
    }
}
