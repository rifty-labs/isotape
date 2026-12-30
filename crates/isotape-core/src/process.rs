//! What the whole process takes, as the system sees it.
//!
//! Every program has bounds for its heap, its buffers and what V8 takes for it from `malloc`. Their sum says too little:
//! `malloc` gives pages back only when no block in them is in use, so a program that takes many buffers and keeps one in each
//! page makes the process hold ten times what is counted. Only the system knows of that memory, so we ask it.
//!
//! **The rule.** The process may have what docs/api.md says under "Memory to plan for" for the [runs](Place) that it has now,
//! and what the service has [given](Known) it. That is held against what the system says, and nothing is taken off or explained:
//! whatever we would leave out because we think we know what it is, a program could have us leave out.
//!
//! **Nobody is accused.** Programs share the pages of `malloc`, so there is no saying whose a hole is: one takes and lets go,
//! another keeps the block between, and neither may know. A guess would stop an honest one sooner or later. So [among
//! strangers](crate::Program::among_strangers) nobody is chosen. If it is not far to the bound, the process takes no more
//! runs, and those that are there go on. Past it all have to stop, with a limit of its own: the service then gives each of
//! their tenants processes of its own for a while.
//!
//! If all are of one tenant, it does not matter whom we stop, so one goes at a time, whoever has let go of the most bytes. After
//! [`STEPS`] of them all have to go: whatever it is then, the process has to be replaced.
//!
//! **Whoever is on its way out** gives back what it has. Until then nobody else has to go: if it does not hear that it has to
//! stop, the process ends a little later. It goes on only if [much](MEANWHILE) comes on top meanwhile, or if that [takes too
//! long](PATIENCE): there can always be somebody on its way out.
//!
//! The same is true of a program that has come to its end. Its part of the bound goes when its last message is out, and its memory a
//! little later: with its isolate, and with the pages that V8 [keeps](kept_pages) for the next one.
//!
//! The watchdog looks, so the process can pass the bound by what programs take between two looks and until they have
//! stopped.

use std::hash::{BuildHasher, RandomState};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::heap::TO_STOP_ALONE;
use crate::limits::{HEAP_CUSHION, Limits};
use crate::malloc::{self, Account};
use crate::{code, engine, kept_pages};

const MIB: usize = 1024 * 1024;

/// For what no line of the table is for: V8's own tables, stacks, what `malloc` keeps for the next block, and the gaps that
/// freed buffers leave. Twenty programs at once that do much with `Intl`, regular expressions and buffers had up to 470 MiB
/// of it. What a stopped program can get past its share comes from here too: 16 MiB for each, and [`TO_STOP_ALONE`] for one at a time, but no more than
/// that for all together, and beside it 1 MiB for each in small pieces. That is more than is left beside those 470, but each of them is on its way out, and others do not go for so [much](MEANWHILE)
/// before that is over, as long as nothing else comes on top. What the program had not taken of its own share does too.
const REST: usize = 512 * MIB;

/// The table in docs/api.md, under "Memory to plan for". The limits of the runs come on top.
#[derive(Clone, Copy)]
struct Table {
    /// Once in the process.
    for_all: isize,
    /// For each run.
    for_each: isize,
    /// The working memory of V8: the most that one can have, and all together.
    working: [usize; 2],
}

const TABLE: Table = Table {
    for_all: (code::RANGE_BYTES + malloc::HELPERS_KEEP + REST).cast_signed(),
    for_each: (HEAP_CUSHION + malloc::KEPT_BY_A_THREAD).cast_signed(),
    working: malloc::MOST_WORKING_MEMORY,
};

impl Table {
    /// For so many runs, with these limits all together.
    fn sum(&self, runs: usize, limits: usize) -> isize {
        let [of_one, of_all] = self.working;
        let working = runs.saturating_mul(of_one).min(of_all);
        self.for_all
            + runs.cast_signed() * self.for_each
            + limits.saturating_add(working).cast_signed()
    }
}

/// How often we look while programs run, at least. Nobody knows when: see [`Bound::within`].
const EVERY: Duration = Duration::from_millis(250);
/// If it is not far to the bound any more, or past it, and until all of [`PATIENCE`] is back. Memory comes and goes between one count and the next, so nothing happens for one look
/// past the bound. Nobody knows when the second one comes either: else a program could be past the bound for less than that each time.
const SOON: Duration = Duration::from_millis(50);
const NOT_FAR: isize = 256 * MIB.cast_signed();

/// How many programs of one tenant are stopped one by one: as many as it has by default.
const STEPS: usize = 8;

/// What may come on top while a program is on its way out, before others go for it. Twice that for all who had to
/// stop together, then all go: a tenant can always send another one to be stopped.
const MEANWHILE: isize = NOT_FAR;
const _: () = assert!(TO_STOP_ALONE.cast_signed() <= MEANWHILE);

/// How long others wait for programs on their way out while the process is past its bound, or for the memory of those that have
/// ended, all together. After that they go too, whoever leaves: programs that end one after the other could keep it there else.
/// For each that had to stop there is an eighth more, for it has to go too. A program that does not hear that it has to stop
/// takes the process with it before that, or in a process of one tenant some seconds later.
const PATIENCE: Duration = Duration::from_secs(12);

/// What is used up of [`PATIENCE`] comes back so many times as slowly as it went. Else a tenant could have many programs there for a
/// little less than half of the time, and be past the bound for the rest of it.
const BACK: u32 = 4;

type Ask = Box<dyn FnMut() -> io::Result<u64> + Send>;

struct Bound {
    ask: Ask,
    table: Table,
    /// When to look again.
    next: Option<Instant>,
    /// What the last look has found.
    was: Where,
    /// The last look found the process past its bound. Unlike [`was`](Self::was), a while without programs keeps this.
    was_past: bool,
    /// How many programs had to stop one by one since all of [`PATIENCE`] was there.
    steps: usize,
    /// The least that was found since the process came past the bound, and since the last of them had to stop.
    least: Option<[Found; 2]>,
    /// How much of [`PATIENCE`] is used up. It comes back while the process is within its bound, see [`BACK`], or has had no program for a while.
    waited: Duration,
    /// As much of that went past the bound. The rest went near it.
    waited_past: Duration,
    /// When the last look was.
    last: Option<Instant>,
    /// When a program last came to a process that had none.
    began: Option<Instant>,
    /// It was said that the process takes no more runs.
    is_worn_out: bool,
    /// How long the process has to be without programs for the last look not to count. [`EVERY`], but for tests.
    a_break: Duration,
    dice: RandomState,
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
    /// What the process has.
    held: isize,
}

impl Found {
    /// What has come on top since `least`. When a run ends its part of the bound goes first: that is nothing on top. Nor is
    /// what a new one takes of its part.
    fn on_top_of(self, least: Self) -> isize {
        (self.excess - least.excess).min(self.held - least.held)
    }

    fn least(self, other: Self) -> Self {
        Self {
            excess: self.excess.min(other.excess),
            held: self.held.min(other.held),
        }
    }
}

/// Who is about to give back memory.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Leaves {
    Nobody,
    /// A program that has to stop. It may not hear that.
    Stopped,
    /// One that has ended. No program can hold that up.
    Ended,
}

static BOUND: Mutex<Option<Bound>> = Mutex::new(None);
/// Whether there is one, without the lock.
static IS_BOUND: AtomicBool = AtomicBool::new(false);

/// The runs that are here, and what their [`Limits`] let them have, added up. See [`Place`].
static RUNS: AtomicUsize = AtomicUsize::new(0);
/// Those of them that can still take something here. The others have ended, and only their last message is on its way.
static AT_WORK: AtomicUsize = AtomicUsize::new(0);
static LIMITS: AtomicUsize = AtomicUsize::new(0);

/// Isolates whose program has ended. For a moment it can be one too few: the isolate can be gone before [`one_leaves`] is through.
static LEAVING: AtomicIsize = AtomicIsize::new(0);
/// How many isolates are gone, of all.
static GONE: AtomicUsize = AtomicUsize::new(0);

fn lock<T>(of: &'static Mutex<T>) -> MutexGuard<'static, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Bounds what the whole process takes. `held` says how much that is, in bytes: private memory, also what is in
/// swap. It is asked a few times a second while programs run, and up to a hundred times near the bound and for a while after the
/// process was past it, on the thread that also ends programs whose time is over. So it must be fast, and neither wait nor panic. If it fails, the process ends as
/// [`start_v8`](crate::start_v8) says.
///
/// All programs together may then take what docs/api.md says under "Memory to plan for", for as many as run. If it is more,
/// programs end with the limit `process-memory`: one after the other if all are of one tenant, and
/// all at once if they run [among strangers](crate::Program::among_strangers), because nobody can say whose doing it is. Without
/// this call nothing bounds the memory that lies between blocks in use, and a hostile program can take all the machine has.
///
/// What each [`KeptText`](crate::KeptText), each [`Snapshot`](crate::Snapshot) and the [`SharedBytes`](crate::SharedBytes) of
/// a run take comes on top. If your process holds much else that has nothing to do with programs, take it off in `held`, or
/// programs are stopped for it.
///
/// Does nothing in a build that cannot count what V8 takes from `malloc`.
///
/// ```
/// use std::io;
///
/// /// On Linux: `RssAnon`, `VmSwap` and `VmPTE` of `/proc/self/status`.
/// fn held() -> io::Result<u64> {
/// #   if !cfg!(target_os = "linux") { return Ok(0); }
///     let status = std::fs::read_to_string("/proc/self/status")?;
///     let kib = |name| -> Option<u64> {
///         let line = status.lines().find_map(|line| line.strip_prefix(name))?;
///         line.split_whitespace().next()?.parse().ok()
///     };
///     match (kib("RssAnon:"), kib("VmSwap:"), kib("VmPTE:")) {
///         (Some(memory), Some(swap), Some(tables)) => Ok((memory + swap + tables) * 1024),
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
    bound_with(TABLE, held);
}

/// For tests: with these bytes for the process and for each run, which can be less than 0, in place of all that docs/api.md
/// has beside the limits of the runs.
#[doc(hidden)]
pub fn bound_process_at(
    for_all: isize,
    for_each: isize,
    held: impl FnMut() -> io::Result<u64> + Send + 'static,
) {
    let table = Table {
        for_all,
        for_each,
        working: [0, 0],
    };
    bound_with(table, held);
}

fn bound_with(table: Table, held: impl FnMut() -> io::Result<u64> + Send + 'static) {
    if !cfg!(feature = "ptrcomp") {
        return;
    }
    *lock(&BOUND) = Some(Bound::new(Box::new(held), table));
    IS_BOUND.store(true, Ordering::Release);
}

/// For tests: how long a process has to be without programs for the look of before not to count, in place of the 250 ms
/// of docs/memory.md. Then a test need not wait for it. After [`bound_process_at`].
#[doc(hidden)]
pub fn breaks_after(time: Duration) {
    if let Some(bound) = &mut *lock(&BOUND) {
        bound.a_break = time;
    }
}

/// When to look for the first time after programs have begun to run.
pub(crate) fn first_look(now: Instant) -> Option<Instant> {
    IS_BOUND.load(Ordering::Acquire).then(|| now + EVERY)
}

/// One run, or a setup, that this process was given: its part of the bound.
///
/// It is the service that sends runs, and it sends another one in the place of this one as soon as it may. So the part is
/// here for as long as the service counts the run: until its last message has gone out. That is the end, or
/// [`back`](crate::Outlet::back) if the end says that something of it stays. A program can neither have more than one nor keep it longer.
pub(crate) struct Place {
    limits: usize,
    /// Its [`Part`] was handed on.
    is_over: AtomicBool,
}

/// What a run may take of the [memory of the process](crate::bound_process), after its program has ended. See
/// [`Outlet::ended_with`](crate::Outlet::ended_with). It is over when this is dropped.
#[derive(Debug)]
pub struct Part {
    limits: usize,
}

impl Drop for Part {
    fn drop(&mut self) {
        // Whoever sees the bound fall has to see that somebody leaves or is gone, and that was said before.
        RUNS.fetch_sub(1, Ordering::Release);
        LIMITS.fetch_sub(self.limits, Ordering::Release);
    }
}

/// What the limits let one run have.
///
/// Output and values count twice. A program can have arguments under way and write as many again, for a call that has to
/// wait or as its result. What it has printed is copied into the message that says its end.
fn allowed(limits: &Limits) -> usize {
    // These two can be any number, and here they are added up: more than 1 TiB is no limit.
    let any = |bytes: usize| bytes.min(1 << 40);
    let messages = 2 * (any(limits.output_bytes) + limits.value_bytes as usize);
    limits.heap_bytes + any(limits.array_buffer_bytes) + messages
}

impl Place {
    pub(crate) fn take(limits: &Limits) -> Self {
        let limits = allowed(limits);
        LIMITS.fetch_add(limits, Ordering::Relaxed);
        // Whoever sees the run has to see its limits.
        RUNS.fetch_add(1, Ordering::Release);
        AT_WORK.fetch_add(1, Ordering::Relaxed);
        Self {
            limits,
            is_over: AtomicBool::new(false),
        }
    }

    /// Another one may come in its place when this is dropped. `None` if somebody has it already.
    pub(crate) fn hand_on(&self) -> Option<Part> {
        if self.is_over.swap(true, Ordering::Relaxed) {
            return None;
        }
        AT_WORK.fetch_sub(1, Ordering::Relaxed);
        let limits = self.limits;
        Some(Part { limits })
    }
}

/// If it never began.
impl Drop for Place {
    fn drop(&mut self) {
        drop(self.hand_on());
    }
}

/// How many runs are at work here now, and setups.
pub(crate) fn runs() -> usize {
    AT_WORK.load(Ordering::Relaxed)
}

/// How many runs have a part of the bound, and their limits together.
#[doc(hidden)]
pub fn places() -> (usize, usize) {
    (RUNS.load(Ordering::Relaxed), LIMITS.load(Ordering::Relaxed))
}

/// Isolates that are there and whose program has ended.
#[cfg(test)]
pub(crate) fn leaving() -> isize {
    LEAVING.load(Ordering::Acquire)
}

/// The program of an isolate that is there has ended.
pub(crate) fn one_leaves() {
    LEAVING.fetch_add(1, Ordering::Relaxed);
}

fn is_anybody_leaving() -> bool {
    LEAVING.load(Ordering::Acquire) > 0
}

/// An isolate is gone. `had_ended`: [`one_leaves`] was called for it.
pub(crate) fn one_is_gone(had_ended: bool) {
    // First: whoever sees nobody leave has to see that somebody was there.
    GONE.fetch_add(1, Ordering::Release);
    if had_ended {
        LEAVING.fetch_sub(1, Ordering::Release);
    }
}

#[cfg(test)]
pub(crate) fn all_known() -> usize {
    KNOWN.load(Ordering::Relaxed)
}

/// What the service has given this process to keep, in bytes.
static KNOWN: AtomicUsize = AtomicUsize::new(0);

/// A part of what the service has given, for as long as this lives: a text and its compiled form, a state, or the shared bytes of
/// a run. As much as it can become: a program that writes to shared bytes gets its own copy of each page.
#[derive(Default)]
pub(crate) struct Known(usize);

impl Known {
    pub(crate) fn new(bytes: usize) -> Self {
        KNOWN.fetch_add(bytes, Ordering::Relaxed);
        Self(bytes)
    }
}

impl Drop for Known {
    fn drop(&mut self) {
        // As for a [`Place`].
        KNOWN.fetch_sub(self.0, Ordering::Release);
    }
}

/// The state that is loaded in the isolate made ahead: the service wants it there, see [`KeepReady`](isotape_protocol::KeepReady).
/// Drop it after that isolate.
pub(crate) struct Ahead {
    _known: Known,
    /// The isolate is a run's now.
    is_given: bool,
}

impl Ahead {
    /// `fills`: [`Snapshot::fills`](crate::Snapshot::fills).
    pub(crate) fn new(fills: usize) -> Self {
        Self {
            _known: Known::new(fills),
            is_given: false,
        }
    }

    /// A run has the isolate, and its own part of the bound.
    pub(crate) fn give(mut self) {
        self.is_given = true;
    }
}

impl Drop for Ahead {
    fn drop(&mut self) {
        // Before the bound falls: V8 may keep its pages for a while.
        if !self.is_given {
            one_is_gone(false);
        }
    }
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
    fn new(ask: Ask, table: Table) -> Self {
        Self {
            ask,
            table,
            next: None,
            was: Where::Far,
            was_past: false,
            steps: 0,
            least: None,
            waited: Duration::ZERO,
            waited_past: Duration::ZERO,
            last: None,
            began: None,
            is_worn_out: false,
            a_break: EVERY,
            dice: RandomState::new(),
        }
    }

    /// What docs/api.md has for the runs that are here now, and what the service has given.
    fn may_have(&self) -> isize {
        // This first: a run that gets the isolate made ahead has its own part before the part of that one goes.
        let known = KNOWN.load(Ordering::Acquire).cast_signed();
        let (runs, limits) = (RUNS.load(Ordering::Acquire), LIMITS.load(Ordering::Acquire));
        self.table.sum(runs, limits) + known
    }

    fn ask_how_much(&mut self) -> io::Result<Found> {
        // From before and after: a run or a text that comes or goes in between must not be on one side only.
        let before = self.may_have();
        let held = (self.ask)()?;
        let may_have = before.max(self.may_have());
        let held = isize::try_from(held).unwrap_or(isize::MAX / 2);
        Ok(Found {
            excess: held - may_have,
            held,
        })
    }

    /// What follows from it. `are_strangers`: the programs may be of several tenants.
    fn step(
        &mut self,
        found: Found,
        leaves: Leaves,
        are_strangers: bool,
        now: Instant,
    ) -> (Step, Instant) {
        // Nobody was there for a while, so whoever comes now is not to pay for the last look. We cannot know whether the process
        // was past its bound all that time. But short programs, one after the other, do not put the second look off, and neither
        // does a look that comes late.
        let is_new = self
            .next
            .zip(self.began)
            .is_some_and(|(next, began)| began >= next + self.a_break);
        // If it is past its bound before the break and after it, what is too much is no program's that runs now: ended ones have
        // left it. Else a tenant could keep the process so for as long as it likes, with short programs one at a time and breaks between
        // them. What stays open: docs/memory.md, "How far can a process be above it?".
        let is_left_past = is_new && self.was_past;
        if is_new {
            self.was = Where::Far;
            self.steps = 0;
            self.least = None;
        }
        let is = match found.excess {
            1.. => Where::Past,
            excess if excess > -NOT_FAR => Where::Near,
            _ => Where::Far,
        };
        let was = std::mem::replace(&mut self.was, is);
        self.was_past = is == Where::Past;
        let last = self.last.replace(now).unwrap_or(now);
        let passed = now.saturating_duration_since(last);
        let delays_no_more = is == Where::Near && are_strangers && !self.is_worn_out;
        if !is_new && is == Where::Past {
            self.waited += passed;
            self.waited_past += passed;
        } else if !is_new && delays_no_more {
            self.waited += passed;
        } else {
            self.waited = self.waited.saturating_sub(passed / BACK);
            self.waited_past = self.waited_past.min(self.waited);
        }
        if is != Where::Past {
            self.least = None;
            // The bound is high for a moment if many programs come at once: that is no new beginning.
            if self.waited.is_zero() {
                self.steps = 0;
            }
        }
        // The next run would only take the place of one that has just ended.
        let settles = leaves == Leaves::Ended && self.is_patient();
        let step = if is == Where::Past && self.has_to_act(found, was, leaves) {
            let is_much = self.on_top(found)[0] > 2 * MEANWHILE;
            if are_strangers || is_much || self.steps == STEPS {
                Step::All
            } else {
                self.steps += 1;
                // Others wait for this one too, and what it has is not on top any more.
                self.least = self.least.map(|[of_all, _]| [of_all, found]);
                self.was = Where::Near;
                Step::One
            }
        } else if is_left_past && is == Where::Past && !self.is_worn_out {
            // So nobody has to go for it, but no run comes any more, and the process is replaced when those that are here have
            // ended. Whoever is near its bound after the break, or has given back what was too much, is reused.
            self.waited = self.waited_past;
            Step::NoMore
        } else if settles {
            if is == Where::Near {
                // Two looks when that is over.
                self.was = Where::Far;
            }
            Step::Nothing
        } else if is != Where::Far && was != Where::Far && are_strangers && !self.is_worn_out {
            // Nobody comes any more, so there is an end to those that can still leave. But what went past the bound is gone.
            self.waited = self.waited_past;
            Step::NoMore
        } else {
            Step::Nothing
        };
        self.is_worn_out |= matches!(step, Step::NoMore | Step::All);
        // Each look counts for the time since the last one. So while there is something to count, the time to the next one must not depend
        // on what this one has found: else a tenant could have the long ones where it is past the bound, and be within it at their end.
        let is_quiet = is == Where::Far && self.waited.is_zero();
        let next = now + self.within(if is_quiet { EVERY } else { SOON }, now);
        self.next = Some(next);
        (step, next)
    }

    /// Between a fifth of it and all: from half on, whoever has the programs there every three quarters of it would be seen too rarely
    /// past the bound. If a tenant knew when we look, it could have many short programs there just then, and the bound would
    /// be high each time.
    fn within(&self, most: Duration, now: Instant) -> Duration {
        // The key of the hash is from the system, from before any program, and only these looks use it: no program can read it, and
        // who sees when others are ended sees only one of its results.
        let part = self.dice.hash_one(now) as u32;
        (most / 5).mul_f64(1.0 + 4.0 * f64::from(part) / f64::from(u32::MAX))
    }

    /// The process is past its bound: whether that has been so for two looks, and nobody is about to give back memory.
    fn has_to_act(&mut self, found: Found, was: Where, leaves: Leaves) -> bool {
        let least = self.least.unwrap_or([found; 2]);
        self.least = Some(least.map(|least| least.least(found)));
        let [of_all, since_the_last] = self.on_top(found);
        let is_little = since_the_last <= MEANWHILE && of_all <= 2 * MEANWHILE;
        if leaves != Leaves::Nobody && self.is_patient() && is_little {
            // What it gives back shows at the next look, and then there are two again.
            self.was = match leaves {
                Leaves::Ended => Where::Far,
                _ => Where::Near,
            };
            return false;
        }
        was == Where::Past
    }

    /// What has come on top since the process came past its bound, and since the last program had to stop.
    fn on_top(&self, found: Found) -> [isize; 2] {
        let least = self.least.unwrap_or([found; 2]);
        least.map(|least| found.on_top_of(least))
    }

    fn is_patient(&self) -> bool {
        self.waited < PATIENCE + PATIENCE / 8 * self.steps as u32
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
    /// How many isolates were gone before we asked. If there are more by now, the figure can be from before.
    gone: usize,
    /// V8 had given back what those have left.
    is_given_back: bool,
}

/// Looks if it is time to. While programs run, on the thread of the watchdog and without its lock: `held` asks
/// the system. `None` without a bound.
pub(crate) fn look(now: Instant) -> Option<Looked> {
    let mut bound = lock(&BOUND);
    let bound = bound.as_mut()?;
    if let Some(next) = bound.next.filter(|next| now < *next) {
        return Some(Looked::NotBefore(next));
    }
    let gone = GONE.load(Ordering::Acquire);
    let is_given_back = kept_pages::is_given_back(gone);
    match bound.ask_how_much() {
        Ok(found) => Some(Looked::Found(LookedAt {
            found,
            gone,
            is_given_back,
        })),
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

/// Does what has to happen then with the programs that are `running`, and says when to look again. `began`: when one last came
/// while there was none.
pub(crate) fn act(
    looked: Looked,
    running: &[&Arc<Account>],
    began: Option<Instant>,
    now: Instant,
) -> (Option<Instant>, Option<WornOut>) {
    let LookedAt {
        found,
        gone,
        is_given_back,
    } = match looked {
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
    bound.began = began;
    let are_strangers = running.iter().any(|account| account.is_among_strangers());
    if !is_given_back && found.excess > -NOT_FAR {
        kept_pages::give_back(gone);
    }
    // In this order: see `one_is_gone`.
    let is_anybody_leaving = is_anybody_leaving();
    let leaves = if is_anybody_leaving || GONE.load(Ordering::Acquire) != gone || !is_given_back {
        Leaves::Ended
    } else if running.iter().any(|account| account.is_leaving()) {
        Leaves::Stopped
    } else {
        Leaves::Nobody
    };
    let least = bound.least;
    let (step, next) = bound.step(found, leaves, are_strangers, now);
    let all_go = match step {
        Step::Nothing => return (Some(next), None),
        Step::NoMore => false,
        Step::One => match who_goes(running) {
            Some(goes) => {
                goes.stop_for_all();
                return (Some(next), None);
            }
            None => {
                // As after `Step::All`: nobody waits for one that goes.
                bound.is_worn_out = true;
                bound.was = Where::Past;
                bound.steps -= 1;
                bound.least = least.map(|least| least.map(|least| least.least(found)));
                true
            }
        },
        Step::All => true,
    };
    (Some(next), Some(WornOut { all_go }))
}

/// Of those `running` that do not stop yet, the one that has let go of the most. `None` if there is only one: then the process
/// is to be replaced, because whatever it has is that program's or stays when it is gone.
fn who_goes<'a>(running: &[&'a Arc<Account>]) -> Option<&'a Arc<Account>> {
    let stay = running.iter().filter(|account| !account.is_leaving());
    let candidates: Vec<_> = stay.copied().collect();
    if candidates.len() < 2 {
        return None;
    }
    candidates
        .into_iter()
        .max_by_key(|account| account.let_go())
}

#[cfg(test)]
mod tests {
    use Leaves::{Ended, Nobody, Stopped};

    use super::*;
    use crate::allocator::Budget;
    use crate::outcome::Limit;
    use crate::run::tests::is_alone;

    fn bound() -> Bound {
        Bound::new(Box::new(|| Ok(0)), TABLE)
    }

    /// The bound stays the same.
    fn at(excess: isize) -> Found {
        Found {
            excess,
            held: excess,
        }
    }

    #[test]
    fn nobody_goes_for_one_look() {
        let (mut bound, now) = (bound(), Instant::now());
        let mut step = |excess| bound.step(at(excess), Nobody, false, now);
        let mut last = now;
        for (excess, goes, most) in [
            (-NOT_FAR, Step::Nothing, EVERY),
            (0, Step::Nothing, SOON),
            (1, Step::Nothing, SOON),
            (0, Step::Nothing, SOON),
            (1, Step::Nothing, SOON),
            (1, Step::One, SOON),
        ] {
            let (step, next) = step(excess);
            assert_eq!(step, goes);
            assert!((most / 5..=most).contains(&(next - now)));
            last = next;
        }
        assert_eq!(bound.next, Some(last));
    }

    /// One tenant can pay with all it has there. Of several nobody is chosen.
    #[test]
    fn strangers_get_no_company_near_the_bound_and_go_together_past_it() {
        let (mut bound, now) = (bound(), Instant::now());
        let mut step = |excess| bound.step(at(excess), Nobody, true, now).0;
        assert_eq!(step(-NOT_FAR), Step::Nothing);
        assert_eq!(step(1 - NOT_FAR), Step::Nothing);
        assert_eq!(step(-NOT_FAR), Step::Nothing);
        assert_eq!(step(1 - NOT_FAR), Step::Nothing);
        assert_eq!(step(1 - NOT_FAR), Step::NoMore);
        assert_eq!(step(0), Step::Nothing, "said once");
        assert_eq!(step(1), Step::Nothing);
        assert_eq!(step(1), Step::All);
    }

    /// Whoever hangs keeps all others from going, and nobody is to come to them meanwhile.
    #[test]
    fn strangers_get_no_company_while_somebody_leaves_past_the_bound() {
        let (mut bound, now) = (bound(), Instant::now());
        let mut step = |excess| bound.step(at(excess), Stopped, true, now).0;
        assert_eq!(step(1), Step::Nothing);
        assert_eq!(step(1), Step::NoMore);
    }

    #[test]
    fn a_step_waits_for_whoever_leaves_and_after_the_last_step_all_go() {
        let (mut bound, now) = (bound(), Instant::now());
        let mut step = |excess, leaves| bound.step(at(excess), leaves, false, now).0;
        for _ in 0..STEPS {
            for _ in 0..1000 {
                assert_eq!(step(1, Stopped), Step::Nothing);
            }
            // Two looks again.
            assert_eq!(step(1, Nobody), Step::Nothing);
            assert_eq!(step(1, Nobody), Step::One);
        }
        assert_eq!(step(1, Stopped), Step::Nothing);
        assert_eq!(step(1, Nobody), Step::Nothing);
        assert_eq!(step(1, Nobody), Step::All);
        // It fits once, and all begins anew.
        assert_eq!(step(0, Nobody), Step::Nothing);
        assert_eq!(step(1, Nobody), Step::Nothing);
        assert_eq!(step(1, Nobody), Step::One);
    }

    /// Whoever had to stop when that was over is on its way out too, and may be all that was too much.
    #[test]
    fn when_the_patience_is_over_programs_still_go_one_at_a_time() {
        let (mut bound, start) = (bound(), Instant::now());
        let (mut now, mut went) = (start, Vec::new());
        while went.len() < 2 {
            assert!(now < start + 10 * PATIENCE, "it stays there");
            let (step, next) = bound.step(at(1), Stopped, false, now);
            if step != Step::Nothing {
                assert_eq!(step, Step::One);
                went.push(now);
            }
            now = next;
        }
        assert!(went[1] - start >= PATIENCE + PATIENCE / 8);
    }

    /// Looks until all have to go, each time at what `finds` says for the time that has passed. Says when that was.
    fn until_all_go(
        are_strangers: bool,
        mut finds: impl FnMut(Duration) -> (isize, Leaves),
    ) -> Duration {
        let (mut bound, start) = (bound(), Instant::now());
        let mut now = start;
        loop {
            let passed = now - start;
            assert!(passed < 40 * PATIENCE, "it stays there");
            let (excess, leaves) = finds(passed);
            let (step, next) = bound.step(at(excess), leaves, are_strangers, now);
            if step == Step::All {
                return passed;
            }
            now = next;
        }
    }

    /// A tenant can send a new program for each that had to stop, which has let go of more than the one that holds the memory.
    #[test]
    fn whoever_goes_for_it_buys_the_others_no_second_time_like_the_first() {
        assert!(until_all_go(false, |_| (1, Ended)) < 2 * PATIENCE + EVERY);
        const EACH: isize = MIB.cast_signed();
        let mut excess = 0;
        until_all_go(false, |_| {
            excess += EACH;
            (excess, Ended)
        });
        assert!(excess < 2 * MEANWHILE + 32 * EACH, "{}", excess / EACH);
    }

    /// A tenant can start many short programs at once, so that the bound is high for a moment, and do so as often as we look: whoever
    /// knows when that is, is within the bound each time. Says how long it lasts if that is so for `lasts` of `every` microseconds.
    fn until_all_go_with_pulses(
        are_strangers: bool,
        within: isize,
        [every, lasts]: [u128; 2],
        leaves: Leaves,
    ) -> Duration {
        until_all_go(are_strangers, |passed| {
            let is_within = passed.as_micros() % every < lasts;
            (if is_within { within } else { 1 }, leaves)
        })
    }

    #[test]
    fn nobody_is_within_the_bound_only_when_somebody_looks() {
        for are_strangers in [false, true] {
            for within in [-NOT_FAR, 0] {
                for pulses in [
                    [250, 45],
                    [250, 120],
                    [125, 20],
                    [50, 10],
                    [50, 25],
                    [20, 5],
                ] {
                    let pulses = pulses.map(|ms| ms * 1000);
                    let went = until_all_go_with_pulses(are_strangers, within, pulses, Ended);
                    // With half of the time past it and one tenant that is 64 seconds, if the looks came evenly.
                    let most = if are_strangers { 5 } else { 10 };
                    assert!(went < most * PATIENCE, "{within} {pulses:?}: {went:?}");
                }
            }
        }
    }

    /// So short a time past the bound that a second look at a fixed distance from the first would never find it.
    #[test]
    fn whoever_is_past_the_bound_for_a_few_milliseconds_each_time_does_not_stay() {
        for are_strangers in [false, true] {
            for within in [-NOT_FAR, 0] {
                for leaves in [Nobody, Ended] {
                    for pulses in [[40_000, 21_000], [40_000, 24_000], [60_000, 32_000]] {
                        // It ends, which is all that this asks for.
                        until_all_go_with_pulses(are_strangers, within, pulses, leaves);
                    }
                }
            }
        }
    }

    /// Whoever is far from the bound before it is past it, and near it after that, is not to be looked at more rarely just then.
    #[test]
    fn how_far_somebody_was_from_the_bound_does_not_hide_that_it_is_past_it() {
        for are_strangers in [false, true] {
            for leaves in [Stopped, Ended] {
                for [far, past, near] in [[40, 80, 110], [42, 92, 100], [40, 102, 94]] {
                    until_all_go(are_strangers, |passed| {
                        let at = passed.as_millis() % (far + past + near);
                        let excess = if at < far {
                            -NOT_FAR
                        } else {
                            isize::from(at < far + past)
                        };
                        (excess, leaves)
                    });
                }
            }
        }
    }

    /// The looks are not at one distance from each other most of the time either.
    #[test]
    fn no_rhythm_of_pulses_lasts_much_longer_than_others() {
        const TIMES: u32 = 50;
        for every in [125_000, 187_500, 250_000] {
            let all: Duration = (0..TIMES)
                .map(|_| until_all_go_with_pulses(true, -NOT_FAR, [every, every / 2], Ended))
                .sum();
            // Half of the time past it, and a quarter of the other half comes back: 32 seconds.
            assert!(all / TIMES < 4 * PATIENCE, "{every}: {:?}", all / TIMES);
        }
    }

    /// Two had to stop, each for a little less than what may come on top, and the second does not go.
    #[test]
    fn what_came_on_top_in_all_counts_also_while_somebody_leaves() {
        let (mut bound, start) = (bound(), Instant::now());
        let mut now = start;
        let mut step = |excess, leaves| {
            let (step, next) = bound.step(at(excess), leaves, false, now);
            now = next;
            step
        };
        assert_eq!(step(1, Ended), Step::Nothing);
        for (excess, leaves) in [(MEANWHILE, Nobody), (2 * MEANWHILE, Nobody)] {
            assert_eq!(step(excess, leaves), Step::Nothing);
            assert_eq!(step(excess, leaves), Step::One);
        }
        assert_eq!(step(2 * MEANWHILE + 1, Stopped), Step::Nothing);
        // Two looks, as always.
        assert_eq!(step(2 * MEANWHILE + 2, Stopped), Step::Nothing);
        assert_eq!(step(2 * MEANWHILE + 2, Stopped), Step::All);
    }

    /// It has said that it takes no more: those inside have all their time, and one of them that ends is not to take the others with it.
    #[test]
    fn whoever_waited_until_nobody_comes_any_more_waits_again_past_the_bound() {
        // However long they are near it after that.
        for near in [Duration::ZERO, 2 * PATIENCE] {
            let (mut bound, start) = (bound(), Instant::now());
            let mut now = start;
            loop {
                let (step, next) = bound.step(at(0), Ended, true, now);
                now = next;
                if step == Step::NoMore {
                    break;
                }
                assert!(now < start + 2 * PATIENCE);
            }
            let nearly = now + near;
            while now < nearly {
                let (step, next) = bound.step(at(0), Ended, true, now);
                assert_eq!(step, Step::Nothing, "said once");
                now = next;
            }
            for _ in 0..100 {
                let (step, next) = bound.step(at(1), Ended, true, now);
                assert_eq!(step, Step::Nothing);
                now = next;
            }
        }
    }

    /// Only the time near the bound is given back when the process takes no more runs.
    #[test]
    fn whoever_was_past_the_bound_has_no_more_time_there_because_nobody_comes_any_more() {
        let (mut bound, start) = (bound(), Instant::now());
        let mut now = start;
        let mut run = |excess, leaves, lasts| {
            let (began, mut steps) = (now, Vec::new());
            while now < began + lasts && !steps.contains(&Step::All) {
                let (step, next) = bound.step(at(excess), leaves, true, now);
                steps.push(step);
                now = next;
            }
            steps.retain(|step| *step != Step::Nothing);
            (steps, now - began)
        };
        let nearly_all = PATIENCE - EVERY;
        assert_eq!(run(1, Ended, nearly_all).0, []);
        assert_eq!(run(0, Nobody, 3 * SOON).0, [Step::NoMore]);
        let (steps, went) = run(1, Ended, 2 * PATIENCE);
        assert_eq!(steps, [Step::All]);
        assert!(went < 3 * EVERY, "{went:?}");
    }

    /// What has come back is not taken off a second time when the process takes no more runs.
    #[test]
    fn whoever_was_past_the_bound_long_ago_has_all_its_time_when_nobody_comes_any_more() {
        // Past the bound once and long after that near it, or near it for long and never past it.
        for before in [
            [(1, PATIENCE / 2), (-NOT_FAR, 3 * PATIENCE)],
            [(0, PATIENCE - EVERY), (-NOT_FAR, EVERY)],
        ] {
            let (mut bound, start) = (bound(), Instant::now());
            let mut now = start;
            let mut run = |excess, leaves, lasts| {
                let (began, mut steps) = (now, Vec::new());
                while now < began + lasts {
                    let (step, next) = bound.step(at(excess), leaves, true, now);
                    steps.push(step);
                    now = next;
                }
                steps.retain(|step| *step != Step::Nothing);
                steps
            };
            for (excess, lasts) in before {
                assert_eq!(run(excess, Ended, lasts), []);
            }
            assert_eq!(run(0, Nobody, 3 * SOON), [Step::NoMore]);
            assert_eq!(run(1, Ended, PATIENCE - EVERY), []);
        }
    }

    /// Whatever the last look has found: only if nothing is used up of the patience they are further apart.
    #[test]
    fn the_looks_come_at_all_distances_and_not_only_at_some() {
        for (excess, waited, longest) in [
            (-NOT_FAR, Duration::ZERO, EVERY),
            (-NOT_FAR, PATIENCE / 2, SOON),
            (0, Duration::ZERO, SOON),
            (0, PATIENCE / 2, SOON),
            (1, PATIENCE / 2, SOON),
        ] {
            let (mut bound, start) = (bound(), Instant::now());
            let (mut least, mut most) = (EVERY, Duration::ZERO);
            for at_look in 0..500 {
                bound.waited = waited;
                let now = start + at_look * SOON;
                let distance = bound.step(at(excess), Ended, false, now).1 - now;
                (least, most) = (least.min(distance), most.max(distance));
            }
            let is_even = longest / 5 <= least && least < longest * 3 / 10;
            assert!(is_even && longest * 9 / 10 < most && most <= longest);
        }
    }

    /// While no program is there the process is within its bound, and far from it. Nobody has to go then, but a process that was
    /// past its bound before and is again takes no more runs.
    #[test]
    fn a_while_without_programs_gives_the_patience_back() {
        for (excess, are_strangers) in [(1, false), (1, true), (0, true)] {
            let (mut bound, start) = (bound(), Instant::now());
            let mut now = start;
            for round in 0..2 {
                bound.began = Some(now);
                let nearly = now + PATIENCE - EVERY;
                let mut is_first = true;
                while now < nearly {
                    let (step, next) = bound.step(at(excess), Ended, are_strangers, now);
                    let is_left_past = round == 1 && is_first && excess > 0;
                    assert_eq!(
                        step,
                        if is_left_past {
                            Step::NoMore
                        } else {
                            Step::Nothing
                        }
                    );
                    (now, is_first) = (next, false);
                }
                now += 5 * PATIENCE;
            }
        }
    }

    /// Else a program could learn from one process when another one looks.
    #[test]
    fn two_processes_do_not_look_at_the_same_moments() {
        let (one, other, now) = (bound(), bound(), Instant::now());
        let moments = |bound: &Bound| [1, 2, 3].map(|at| bound.within(EVERY, now + at * EVERY));
        assert_ne!(moments(&one), moments(&other));
    }

    /// Near the bound a tenant is within it.
    #[test]
    fn a_tenant_near_its_bound_may_pass_it_for_a_moment_at_each_end() {
        let (mut bound, start) = (bound(), Instant::now());
        let mut now = start;
        while now < start + 100 * PATIENCE {
            let is_past = (now - start).as_millis() % 1000 < 100;
            let (step, next) = bound.step(at(isize::from(is_past)), Ended, false, now);
            assert_eq!(step, Step::Nothing, "{:?}", now - start);
            now = next;
        }
    }

    /// A cache that was larger once: 546 MiB lie between what it keeps. That fits while another run has a part of the bound too. Now
    /// and then there is none, only short ones that come and go. The figures and the looks are those of a real worker with a
    /// low bound. The cache does no wrong, and it goes on only because the time comes back: docs/decisions.md, "The time past the
    /// bound of a process comes back".
    #[test]
    fn a_program_with_gaps_lives_on_because_the_time_comes_back() {
        const HELD: isize = 546 * MIB.cast_signed();
        const ALONE: isize = 416 * MIB.cast_signed();
        const WITH_ANOTHER: isize = 672 * MIB.cast_signed();
        let (mut bound, start) = (bound(), Instant::now());
        let (mut last, mut now, mut past) = (start, start, Duration::ZERO);
        while now < start + 100 * PATIENCE {
            let is_pause = (now - start).as_millis() % 1640 >= 1400;
            let (may_have, leaves) = if is_pause {
                (ALONE, Ended)
            } else {
                (WITH_ANOTHER, Nobody)
            };
            let found = Found {
                excess: HELD - may_have,
                held: HELD,
            };
            // As `step` does: each look counts for the time since the last one.
            if found.excess > 0 {
                past += now - last;
            }
            let (step, next) = bound.step(found, leaves, false, now);
            assert_eq!(step, Step::Nothing, "after {past:?} past the bound");
            (last, now) = (now, next);
        }
        assert!(past > 5 * PATIENCE, "{past:?}");
    }

    /// The bound is high for as long as a tenant has many programs there, and they can be short.
    #[test]
    fn a_moment_far_from_the_bound_is_no_new_patience() {
        for are_strangers in [false, true] {
            let mut was_far = 0;
            let went = until_all_go(are_strangers, |passed| {
                let is_far = passed.as_secs() / 5 > was_far;
                was_far += u64::from(is_far);
                (if is_far { -NOT_FAR } else { 1 }, Ended)
            });
            assert!(went < 2 * PATIENCE + 2 * EVERY, "{went:?}");
        }
        // But whoever is far from it for four times as long as it was past it has all of it again.
        let (mut bound, start) = (bound(), Instant::now());
        let mut now = start;
        while now < start + 20 * PATIENCE {
            let is_far = (now - start).as_secs() % 50 >= 10;
            let excess = if is_far { -NOT_FAR } else { 1 };
            let (step, next) = bound.step(at(excess), Ended, true, now);
            assert_eq!(step, Step::Nothing, "{:?}", now - start);
            now = next;
        }
    }

    /// Near the bound and past it is one time.
    #[test]
    fn whoever_waited_near_the_bound_has_only_the_rest_past_it() {
        let went = until_all_go(true, |passed| {
            let is_near = passed < PATIENCE - 2 * EVERY;
            (isize::from(!is_near), Ended)
        });
        assert!(went < PATIENCE + EVERY, "{went:?}");
        // Nor has it more because it says past the bound that nobody is to come any more.
        let went = until_all_go(true, |passed| {
            let is_early = passed < PATIENCE - 2 * EVERY;
            (1, if is_early { Ended } else { Stopped })
        });
        assert!(went < PATIENCE + EVERY, "{went:?}");
    }

    /// The machine can be so busy, or swap so much, that no look is in time.
    #[test]
    fn two_late_looks_are_two_looks() {
        for (are_strangers, goes) in [(false, Step::One), (true, Step::All)] {
            let (mut bound, start) = (bound(), Instant::now());
            for (at_look, expected) in [(0, Step::Nothing), (1, goes)] {
                let now = start + 10 * EVERY * at_look;
                let step = bound.step(at(1), Nobody, are_strangers, now).0;
                assert_eq!(step, expected);
            }
            // Nor does the process say after that that it takes no more.
            for at_look in 2..5 {
                let now = start + 10 * EVERY * at_look;
                let step = bound.step(at(0), Nobody, are_strangers, now).0;
                assert_eq!(step, Step::Nothing);
            }
        }
    }

    /// What was found before all programs had ended is nothing the next ones pay for. That it is still there keeps others away.
    #[test]
    fn after_a_while_without_programs_all_begins_anew() {
        let (mut bound, now) = (bound(), Instant::now());
        bound.steps = STEPS;
        assert_eq!(bound.step(at(1), Ended, false, now).0, Step::Nothing);
        let (later, much) = (now + 2 * PATIENCE, 2 * MEANWHILE);
        bound.began = Some(later);
        let steps = [(); 3].map(|()| bound.step(at(much), Ended, false, later).0);
        assert_eq!(steps, [Step::NoMore, Step::Nothing, Step::Nothing]);
        assert_eq!(bound.steps, 0);
    }

    /// Past the bound before a break and after it: ended programs have left that, and short ones with breaks between them could
    /// keep it so for ever. Nobody has to stop for that look, but nobody else comes. Whatever was there before, a process that
    /// has given back what was too much in the break is reused, and so is one that is only near the bound after it.
    #[test]
    fn past_the_bound_before_and_after_a_break_the_process_takes_no_more_runs() {
        for (before, after, are_strangers, expected) in [
            (1, 1, false, Step::NoMore),
            (1, 1, true, Step::NoMore),
            (1, -NOT_FAR, false, Step::Nothing),
            (1, 0, false, Step::Nothing),
            (0, 1, false, Step::Nothing),
            (-NOT_FAR, 1, true, Step::Nothing),
        ] {
            for leaves in [Nobody, Stopped, Ended] {
                let (mut bound, now) = (bound(), Instant::now());
                assert_eq!(
                    bound.step(at(before), leaves, are_strangers, now).0,
                    Step::Nothing
                );
                let later = now + 2 * EVERY;
                bound.began = Some(later);
                let step = bound.step(at(after), leaves, are_strangers, later).0;
                assert_eq!(
                    step, expected,
                    "{before} {after} {are_strangers} {leaves:?}"
                );
                if expected == Step::NoMore {
                    // It is said once, and nothing else follows from it after the next break.
                    let even_later = bound.next.unwrap() + 2 * EVERY;
                    bound.began = Some(even_later);
                    let again = bound.step(at(after), leaves, are_strangers, even_later).0;
                    assert_eq!(again, Step::Nothing);
                }
            }
        }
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
                let (step, next) = bound.step(at(1), Stopped, are_strangers, now);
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
            let mut step = |excess| bound.step(at(excess), Stopped, are_strangers, now).0;
            for excess in [1000, 2000, 500, 500 + MEANWHILE, 600] {
                assert_eq!(step(excess), Step::Nothing);
            }
            assert_eq!(step(501 + MEANWHILE), Step::Nothing);
            assert_eq!(step(501 + MEANWHILE), goes);
            // When it fits, that is forgotten.
            step(0);
            for _ in 0..3 {
                assert_eq!(step(501 + MEANWHILE), Step::Nothing);
            }
        }
    }

    /// Much came on top while somebody was on its way out, so one had to stop. Until that one is gone too the same is still there.
    #[test]
    fn what_came_on_top_costs_one_program_and_not_all_the_others() {
        let (mut bound, start) = (bound(), Instant::now());
        let mut now = start;
        let mut step = |excess| {
            let (step, next) = bound.step(at(excess), Stopped, false, now);
            now = next;
            step
        };
        assert_eq!(step(1), Step::Nothing);
        assert_eq!(step(2 + MEANWHILE), Step::Nothing);
        assert_eq!(step(2 + MEANWHILE), Step::One);
        for _ in 0..20 {
            assert_eq!(step(2 + MEANWHILE), Step::Nothing);
        }
        // As much once more.
        assert_eq!(step(1 + 2 * MEANWHILE), Step::Nothing);
        assert_eq!(step(3 + 2 * MEANWHILE), Step::Nothing);
        assert_eq!(step(3 + 2 * MEANWHILE), Step::All);
    }

    /// The bound falls when a run ends, and rises when one comes. Those that stay do not go for that. What really comes on top still
    /// counts.
    #[test]
    fn a_bound_that_falls_or_rises_is_nothing_on_top() {
        const MUCH: isize = MEANWHILE;
        for leaves in [Stopped, Ended] {
            for (may_have, held) in [(MUCH, 6 * MUCH), (5 * MUCH, 7 * MUCH)] {
                let (mut bound, now) = (bound(), Instant::now());
                let mut step = |may_have: isize, held: isize| {
                    let excess = held - may_have;
                    bound.step(Found { excess, held }, leaves, false, now).0
                };
                step(5 * MUCH, 5 * MUCH + 1);
                step(may_have, 5 * MUCH + 1);
                let is_on_top = held - 5 * MUCH - 1 > MEANWHILE;
                assert_eq!(step(may_have, held), Step::Nothing);
                let then = if is_on_top { Step::One } else { Step::Nothing };
                assert_eq!(step(may_have, held), then);
            }
        }
    }

    #[test]
    fn what_a_new_run_takes_of_its_part_is_nothing_on_top() {
        let (mut bound, now) = (bound(), Instant::now());
        for runs in 1..20 {
            let found = Found {
                excess: 1,
                held: runs * 2 * MEANWHILE,
            };
            let step = bound.step(found, Stopped, false, now).0;
            assert_eq!(step, Step::Nothing, "{runs}");
        }
    }

    /// The memory of a run goes a little later than its part of the bound. Nobody goes for that, and the process is not replaced
    /// for it. Then two looks have to find it.
    #[test]
    fn whoever_has_ended_has_time_to_give_its_memory_back() {
        for (are_strangers, excess, goes) in [
            (false, 1, Step::One),
            (true, 1, Step::All),
            (true, 0, Step::NoMore),
        ] {
            let (mut bound, start) = (bound(), Instant::now());
            let mut now = start;
            let mut step = |leaves| {
                let (step, next) = bound.step(at(excess), leaves, are_strangers, now);
                now = next;
                (step, next)
            };
            for _ in 0..100 {
                assert_eq!(step(Ended).0, Step::Nothing);
            }
            let first = step(Nobody).0;
            assert_eq!(first, Step::Nothing);
            assert_eq!(step(Nobody).0, goes);
        }
        // Not for ever: programs that end one after the other could keep it there.
        for (excess, goes) in [(1, Step::All), (0, Step::NoMore)] {
            let (mut bound, start) = (bound(), Instant::now());
            let mut now = start;
            while now < start + PATIENCE {
                let (step, next) = bound.step(at(excess), Ended, true, now);
                assert_eq!(step, Step::Nothing);
                now = next;
            }
            let mut steps = Vec::new();
            while !steps.contains(&goes) {
                assert!(steps.len() < 4, "{steps:?}");
                let (step, next) = bound.step(at(excess), Ended, true, now);
                steps.push(step);
                now = next;
            }
        }
    }

    /// If nobody was there to look for a while, the last look is nothing the next program pays for: it only keeps others away. But
    /// whoever only runs short programs, one after the other, does not put the second look off for ever.
    #[test]
    fn a_look_of_long_ago_does_not_count() {
        let (mut bound, now) = (bound(), Instant::now());
        // The program began when we look.
        let mut step = |after| {
            bound.began = Some(now + after);
            bound.step(at(1), Nobody, false, now + after).0
        };
        assert_eq!(step(Duration::ZERO), Step::Nothing);
        assert_eq!(step(SOON + EVERY), Step::NoMore);
        assert_eq!(step(2 * SOON + EVERY * 3 / 2), Step::One);
    }

    #[test]
    fn whoever_has_let_go_the_most_goes_and_the_last_one_with_the_process() {
        let accounts = [(20, 1), (50, 1), (40, 1), (1, 800)].map(|(let_go, keeps)| {
            let (account, buffers) = (Arc::new(Account::of(1)), Budget::new(1000 * MIB));
            account.isolate_comes(&buffers);
            for _ in 0..let_go {
                drop(buffers.hold(MIB).unwrap());
            }
            assert!(buffers.charge(keeps * MIB));
            account
        });
        let running: Vec<_> = accounts.iter().collect();
        for expected in [1, 2, 0] {
            let goes = who_goes(&running).unwrap();
            assert!(Arc::ptr_eq(goes, &accounts[expected]), "{expected}");
            goes.stop_for_all();
        }
        assert!(who_goes(&running).is_none());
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

    /// The figures in docs/api.md, under "Memory to plan for".
    #[test]
    fn the_bound_is_the_table_of_the_docs() {
        if !cfg!(feature = "ptrcomp") {
            return;
        }
        let limits = allowed(&Limits::default());
        // A Mac with an Apple chip has figures of its own there.
        let documented = if cfg!(target_os = "macos") {
            [(1, 1.8), (8, 6.6), (20, 10.8)]
        } else {
            [(1, 2.0), (8, 6.9), (20, 11.0)]
        };
        for (runs, expected) in documented {
            let sum = TABLE.sum(runs, runs * limits);
            let gib = sum as f64 / 1024.0 / MIB as f64;
            assert!((gib - expected).abs() < 0.05, "{runs}: {gib}");
        }
        // Nor does it wrap around.
        assert!(TABLE.sum(1000, 1000 << 40) > 0);
    }

    /// Each run has its limits, and no program has a part in the number of runs.
    #[test]
    fn a_run_has_its_part_of_the_bound_once() {
        if !is_alone("process::tests::a_run_has_its_part_of_the_bound_once") {
            return;
        }
        let place = |heap, buffers| {
            Place::take(&Limits {
                heap_bytes: heap,
                array_buffer_bytes: buffers,
                output_bytes: 0,
                value_bytes: 0,
                ..Limits::default()
            })
        };
        let (first, second) = (place(64, 5), place(100, 0));
        assert_eq!(places(), (2, 169));
        drop(first.hand_on());
        drop(first.hand_on());
        assert_eq!(places(), (1, 100));
        drop((first, second));
        assert_eq!(places(), (0, 0));
        // Several without a limit can be there together.
        let without = [(); 3].map(|()| place(0, usize::MAX));
        assert_eq!(places(), (3, 3 << 40));
        drop(without);
    }

    /// Whoever allows a program large values or much output allows the process that memory too.
    #[test]
    fn what_a_run_may_write_and_send_is_a_part_of_the_bound() {
        if !is_alone("process::tests::what_a_run_may_write_and_send_is_a_part_of_the_bound") {
            return;
        }
        let place = |output_bytes, value_bytes| {
            Place::take(&Limits {
                heap_bytes: 64,
                array_buffer_bytes: 5,
                output_bytes,
                value_bytes,
                ..Limits::default()
            })
        };
        let run = place(1000, 100);
        assert_eq!(places(), (1, 69 + 2 * 1100));
        drop(run);
        let without = [(); 3].map(|()| place(usize::MAX, u32::MAX));
        assert!(places().1 < 1 << 50);
        drop(without);
        assert_eq!(places(), (0, 0));
    }

    /// A text that comes or goes while the system is asked is not on one side only.
    #[test]
    fn what_comes_or_goes_while_we_ask_counts() {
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

    #[test]
    fn whoever_comes_to_an_empty_process_pays_for_no_look_of_before() {
        if !is_alone("process::tests::whoever_comes_to_an_empty_process_pays_for_no_look_of_before")
        {
            return;
        }
        bound_process(|| Ok(1 << 50));
        let (runs, start) = (Arc::new(Account::of(1)), Instant::now());
        let looks = |began, now| act(look(now).unwrap(), &[&runs], began, now).1;
        assert_eq!(looks(Some(start), start), None);
        let later = start + 10 * EVERY;
        // It goes on, and nobody else comes: the process was past its bound before too.
        assert_eq!(looks(Some(later), later), Some(WornOut { all_go: false }));
        let all_go = Some(WornOut { all_go: true });
        assert_eq!(looks(Some(later), later + SOON), all_go);
    }

    /// When the only program of a tenant has to go, that is the end of the process, as when all have to.
    #[test]
    fn whoever_comes_after_the_last_one_had_to_go_goes_with_the_process() {
        if !is_alone(
            "process::tests::whoever_comes_after_the_last_one_had_to_go_goes_with_the_process",
        ) {
            return;
        }
        bound_process(|| Ok(1 << 50));
        let start = Instant::now();
        let looks = |at_look| {
            let now = start + at_look * SOON;
            act(look(now).unwrap(), &[&Arc::new(Account::of(1))], None, now).1
        };
        assert_eq!(looks(0), None);
        for at_look in 1..4 {
            assert_eq!(looks(at_look), Some(WornOut { all_go: true }), "{at_look}");
            assert!(lock(&BOUND).as_ref().unwrap().is_worn_out);
        }
    }

    /// Nobody was chosen, so the others wait no longer for that one, and what has come on top stays on top.
    #[test]
    fn nobody_gets_more_patience_for_a_last_one_that_had_to_go() {
        if !is_alone("process::tests::nobody_gets_more_patience_for_a_last_one_that_had_to_go") {
            return;
        }
        static HELD: AtomicUsize = AtomicUsize::new(1 << 50);
        bound_process(|| Ok(HELD.load(Ordering::Relaxed) as u64));
        let start = Instant::now();
        let looks = |at_look, running: &[&Arc<Account>]| {
            let now = start + at_look * SOON;
            act(look(now).unwrap(), running, None, now).1
        };
        let [last, next, after_that] = [(); 3].map(|()| Arc::new(Account::of(1)));
        assert_eq!(looks(0, &[&last]), None);
        HELD.fetch_add(MEANWHILE.cast_unsigned() + MIB, Ordering::Relaxed);
        let all_go = Some(WornOut { all_go: true });
        assert_eq!(looks(1, &[&last]), all_go);
        assert_eq!(lock(&BOUND).as_ref().unwrap().steps, 0);
        // It has not heard that yet when one comes that was on its way.
        last.stop_for_all();
        assert_eq!(looks(2, &[&last, &next]), all_go);
        // The least there was is known also if it is from a look that chose nobody.
        HELD.fetch_sub(2 * MEANWHILE.cast_unsigned(), Ordering::Relaxed);
        assert_eq!(looks(3, &[&next]), all_go);
        HELD.fetch_add(MEANWHILE.cast_unsigned() + MIB, Ordering::Relaxed);
        next.stop_for_all();
        assert_eq!(looks(4, &[&next, &after_that]), all_go);
    }

    /// One thread says that a program has ended, and another that its isolate is gone.
    #[test]
    fn an_isolate_can_be_gone_before_it_is_said_that_it_leaves() {
        if !is_alone("process::tests::an_isolate_can_be_gone_before_it_is_said_that_it_leaves") {
            return;
        }
        one_is_gone(true);
        assert!(!is_anybody_leaving());
        one_leaves();
        assert!(!is_anybody_leaving());
        one_leaves();
        assert!(is_anybody_leaving());
    }

    /// V8 may keep its pages for a while, and nobody is to go for those.
    #[test]
    fn a_state_that_was_loaded_ahead_is_in_the_bound_and_goes_like_a_program() {
        if !is_alone(
            "process::tests::a_state_that_was_loaded_ahead_is_in_the_bound_and_goes_like_a_program",
        ) {
            return;
        }
        let ahead = Ahead::new(300 * MIB);
        assert_eq!((all_known(), GONE.load(Ordering::Relaxed)), (300 * MIB, 0));
        drop(ahead);
        assert_eq!((all_known(), GONE.load(Ordering::Relaxed)), (0, 1));
        // Nothing of it goes if a run gets it.
        Ahead::new(300 * MIB).give();
        assert_eq!((all_known(), GONE.load(Ordering::Relaxed)), (0, 1));
    }

    /// What the system says is from before then, and its memory may be in it. So may the pages that V8 keeps of it.
    #[test]
    fn nobody_goes_before_the_memory_of_a_program_that_has_gone_is_back() {
        if !is_alone(
            "process::tests::nobody_goes_before_the_memory_of_a_program_that_has_gone_is_back",
        ) {
            return;
        }
        const MUCH: u64 = 1 << 50;
        bound_process(|| Ok(MUCH));
        let comes = || {
            let account = Arc::new(Account::of(1));
            account.isolate_comes(&Budget::new(MIB));
            account
        };
        let (stays, mut now) = (comes(), Instant::now());
        let mut looks = |goes: Option<&Account>| {
            let looked = look(now).unwrap();
            if let Some(goes) = goes {
                goes.isolate_goes();
            }
            let (next, worn_out) = act(looked, &[&stays], None, now);
            now = next.unwrap();
            worn_out
        };
        let ended = comes();
        ended.ends();
        // Its isolate is there.
        for _ in 0..5 {
            assert_eq!(looks(None), None);
        }
        // It is gone, but not when the system was asked.
        assert_eq!(looks(Some(&ended)), None);
        // V8 has its pages. The thread that sees to that is not there in this test.
        for _ in 0..5 {
            assert_eq!(looks(None), None);
        }
        // There may be no room for that.
        assert!(kept_pages::give_back_what_is_asked_for(|| false));
        for _ in 0..5 {
            assert_eq!(looks(None), None);
        }
        assert!(kept_pages::give_back_what_is_asked_for(|| true));
        assert_eq!(looks(None), None);
        assert_eq!(looks(None), Some(WornOut { all_go: true }));
    }

    /// Whichever comes first: a thread can be given up before its isolate is there.
    #[test]
    fn an_isolate_leaves_from_the_end_of_its_program_on() {
        if !is_alone("process::tests::an_isolate_leaves_from_the_end_of_its_program_on") {
            return;
        }
        let counts = || {
            (
                LEAVING.load(Ordering::Relaxed),
                GONE.load(Ordering::Relaxed),
            )
        };
        let account = Account::of(1);
        account.isolate_comes(&Budget::new(MIB));
        assert_eq!(counts(), (0, 0));
        account.ends();
        account.ends();
        assert_eq!(counts(), (1, 0));
        account.isolate_goes();
        assert_eq!(counts(), (0, 1));
        let late = Account::of(1);
        late.ends();
        assert_eq!(counts(), (0, 1));
        late.isolate_comes(&Budget::new(MIB));
        assert_eq!(counts(), (1, 1));
        late.isolate_goes();
        assert_eq!(counts(), (0, 2));
    }
}
