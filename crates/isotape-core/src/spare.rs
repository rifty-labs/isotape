//! One isolate ahead: made before there is a run for it, so that the run need not wait for that.
//!
//! It is empty, or has the state of a [`Snapshot`] loaded, with a context in which nothing but our own code has run since. It
//! waits on the thread it was made on: V8
//! binds an isolate to its thread, and its limits are set when it is made. The next run with these limits that starts from the
//! same state, or like it from none, is handed
//! to that thread, whoever's it is. Until then the isolate is nobody's: no tenant, account or share is in it, and
//! [`RunIsolate::from_blank`](crate::isolate::RunIsolate::from_blank) puts in those of the run.
//!
//! - **When it is made.** On the thread of a run that came to its own end, after that was said and all of the run is
//!   gone. Nobody waits for it: a run that comes meanwhile makes its own isolate as always. And only if the last
//!   two runs of its kind, plain or from a state, had the same limits and state. So runs that always change cause no work.
//!   Nor while the programs at work leave no processor for it: it would take one from them. See [`is_busy`].
//!   [`warm_up`](crate::warm_up) and [`load_ahead`] make the first one of a process before any run, on a thread of its own. That is a
//!   guess: an empty one that the first run cannot use goes when a run is over, so that no run is slower for it.
//! - **How many.** One, or one that is being made. So for each run that ends there is at most one more isolate.
//! - **When it goes.** It has no share of the heap, so it keeps no run from being accepted. It is made only if there is
//!   room for more than it needs, see [`Room::ahead`], and a place for any large object beside it, see [`heap::has_a_place`]. It is the
//!   first thing to go when one of the two is gone. One from a state can hold much, so it goes too when no run has come for it for a while, see [`look`], with the last [`Snapshot`] of its state,
//!   and if it is large when a program has its [turn](crate::to_stop) to go past its share.
//!
//! [`let_go`] is called inside of V8, under its locks. So nothing here allocates, or calls V8, while it has the lock.

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Instant;

use isotape_protocol::KeepReady;

use crate::heap::{self, Room};
use crate::isolate::{self, Blank};
use crate::limits::HEAP_CUSHION;
use crate::program::Program;
use crate::run::{self, Running};
use crate::{
    Error, Limits, Lost, Snapshot, counts, json, kept_pages, malloc, process, wasm, wasm_places,
    watchdog,
};

/// With [`KeepReady::Auto`] a state that takes more than this once it is loaded is not loaded ahead: see [`Snapshot::takes`]. What is stored says little:
/// V8 stores a row of the same value as one number, so 400 KB can be 400 MiB.
const LARGEST_STATE: usize = 64 * 1024 * 1024;

/// Nor one that is stored in more than this. That bounds the working memory of V8 for it, which [`Snapshot::takes`] does not
/// know: the most that stayed was 2.8 times what is stored, for a state with more buffers than one can have now.
///
/// With [`KeepReady::Everything`] only the room for heaps bounds a state, see [`heap::can_be_ahead`]. The rest is memory, and the
/// service has asked for that.
const MOST_STORED: usize = 32 * 1024 * 1024;

/// A run that was accepted.
pub(crate) struct Job {
    // In this order: see `run::on_thread`.
    pub(crate) program: Program,
    pub(crate) running: Arc<Running>,
}

/// On the thread it was made on. Its fields drop in this order.
pub(crate) struct Spare {
    context: v8::Global<v8::Context>,
    blank: Blank,
    /// What V8 has opened for its state.
    pieces: Option<heap::Pieces>,
    /// The part of the bound of the process that is for its state. A run has its own.
    ahead: Option<process::Ahead>,
    /// The next one is not made before this one is gone, or a run's.
    _reserved: Reserved,
}

impl Spare {
    /// It is the isolate of a run now, which has this share.
    pub(crate) fn give_to(self, share: &heap::Share) -> (v8::Global<v8::Context>, Blank) {
        share.has_isolate();
        if let Some(pieces) = self.pieces {
            pieces.give_to(share);
        }
        if let Some(ahead) = self.ahead {
            ahead.give();
        }
        self.blank.is_of(share.slot());
        (self.context, self.blank)
    }

    /// No run had it, so its isolate goes. V8 keeps the pages of that, and may just have looked for some to close. The next isolate can be
    /// made when what this returns is gone.
    pub(crate) fn drop_isolate(self) -> Reserved {
        let Self {
            context,
            blank,
            pieces,
            ahead,
            _reserved: reserved,
        } = self;
        drop((context, blank, pieces, ahead));
        kept_pages::pages_were_left();
        reserved
    }
}

/// What is set when an isolate is made. All else is the run's.
#[derive(Clone, Copy, PartialEq)]
struct Fits {
    heap_bytes: usize,
    array_buffer_bytes: usize,
    /// [`Snapshot::number`]
    state: Option<u64>,
    /// The state is not forgotten if no run comes: [`KeepReady::Everything`]. One without a state is the same for all that want one.
    stays: bool,
}

impl Fits {
    /// `None` if no isolate is made ahead for such a run.
    fn of(program: &Program) -> Option<Self> {
        Self::with(
            &program.limits,
            program.snapshot.as_ref(),
            program.keep_ready,
        )
    }

    fn with(limits: &Limits, state: Option<&Snapshot>, keep_ready: KeepReady) -> Option<Self> {
        let is_too_large = |state: &Snapshot| match keep_ready {
            KeepReady::Nothing => true,
            KeepReady::Auto => state.takes() > LARGEST_STATE || state.len() > MOST_STORED,
            KeepReady::Everything => !heap::can_be_ahead(state.held()),
        };
        let state = match state {
            None if keep_ready == KeepReady::Nothing => return None,
            None => None,
            // V8 ends the process if the limits leave no room for the state.
            Some(state) if is_too_large(state) || !state.least_limits().fit(limits) => return None,
            Some(state) => Some(state.number()?),
        };
        Some(Self {
            heap_bytes: limits.heap_bytes,
            array_buffer_bytes: limits.array_buffer_bytes,
            state,
            stays: state.is_some() && keep_ready == KeepReady::Everything,
        })
    }

    /// One without a state is small, and stays too.
    fn may_be_forgotten(self) -> bool {
        self.state.is_some() && !self.stays
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Place {
    Empty,
    /// A thread makes one, or is about to.
    Making,
    /// It waits for a run.
    Ready,
    /// `State::job` is for it, or that run has it, but it does not count as that run's yet.
    Taken,
    /// Its thread has yet to see that it has to go.
    Unwanted,
}

/// What was asked for last.
#[derive(Clone, Copy)]
struct Last {
    fits: Option<Fits>,
    /// The one before was the same.
    came_again: bool,
}

impl Last {
    const NONE: Self = Self {
        fits: None,
        came_again: false,
    };

    fn note(&mut self, fits: Fits) {
        self.came_again = self.fits.replace(fits) == Some(fits);
    }

    fn that_came_again(&self) -> Option<Fits> {
        self.fits.filter(|_| self.came_again)
    }
}

struct State {
    is_wanted: bool,
    /// That this process may use.
    processors: usize,
    /// By all runs that were accepted.
    last: Last,
    /// By those without a state. Apart from the others, so that a service that has both kinds gets isolates for one of them.
    last_plain: Last,
    /// By those from a state.
    last_from_a_state: Last,
    place: Place,
    /// Of the isolate that has the place.
    fits: Option<Fits>,
    /// See [`heap::is_large_ahead`].
    is_large: bool,
    job: Option<Job>,
    /// No run from a state was accepted since [`look`] looked.
    is_state_seen: bool,
    /// The isolate was ready then already.
    is_spare_seen: bool,
    /// The isolate was made by [`reserve_for_the_first`] or [`load_ahead`], and no run was accepted since.
    is_for_the_first: bool,
    /// No run was ever accepted, nor a state loaded for the first.
    is_new: bool,
    /// What [`load_ahead`] was asked for while the isolate without a state had the place. The thread of that makes it next.
    next: Option<Asked>,
    /// V8 lost a thread, and the process is leaving. If it was the one with the isolate, that never goes. If not, its thread may
    /// wait for a lock of the lost one, but most likely it goes as always. After this nobody waits for that any more.
    goes_by: Option<Instant>,
}

static STATE: Mutex<State> = Mutex::new(State {
    is_wanted: false,
    processors: 1,
    last: Last::NONE,
    last_plain: Last::NONE,
    last_from_a_state: Last::NONE,
    place: Place::Empty,
    fits: None,
    is_large: false,
    job: None,
    is_state_seen: false,
    is_spare_seen: false,
    is_for_the_first: false,
    is_new: true,
    next: None,
    goes_by: None,
});
static CHANGED: Condvar = Condvar::new();

/// The isolate that was made for the first run is not for that run. It goes when a run is over, see [`RunIsOver`]. Written with
/// the lock, and read without it after each run.
static WAS_NOT_FOR_THE_FIRST: AtomicBool = AtomicBool::new(false);

/// A state to load.
struct Asked {
    fits: Fits,
    snapshot: Option<Snapshot>,
}

/// Who hears that the process has to end because of an isolate that no run waited for.
static LEAVING: OnceLock<Box<dyn Fn(Lost) + Send + Sync>> = OnceLock::new();

fn lock() -> MutexGuard<'static, State> {
    malloc::reach_ahead();
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) fn lock_for_tests() -> impl Sized {
    lock()
}

impl State {
    /// What to make one for, if one is to be made. `state`: the only one that can be loaded.
    fn fits_next(&self, state: Option<u64>) -> Option<Fits> {
        if !self.is_wanted || self.place != Place::Empty {
            return None;
        }
        // The one with a state saves more.
        let kinds = [&self.last_from_a_state, &self.last_plain];
        (kinds.into_iter().filter_map(Last::that_came_again))
            .find(|fits| fits.state.is_none() || fits.state == state)
    }

    /// The place has to be empty.
    fn reserve(&mut self, Asked { fits, snapshot }: Asked) -> Reserved {
        self.place = Place::Making;
        self.fits = Some(fits);
        self.is_large = (snapshot.as_ref()).is_some_and(|state| heap::is_large_ahead(state.held()));
        self.is_spare_seen = false;
        Reserved { fits, snapshot }
    }

    /// Nobody waits for that state any more. To be dropped without the lock: it can be large.
    fn forget_next(&mut self) -> Option<Asked> {
        let next = self.next.take();
        if next.is_some() {
            CHANGED.notify_all();
        }
        next
    }

    fn drop_spare(&mut self) {
        if matches!(self.place, Place::Making | Place::Ready) {
            self.place = Place::Unwanted;
            CHANGED.notify_all();
        }
    }

    /// Whether the isolate is about to go or to be a run's, and is nobody's only until then.
    fn is_changing_hands(&self) -> bool {
        matches!(self.place, Place::Unwanted | Place::Taken)
    }

    fn forget_state(&mut self) {
        self.last_from_a_state = Last::NONE;
    }

    /// The state of the isolate that is there or being made.
    fn state(&self) -> Option<u64> {
        self.fits.and_then(|fits| fits.state)
    }

    /// Whether [`look`] could take something away later, if no run comes.
    fn may_forget_a_state(&self) -> bool {
        let all = [self.last_from_a_state.fits, self.fits];
        all.into_iter().flatten().any(Fits::may_be_forgotten)
    }
}

/// From now on the process keeps one isolate ready for the next run, so that this run begins sooner. Off if this is not called.
///
/// It is made when a run has come to its own end, if the last two that it could have served had the same
/// [`heap_bytes`](crate::Limits::heap_bytes) and [`array_buffer_bytes`](crate::Limits::array_buffer_bytes), and both the same
/// [`Snapshot`] or none. Runs with a snapshot and runs without count apart there. It serves
/// one run that is the same in this, of any [tenant](Program::tenant). No program has run in it. While it waits it takes
/// a thread and, without a snapshot, some 1 to 3 MB. It goes when the heaps of the programs need the room, or have less than 1 GiB free in one piece. One
/// with a state of more than 16 MiB goes too when a program has to go past its share to stop, however much is free.
/// A run that finds no room waits until it is gone, but beside programs that go on no longer than for any other room: a quarter of a
/// second, then it ends with [`Outcome::NoRoom`](isotape_protocol::Outcome::NoRoom).
///
/// **With a snapshot** it has the state loaded, and what V8 needs beside it. So there is none for a state that takes more than 64 MiB then, or is stored
/// in more than 32, and it goes when no run has come for it for 15 to 30 seconds, or when the last clone of the snapshot goes.
/// One that was made twice from the same bytes counts as two.
///
/// It does not make the work less, only earlier: a process that is busy all the time gains nothing. So none is made while
/// as many programs are at work as there are processors, the next one counted too. A program that waits for a host function
/// or a timer is not at work.
///
/// **The program can ask for less or for more,** see [`Program::keep_ready`](crate::Program::keep_ready). After one with
/// [`KeepReady::Nothing`] none is made for others like it. With [`KeepReady::Everything`] the bounds of 64 and 32 MiB do
/// not hold, and the isolate does not go because no run comes. But never one that would leave a run without room that can still be
/// accepted: so none for a state that takes more than 360 MiB of the heaps. If the pages that V8 keeps of the run before are in the way, it
/// is told to give them back.
///
/// `leaving`: V8 could not go on while it made such an isolate, or an empty one that no run waited for either: that of
/// [`warm_up`](crate::warm_up), or one that is made now and then so that V8 gives back memory. So **the process has to end
/// soon**. The same goes as for [`Outlet::leaving`](crate::Outlet::leaving), only that no run fails by it at once. That can happen if
/// programs fill the range that all heaps share just while a state with a large object is loaded, or if that range has no
/// place left for an empty isolate. Without this function the process ends at once then, with all runs in it. So it can
/// in any case if the system refuses V8 the memory, or if no other isolate is in the process: see `die` of [`start_v8`](crate::start_v8).
///
/// Asks the system how many processors there are for this process, so call it before the process gives up its access
/// to files. If the system does not say, it counts as one.
///
/// Call it once: of a second call only the number of processors counts, and `leaving` stays the first one.
///
/// ```
/// // The shortest that is right. To let the other runs end first, wake a thread here that ends the process after some
/// // seconds. Do that before anything that can wait, such as a line to stderr.
/// isotape_core::keep_a_spare(|_| std::process::abort());
/// ```
pub fn keep_a_spare(leaving: impl Fn(Lost) + Send + Sync + 'static) {
    // Whoever calls this twice has said it already.
    let _ = LEAVING.set(Box::new(leaving));
    keep_a_spare_beside(std::thread::available_parallelism().map_or(1, usize::from));
}

/// The same for so many processors, after [`keep_a_spare`]. For tests.
#[doc(hidden)]
pub fn keep_a_spare_beside(processors: usize) {
    let mut state = lock();
    state.is_wanted = true;
    state.processors = processors;
}

/// Whether the programs at work need all the processors, once the next run is there. A process that runs nothing else is
/// never busy: it has nothing to do but this.
///
/// Those that wait are asked only here, once for each isolate that could be made. For that a program notes that it waits in
/// memory of its own, and nothing is written that programs share.
fn is_busy(processors: usize) -> bool {
    let at_work = heap::how_many_run().saturating_sub(watchdog::how_many_wait());
    at_work > 0 && at_work + 1 >= processors
}

/// Nothing begins in this process any more, or nothing new should.
pub(crate) fn keep_none() {
    let mut state = lock();
    state.is_wanted = false;
    state.drop_spare();
}

/// Others need the room. Returns before it is there. V8 can keep the pages of its state, and its thread does not empty V8's store:
/// whoever waits for the room hears when the isolate is gone, and does so.
pub(crate) fn let_go() {
    lock().drop_spare();
}

/// The same for a program that has its turn to go past its share: a small one is hardly in its way.
pub(crate) fn let_go_if_large() {
    let mut state = lock();
    if state.is_large {
        state.drop_spare();
    }
}

/// Whether it has to go and is not gone yet.
pub(crate) fn is_going() -> bool {
    lock().place == Place::Unwanted
}

/// If it has to go: returns when it is gone. Else a program could be refused memory only because of it. One that is still being
/// made has to be finished first. That takes no longer than any run from its state waits for the same.
///
/// If a run was just handed it: returns when it is that run's, or gone. Until then it counts as nobody's, beside the share of the
/// run. That takes next to no time: a run that has to wait for others gives it up before. Only while the process says that it is
/// leaving the run keeps it until that is said.
///
/// Whether it had to wait. That is not on the time of the program on this thread.
pub(crate) fn wait_until_it_is_gone() -> Wait {
    if !lock().is_changing_hands() {
        return Wait::NotNeeded;
    }
    isolate::stand_still(sleep_until_it_is_gone)
}

fn sleep_until_it_is_gone() -> Wait {
    let mut state = lock();
    while state.is_changing_hands() {
        let left = (state.goes_by).map(|by| by.saturating_duration_since(Instant::now()));
        if left.is_some_and(|left| left.is_zero()) {
            return Wait::InVain;
        }
        #[cfg(all(test, feature = "ptrcomp"))]
        tests::WAITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        state = match left {
            None => CHANGED.wait(state).unwrap_or_else(PoisonError::into_inner),
            Some(left) => {
                let woken = CHANGED.wait_timeout(state, left);
                woken.unwrap_or_else(PoisonError::into_inner).0
            }
        };
    }
    Wait::Over
}

/// See [`wait_until_it_is_gone`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Wait {
    /// None had to go.
    NotNeeded,
    /// It is gone.
    Over,
    /// It is still there [some time](heap::FREED_WITHIN) after a thread was lost. It may never go then, and the process ends
    /// soon.
    InVain,
}

/// V8 could not go on with an isolate that no run waited for. Its thread never comes back, and may hold a lock of V8's.
pub(crate) fn is_lost(why: Lost) {
    let Some(leaving) = LEAVING.get() else {
        // Nobody would hear of it, and nothing would ever begin here again.
        isolate::die_outside(why);
    };
    heap::leave_with_a_lost_thread(|| leaving(why));
}

/// The isolate has to go, and whoever waits for that does so for a while only from now on. The first loss counts: after that none
/// is made.
pub(crate) fn a_thread_is_lost() {
    let by = Instant::now() + heap::FREED_WITHIN;
    let mut state = lock();
    state.goes_by.get_or_insert(by);
    // Not only when the service has heard of the loss: that can take longer.
    state.drop_spare();
    drop(state);
    CHANGED.notify_all();
}

/// As [`heap::get_ready`]: under the lock a program inside of V8 could be lost for that memory, see [`let_go`].
pub(crate) fn get_ready() {
    drop(lock());
    CHANGED.notify_all();
}

/// No program can start from this state any more.
pub(crate) fn state_is_gone(number: u64) {
    let _next;
    let mut state = lock();
    let is_it = |fits: Option<Fits>| fits.is_some_and(|fits| fits.state == Some(number));
    if is_it(state.next.as_ref().map(|next| next.fits)) {
        _next = state.forget_next();
    }
    if is_it(state.last_from_a_state.fits) {
        state.forget_state();
    }
    if is_it(state.fits) {
        state.drop_spare();
    }
}

/// Nothing is kept of a state that no run has come for between two looks, unless the service wants [`KeepReady::Everything`]. Without that, a tenant with a run now and then would
/// keep the memory for good, and pay for loads that nobody uses. What the thread of [`kept_pages`] does each time: that is its
/// clock. Whether there is something to look for again.
pub(crate) fn look() -> bool {
    let mut state = lock();
    let may_go = |fits: Option<Fits>| fits.is_some_and(Fits::may_be_forgotten);
    if std::mem::replace(&mut state.is_state_seen, true) && may_go(state.last_from_a_state.fits) {
        state.forget_state();
    }
    if may_go(state.fits)
        && state.place == Place::Ready
        && std::mem::replace(&mut state.is_spare_seen, true)
    {
        state.drop_spare();
    }
    state.may_forget_a_state()
}

pub(crate) fn may_forget_a_state() -> bool {
    lock().may_forget_a_state()
}

/// Hands the run to the spare isolate. Gives it back if there is none for it.
pub(crate) fn give(job: Job) -> Option<Job> {
    let fits = Fits::of(&job.program);
    let _next;
    let mut state = lock();
    state.is_new = false;
    // It was a guess, and no other run of this process need be like it either.
    if std::mem::take(&mut state.is_for_the_first) {
        if state
            .next
            .as_ref()
            .is_some_and(|next| Some(next.fits) != fits)
        {
            _next = state.forget_next();
        }
        let finds_it = state.fits == fits;
        if state.state().is_some() {
            if !finds_it {
                state.drop_spare();
            }
        } else if state.place == Place::Making || state.place == Place::Ready && !finds_it {
            // Not now: V8 would take it down beside this run, and make that slower.
            WAS_NOT_FOR_THE_FIRST.store(true, Ordering::Relaxed);
        }
    }
    let Some(fits) = fits else {
        return Some(job);
    };
    let is_from_a_state = fits.state.is_some();
    if !state.is_wanted {
        return Some(job);
    }
    state.last.note(fits);
    let last = if is_from_a_state {
        state.is_state_seen = false;
        &mut state.last_from_a_state
    } else {
        &mut state.last_plain
    };
    last.note(fits);
    let came_again = last.came_again;
    let job = if state.place != Place::Ready {
        Some(job)
    } else if state.fits == Some(fits) {
        state.place = Place::Taken;
        state.job = Some(job);
        None
    } else {
        // The end of this run makes the place free for one that fits. If runs of both kinds take turns, that would be
        // work for nothing: each would drop what is there for the other.
        let is_same_kind = state.state().is_some() == is_from_a_state;
        if came_again && (state.last.came_again || is_same_kind) {
            state.drop_spare();
        }
        Some(job)
    };
    // Before that the thread would wake to find the lock taken, and sleep once more.
    drop(state);
    if job.is_none() {
        CHANGED.notify_all();
    }
    if is_from_a_state {
        kept_pages::look_from_now_on();
    }
    job
}

/// Goes when a run has come to its end, however it did. If the isolate that was made for the first run was not for that, it goes
/// too: without this each tenant with a single run would keep one. It stays if the last two runs without a state were like it: one
/// would be made for the next then, see [`State::fits_next`].
pub(crate) struct RunIsOver;

impl Drop for RunIsOver {
    fn drop(&mut self) {
        if WAS_NOT_FOR_THE_FIRST.load(Ordering::Relaxed) {
            let mut state = lock();
            // Another one may have the place by now.
            if WAS_NOT_FOR_THE_FIRST.swap(false, Ordering::Relaxed)
                && state.last_plain.that_came_again() != state.fits
            {
                state.drop_spare();
            }
        }
    }
}

/// The place for an isolate without a state, for a first run with the usual [`Limits`]. `None` if there was a run already, or a
/// state is loaded for the first, or none is wanted.
pub(crate) fn reserve_for_the_first() -> Option<Reserved> {
    let fits = Fits::with(&Limits::default(), None, KeepReady::Auto)?;
    let mut state = lock();
    if !state.is_wanted || !state.is_new || state.place != Place::Empty {
        return None;
    }
    // It counts as no run. So after a single one none is made.
    state.is_for_the_first = true;
    Some(state.reserve(Asked {
        fits,
        snapshot: None,
    }))
}

/// Loads this state now, in a process that has had no run yet, for a first run from it with these limits. That run then finds its
/// isolate there, if it does not come before the state is loaded. A first run that differs in one of the two, or in its
/// [`KeepReady`], which is [`Everything`](KeepReady::Everything) here, does not wait for the load: it makes its own isolate, and
/// this one goes.
///
/// The isolate of [`warm_up`](crate::warm_up) goes first, if that was called before.
///
/// Returns at once. Loads nothing without [`keep_a_spare`], after any run, after a call of this that did load a state, or if the
/// state is too large for it or the limits are too small, see [`Program::keep_ready`].
///
/// ```
/// use isotape_core::{Limits, Setup, Snapshot};
///
/// // Once, when the process begins.
/// isotape_core::keep_a_spare(|_| std::process::abort());
/// # fn first(snapshot: &Snapshot) -> Result<(), isotape_core::Error> {
/// isotape_core::load_ahead(snapshot, &Limits::default())?;
/// # Ok(())
/// # }
/// ```
pub fn load_ahead(snapshot: &Snapshot, limits: &Limits) -> Result<(), Error> {
    limits.check()?;
    run::start_engine()?;
    let Some(fits) = Fits::with(limits, Some(snapshot), KeepReady::Everything) else {
        return Ok(());
    };
    let asked = Asked {
        fits,
        snapshot: Some(snapshot.for_a_spare()),
    };
    let reserved = {
        let mut state = lock();
        if !state.is_wanted || !state.is_new {
            return Ok(());
        }
        state.is_new = false;
        state.is_for_the_first = true;
        // Counts as one run from it, so the next one is loaded after the first run already.
        state.last_from_a_state.note(fits);
        if state.place == Place::Empty {
            state.reserve(asked)
        } else {
            // As long as no run has come, that can only be the one without a state.
            state.next = Some(asked);
            state.drop_spare();
            return Ok(());
        }
    };
    run::on_a_thread_ahead(reserved)
}

/// The place for the state that was asked for meanwhile. The thread of the isolate without one asks, once that is gone. If a run
/// took the place since, it knows better what is needed, and the state is forgotten.
pub(crate) fn reserve_next() -> Option<Reserved> {
    let _next;
    let mut state = lock();
    if state.place == Place::Empty && state.is_wanted && state.goes_by.is_none() {
        let asked = state.next.take()?;
        return Some(state.reserve(asked));
    }
    _next = state.forget_next();
    None
}

/// The place for a spare one, which this thread will make. It is free again when this goes.
pub(crate) struct Reserved {
    fits: Fits,
    snapshot: Option<Snapshot>,
}

/// A run from `snapshot`, or from none, has come to its end on this thread. Whether to make a spare isolate here once all of
/// it is gone.
pub(crate) fn reserve(snapshot: Option<&Snapshot>) -> Option<Reserved> {
    let number = snapshot.and_then(Snapshot::number);
    let processors = {
        let state = lock();
        state.fits_next(number)?;
        state.processors
    };
    // Without the lock, which is taken inside of V8 too.
    if is_busy(processors) {
        return None;
    }
    let mut state = lock();
    let fits = state.fits_next(number)?;
    let snapshot = snapshot.filter(|_| fits.state.is_some());
    Some(state.reserve(Asked {
        fits,
        snapshot: snapshot.map(Snapshot::for_a_spare),
    }))
}

impl Reserved {
    /// Makes it, and waits until there is a run for it. `None` if it has to go before that.
    pub(crate) fn make(self) -> Option<(Job, Spare)> {
        // The state may have gone with the run.
        if lock().place == Place::Unwanted {
            return None;
        }
        let spare = isolate::for_no_run(|| Spare::make(self))?;
        spare.wait()
    }
}

impl Drop for Reserved {
    fn drop(&mut self) {
        // First: whoever sees that the place is empty knows that nothing is left of the state here.
        self.snapshot = None;
        let mut state = lock();
        let had_to_go = state.place == Place::Unwanted;
        if had_to_go {
            // Its isolate is gone, or was never made. Before anybody can see that the place is empty.
            heap::is_given_up();
        }
        state.place = Place::Empty;
        state.fits = None;
        WAS_NOT_FOR_THE_FIRST.store(false, Ordering::Relaxed);
        CHANGED.notify_all();
        drop(state);
        if had_to_go {
            heap::wake();
        }
    }
}

impl Spare {
    /// Waits until there is a run for it. `None` if it has to go before that.
    pub(crate) fn wait(self) -> Option<(Job, Self)> {
        let mut state = lock();
        if state.place == Place::Making {
            state.place = Place::Ready;
            CHANGED.notify_all();
        }
        loop {
            match state.place {
                Place::Taken if state.job.is_some() => {
                    return state.job.take().map(|job| (job, self));
                }
                Place::Unwanted => {
                    drop(state);
                    counts::spare_dropped();
                    // Runs that wait hear of it when that goes.
                    self.drop_isolate();
                    return None;
                }
                _ => state = CHANGED.wait(state).unwrap_or_else(PoisonError::into_inner),
            }
        }
    }

    /// `None` if there is too little room.
    fn make(mut reserved: Reserved) -> Option<Self> {
        let Fits {
            heap_bytes,
            array_buffer_bytes,
            stays,
            ..
        } = reserved.fits;
        let snapshot = reserved.snapshot.take();
        let is_from_a_state = snapshot.is_some();
        let state = snapshot.as_ref().map_or(0, |state| state.held().addresses);
        let take_room = || {
            if !heap::has_a_place(state) {
                return None;
            }
            match &snapshot {
                None => Room::ahead(heap::ENOUGH_FOR_A_SPARE),
                Some(snapshot) => Room::ahead_for_a_state(snapshot.held()),
            }
        };
        // Programs that make a module can come to wait until this one is gone. So nothing here may wait for them.
        let _collections = wasm_places::Ahead::if_there_is_room()?;
        let mut room = take_room();
        if room.is_none()
            && let Some(snapshot) = snapshot.as_ref().filter(|_| stays)
            && heap::empty_the_store_ahead_for(snapshot.held())
        {
            // That took a while, and loading cannot be broken off. A run may wait for the room by now.
            if is_going() {
                return None;
            }
            room = take_room();
        }
        let room = room?;
        let pieces = is_from_a_state.then(heap::Pieces::note);
        let fills = snapshot.as_ref().map(Snapshot::fills);
        let ahead = fills.map(process::Ahead::new);
        // Before the isolate: if something here panics, that goes first, and V8 still has the address of this until then.
        let is_full = Cell::new(false);
        let mut blank = Blank::ahead(heap_bytes, array_buffer_bytes, snapshot);
        let data = std::ptr::from_ref(&is_full).cast_mut().cast();
        blank.isolate.add_near_heap_limit_callback(is_near, data);
        let context = {
            v8::scope!(let scope, &mut blank.isolate);
            let context = if is_from_a_state {
                counts::context_ahead_from_a_state(scope)
                    .expect("a snapshot has a context at index 0")
            } else {
                counts::context_ahead(scope)
            };
            let scope = &mut v8::ContextScope::new(scope, context);
            if is_from_a_state {
                wasm::open_in_snapshot(scope)
            } else {
                // Where nobody warms the process up, this is the first isolate in which no program and no setup has run. Without
                // the forms each compiles what it needs. Before `open` and `make`, which take them.
                let _ = json::make_form(scope);
                let _ = wasm::make_form(scope);
                run::open(scope).and_then(|()| json::make(scope))
            }
            .expect("no program has run in this context yet that could make this fail");
            v8::Global::new(scope, context)
        };
        // 0: the limit stays as it is.
        (blank.isolate).remove_near_heap_limit_callback(is_near, 0);
        drop(room);
        let spare = Self {
            context,
            blank,
            pieces,
            ahead,
            _reserved: reserved,
        };
        if is_full.get() {
            // The run makes its own, and is stopped there if its limit is too small.
            counts::spare_dropped();
            heap::give_up(spare.drop_isolate());
            return None;
        }
        Some(spare)
    }
}

/// V8 calls this when the heap is about to go over its limit while the isolate is made. Without more room it would lose the
/// thread.
unsafe extern "C" fn is_near(is_full: *mut c_void, _: usize, initial: usize) -> usize {
    // SAFETY: it is the `Cell` of `Spare::make`. That takes this callback away before the `Cell` goes, and if it panics before, the
    // isolate goes first, since it was declared later. V8 calls this on the isolate's own thread.
    unsafe { &*is_full.cast::<Cell<bool>>() }.set(true);
    initial + HEAP_CUSHION
}

/// Whether there is a spare isolate, once it is known: waits for one that is being made or has to go. For tests: when
/// all of a run is gone, it is decided whether one will be made.
#[doc(hidden)]
pub fn has_spare() -> bool {
    let mut state = lock();
    while state.next.is_some() || !matches!(state.place, Place::Empty | Place::Ready) {
        state = CHANGED.wait(state).unwrap_or_else(PoisonError::into_inner);
    }
    state.place == Place::Ready
}

/// Whether one is being made now. For tests.
#[doc(hidden)]
pub fn is_making_a_spare() -> bool {
    lock().place == Place::Making
}

#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    use isotape_protocol::Violation;

    use super::*;
    use crate::control::{Look, MOST_STILL, STOP_GRACE};
    #[cfg(feature = "ptrcomp")]
    use crate::mappings;
    use crate::run::tests::is_alone;
    use crate::{Lost, Outlet};

    /// It goes with all that is left of its run.
    struct Silent(#[expect(dead_code, reason = "it only has to go")] mpsc::Sender<()>);

    impl Outlet for Silent {
        fn call(&self, _: u32, _: &mut Vec<u8>) {
            unreachable!("no host functions");
        }
        fn leaving(&self, _: Lost) {
            unreachable!("every program ends");
        }
        fn worn_out(&self, _: u32) {
            unreachable!("nothing is left behind");
        }
        fn ended(&self, _: Vec<u8>) {}
        fn broken(&self, violation: Violation) -> ! {
            panic!("{violation}")
        }
    }

    #[test]
    fn one_that_goes_with_a_cancelled_run_is_counted() {
        if !is_alone("spare::tests::one_that_goes_with_a_cancelled_run_is_counted") {
            return;
        }
        keep_a_spare(|_| std::process::abort());
        let start = || {
            let (alive, gone) = mpsc::channel();
            let run = crate::start(Program::new("export default 1"), Silent(alive)).unwrap();
            (run, move || assert!(gone.recv().is_err()))
        };
        while !has_spare() {
            let (run, gone) = start();
            // It keeps the outlet too.
            drop(run);
            gone();
        }
        // It gets the isolate, and cannot begin. It may wait for long, so it does not keep the place from others.
        let _hold = heap::Hold::new();
        let (run, gone) = start();
        let since = std::time::Instant::now();
        while counts::counts().spares_dropped == 0 {
            assert!(since.elapsed().as_secs() < 60, "it keeps the isolate");
            std::thread::yield_now();
        }
        run.cancel();
        drop(run);
        gone();
        assert!(!has_spare());
        assert_eq!(counts::counts().spares_dropped, 1);
    }

    /// A state is loaded for a first run, and that takes for ever. A run of another kind comes and ends meanwhile, and another
    /// after it.
    #[test]
    fn no_run_waits_for_a_state_that_is_loaded_for_another() {
        if !is_alone("spare::tests::no_run_waits_for_a_state_that_is_loaded_for_another") {
            return;
        }
        keep_a_spare(|_| std::process::abort());
        {
            let mut state = lock();
            state.is_new = false;
            state.is_for_the_first = true;
            state.place = Place::Making;
            state.fits = Some(Fits {
                state: Some(u64::MAX),
                stays: true,
                ..Fits::of(&Program::new("")).unwrap()
            });
        }
        for _ in 0..2 {
            run_one(Program::new("export default 1"));
            // It goes as soon as it is there.
            assert!(lock().place == Place::Unwanted);
        }
    }

    /// Else a program would have less in the count than one that made its isolate itself, and another tenant could go in its place.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn its_tables_count_for_the_program_that_gets_it() {
        if !is_alone("spare::tests::its_tables_count_for_the_program_that_gets_it") {
            return;
        }
        let spare = isolate::for_no_run(|| Spare::make(about_to_make_one())).unwrap();
        let share = heap::tests::share(64 << 20, heap::Held::default());
        assert_eq!(mappings::of_program(share.slot()).0, 0);
        let given = spare.give_to(&share);
        let has = mappings::of_program(share.slot()).0;
        // A segment of each of the three at least.
        assert!(has >= 3 * 2, "{has}");
        drop(given);
    }

    /// Returns when all of it is gone.
    fn run_one(program: Program) {
        let (alive, gone) = mpsc::channel();
        drop(crate::start(program, Silent(alive)).unwrap());
        assert!(gone.recv().is_err());
    }

    /// The first run comes while the process still warms up. It is like the isolate that is made there, but does not wait for it.
    /// Nobody else need come for that.
    #[test]
    fn what_comes_too_late_for_the_first_run_goes_after_it() {
        if !is_alone("spare::tests::what_comes_too_late_for_the_first_run_goes_after_it") {
            return;
        }
        keep_a_spare(|_| std::process::abort());
        let reserved = reserve_for_the_first().unwrap();
        run_one(Program::new("export default 1"));
        assert_eq!(counts::counts().isolates, 1);
        assert!(lock().place == Place::Unwanted);
        // Its thread had not begun, so it makes nothing at all.
        assert!(reserved.make().is_none());
        assert_eq!(counts::counts().isolates, 1);
        assert!(!has_spare());
    }

    /// Two runs that are like it come while the process still warms up. After two that are the same one is kept for the next.
    #[test]
    fn what_comes_too_late_for_the_first_runs_stays_if_the_next_may_want_it() {
        if !is_alone(
            "spare::tests::what_comes_too_late_for_the_first_runs_stays_if_the_next_may_want_it",
        ) {
            return;
        }
        keep_a_spare(|_| std::process::abort());
        let reserved = reserve_for_the_first().unwrap();
        // So that the second is there before the first is over.
        let hold = heap::Hold::new();
        let runs = [(); 2].map(|()| {
            let (alive, gone) = mpsc::channel();
            drop(crate::start(Program::new("export default 1"), Silent(alive)).unwrap());
            gone
        });
        drop(hold);
        for gone in runs {
            assert!(gone.recv().is_err());
        }
        assert!(lock().place == Place::Making);
        drop(reserved);
    }

    /// A state is wanted while the process still warms up. It is loaded as soon as the place is empty, if nothing came between.
    #[test]
    fn a_state_waits_for_its_place_as_long_as_somebody_may_want_it() {
        if !is_alone("spare::tests::a_state_waits_for_its_place_as_long_as_somebody_may_want_it") {
            return;
        }
        keep_a_spare(|_| std::process::abort());
        let one = crate::snapshot::tests::large();
        let bytes = one.address();
        // As if the process had just begun.
        let warms_up = |snapshot: &Snapshot| {
            {
                let mut state = lock();
                assert!(state.place == Place::Empty && state.next.is_none());
                state.is_new = true;
                state.goes_by = None;
            }
            let reserved = reserve_for_the_first().unwrap();
            load_ahead(snapshot, &Limits::default()).unwrap();
            let state = lock();
            assert!(state.place == Place::Unwanted && state.next.is_some());
            reserved
        };
        let number = one.number();

        // Nothing came between.
        let reserved = warms_up(&one);
        drop(reserved);
        let next = reserve_next().expect("somebody may want it");
        assert!(lock().place == Place::Making && next.fits.state == number);
        assert!(lock().next.is_none());
        drop(next);

        // A run of another kind, which makes it a wrong guess.
        let reserved = warms_up(&one);
        run_one(Program::new("export default 1"));
        assert!(lock().next.is_none());
        drop(reserved);
        assert!(reserve_next().is_none());

        // A lost thread: the process is leaving.
        let reserved = warms_up(&one);
        a_thread_is_lost();
        drop(reserved);
        assert!(reserve_next().is_none());
        assert!(!has_spare());

        // Nothing new should begin here.
        let reserved = warms_up(&one);
        keep_none();
        drop(reserved);
        assert!(reserve_next().is_none());
        assert!(!has_spare());
        lock().is_wanted = true;

        // The service takes the state back, and its bytes go then, not when the place is empty.
        let reserved = warms_up(&one);
        drop(one);
        assert!(lock().next.is_none());
        assert!(bytes.upgrade().is_none());
        drop(reserved);
        assert!(reserve_next().is_none());
    }

    /// The first run is from the state that is wanted, and is over before the thread of the warm-up asks for that. The thread of
    /// the run loads it for the next one then, and there is one place.
    #[test]
    fn a_state_that_a_run_has_seen_to_is_not_loaded_twice() {
        if !is_alone("spare::tests::a_state_that_a_run_has_seen_to_is_not_loaded_twice") {
            return;
        }
        keep_a_spare(|_| std::process::abort());
        let one = crate::snapshot::tests::large();
        // As if the process had just begun.
        lock().is_new = true;
        let reserved = reserve_for_the_first().unwrap();
        load_ahead(&one, &Limits::default()).unwrap();
        drop(reserved);
        let first = Program::new("export default 1").snapshot(&one);
        run_one(first.keep_ready(KeepReady::Everything));
        assert!(lock().place != Place::Empty && lock().next.is_some());
        assert!(reserve_next().is_none());
        assert!(lock().next.is_none());
    }

    #[test]
    fn who_waits_for_its_place_waits_until_it_is_gone_or_lost() {
        if !is_alone("spare::tests::who_waits_for_its_place_waits_until_it_is_gone_or_lost") {
            return;
        }
        // Nothing has to go.
        wait_until_it_is_gone();
        pretend_one();
        wait_until_it_is_gone();
        let waits = |place| {
            WAITS.store(0, Ordering::Relaxed);
            lock().place = place;
            let (says, hears) = mpsc::channel();
            std::thread::spawn(move || {
                wait_until_it_is_gone();
                says.send(0).unwrap();
            });
            somebody_waits(&hears);
            hears
        };
        // A run that was handed it has its own share, and it counts twice until it is that run's.
        for place in [Place::Unwanted, Place::Taken] {
            let hears = waits(place);
            drop(reserved(None));
            hears.recv().unwrap();
        }
        // One that is lost never goes, and its process ends soon. At once if nobody hears of it. The same goes for one whose
        // thread waits for a lock of V8's that a lost run has.
        assert!(LEAVING.set(Box::new(|_| ())).is_ok());
        let (running, _hears) = run::tests::running(0);
        let lost: [&dyn Fn(); 2] = [&|| running.lose(Lost::OutOfMemory), &|| {
            is_lost(Lost::OutOfMemory)
        }];
        for lose in lost {
            for place in [Place::Unwanted, Place::Taken] {
                lock().goes_by = None;
                let hears = waits(place);
                lose();
                hears.recv().unwrap();
            }
        }
        // Or a program that loses one thread after another would have the others wait again and again.
        let by = lock().goes_by;
        a_thread_is_lost();
        assert!(by.is_some() && lock().goes_by == by);
        // Mostly it goes all the same, and very soon. As if the time for that were not over.
        for place in [Place::Unwanted, Place::Taken] {
            lock().goes_by = Some(Instant::now() + std::time::Duration::from_secs(10_000));
            let hears = waits(place);
            drop(reserved(None));
            hears.recv().unwrap();
        }
    }

    #[test]
    fn a_run_that_waits_for_a_place_in_vain_has_not_begun() {
        if is_alone("spare::tests::a_run_that_waits_for_a_place_in_vain_has_not_begun") {
            has_not_begun_if_a_thread_is_lost(false);
        }
    }

    /// There is a place then, but to begin it would go into V8, where it could wait for a lock of the lost thread.
    #[test]
    fn nor_has_one_that_gets_its_place_when_a_thread_is_lost() {
        if is_alone("spare::tests::nor_has_one_that_gets_its_place_when_a_thread_is_lost") {
            has_not_begun_if_a_thread_is_lost(true);
        }
    }

    /// A run waits for the isolate made ahead to go, and a thread is lost meanwhile. `goes`: whether that isolate still goes. The
    /// run has not touched its state yet, so another process can take it.
    fn has_not_begun_if_a_thread_is_lost(goes: bool) {
        let state = crate::snapshot::tests::large();
        pretend_one_that_goes();
        heap::tests::leave_one_place(0);
        let (says, ended) = mpsc::channel();
        let program = Program::new("export default m.size").snapshot(&state);
        let _run = crate::start(program, OnCall(says, || ())).unwrap();
        somebody_waits(&ended);
        // The service would take "not begun" for a mistake before it hears that the process is leaving.
        let (says, may_be_said) = mpsc::channel();
        let may_be_said = Mutex::new(may_be_said);
        let isolates = counts::counts().isolates;
        let (begins, is_being_said) = mpsc::channel();
        let leaving = move |_| {
            begins.send(()).unwrap();
            may_be_said.lock().unwrap().recv().unwrap();
        };
        assert!(LEAVING.set(Box::new(leaving)).is_ok());
        if goes {
            // Or the time for that could be over before.
            lock().goes_by = Some(Instant::now() + std::time::Duration::from_secs(10_000));
        }
        let _lost = std::thread::spawn(|| is_lost(Lost::OutOfMemory));
        is_being_said.recv().unwrap();
        if goes {
            drop(reserved(None));
        }
        while heap::tests::WAIT_TO_BE_SAID.load(Ordering::Relaxed) == 0 {
            assert!(ended.try_recv().is_err(), "it did not wait for that");
            std::thread::yield_now();
        }
        says.send(()).unwrap();
        const NOT_BEGUN: u8 = 8;
        assert_eq!(ended.recv(), Ok(NOT_BEGUN));
        assert_eq!(counts::counts().isolates, isolates, "it was in V8");
    }

    #[test]
    fn a_lost_thread_makes_it_go_before_the_service_hears_of_that() {
        if !is_alone("spare::tests::a_lost_thread_makes_it_go_before_the_service_hears_of_that") {
            return;
        }
        pretend_one();
        assert!(LEAVING.set(Box::new(|_| assert!(has_to_go()))).is_ok());
        is_lost(Lost::OutOfMemory);
    }

    /// How often somebody went to sleep in [`wait_until_it_is_gone`].
    pub(crate) static WAITS: AtomicUsize = AtomicUsize::new(0);

    /// As if the isolate that is being made had a state that takes much.
    pub(crate) fn its_state_is_large() {
        lock().is_large = true;
    }

    fn pretend_one_that_goes() {
        WAITS.store(0, Ordering::Relaxed);
        pretend_one();
        let_go();
    }

    /// What `judge` says, on this thread. One is on its way out meanwhile, and `gone` happens as soon as somebody waits for that.
    pub(crate) fn with_one_that_goes<R>(
        gone: impl FnOnce() + Send,
        judge: impl FnOnce() -> R,
    ) -> R {
        pretend_one_that_goes();
        let is_over = AtomicBool::new(false);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                while WAITS.load(Ordering::Relaxed) == 0 {
                    if is_over.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::yield_now();
                }
                gone();
                drop(reserved(None));
            });
            let result = judge();
            is_over.store(true, Ordering::Relaxed);
            result
        })
    }

    /// `ended` says so if whoever should wait has come to its end without that.
    fn somebody_waits(ended: &mpsc::Receiver<u8>) {
        while WAITS.load(Ordering::Relaxed) == 0 {
            assert!(ended.try_recv().is_err(), "it did not wait");
            std::thread::yield_now();
        }
    }

    /// Says the outcome. `on_call` runs on the thread of the program.
    struct OnCall(mpsc::Sender<u8>, fn());

    impl Outlet for OnCall {
        fn call(&self, _: u32, _: &mut Vec<u8>) {
            (self.1)();
        }
        fn leaving(&self, _: Lost) {}
        fn worn_out(&self, _: u32) {}
        fn ended(&self, body: Vec<u8>) {
            _ = self.0.send(body[0]);
        }
        fn broken(&self, violation: Violation) -> ! {
            panic!("{violation}")
        }
    }

    /// The program needs room while the isolate is still on its way out. It gets it only after that.
    fn waits_until_it_is_gone(program: Program, on_call: fn()) -> u8 {
        let (says, ended) = mpsc::channel();
        let run = crate::start(program, OnCall(says, on_call)).unwrap();
        somebody_waits(&ended);
        // Or it would pay for the isolate of others with its own time.
        assert!(run.0.control.stands_still());
        drop(reserved(None));
        ended.recv().unwrap()
    }

    const OK: u8 = 0;

    /// V8 gives up at once if it finds no place for a large object of the state.
    #[test]
    fn a_run_that_may_find_no_place_for_its_state_waits_until_it_is_gone() {
        if !is_alone(
            "spare::tests::a_run_that_may_find_no_place_for_its_state_waits_until_it_is_gone",
        ) {
            return;
        }
        let state = crate::snapshot::tests::large();
        let program = || Program::new("export default m.size").snapshot(&state);
        // It can go for another reason, for instance because its state was released. Nobody pays for that who has room.
        pretend_one_that_goes();
        let (says, ended) = mpsc::channel();
        let _run = crate::start(program(), OnCall(says, || ())).unwrap();
        let outcome = loop {
            assert_eq!(WAITS.load(Ordering::Relaxed), 0);
            if let Ok(outcome) = ended.try_recv() {
                break outcome;
            }
            std::thread::yield_now();
        };
        assert_eq!(outcome, OK);

        heap::tests::leave_one_place(0);
        let before = counts::counts().isolates;
        assert_eq!(waits_until_it_is_gone(program(), || ()), OK);
        // Its own, and one that has V8 give back what it kept of the other: that can be in the way too.
        assert_eq!(counts::counts().isolates - before, 2);
    }

    /// V8 can come to the limit of a program because it finds no place, and loses the thread if there is none after that. It does
    /// not matter that a place seems to be free: it can be the one that the isolate is just giving back.
    #[test]
    fn a_program_at_its_limit_waits_until_it_is_gone() {
        if !is_alone("spare::tests::a_program_at_its_limit_waits_until_it_is_gone") {
            return;
        }
        let program = Program::new("const all = []; while (true) all.push({ all: [1, 2, 3] })");
        let limits = Limits {
            wall_time: std::time::Duration::MAX,
            cpu_time: std::time::Duration::MAX,
            ..Limits::default()
        };
        pretend_one_that_goes();
        assert_ne!(waits_until_it_is_gone(program.limits(limits), || ()), OK);
    }

    /// Among tenants that share a process a program that does not come back within a second costs them all the process. This one
    /// cannot: a large environment of another tenant is loading. That takes less than [`MOST_STILL`].
    #[test]
    fn a_program_that_waits_for_an_isolate_of_others_costs_nobody_the_process() {
        if !is_alone(
            "spare::tests::a_program_that_waits_for_an_isolate_of_others_costs_nobody_the_process",
        ) {
            return;
        }
        const HOUR: std::time::Duration = std::time::Duration::from_secs(3600);
        const LIMIT: u8 = 2;
        let program = |code| {
            let limits = Limits {
                wall_time: HOUR,
                cpu_time: HOUR,
                ..Limits::default()
            };
            Program::new(code).limits(limits).among_strangers()
        };
        let start = |program| {
            let (says, ended) = mpsc::channel();
            (crate::start(program, OnCall(says, || ())).unwrap(), ended)
        };
        pretend_one_that_goes();
        let full = program("const all = []; while (true) all.push({ all: [1, 2, 3] })");
        let (run, ended) = start(full.tenant(1));
        somebody_waits(&ended);
        // As the watchdog does later. Its limit is over, and it does not come back.
        let control = &run.0.control;
        let over = Instant::now() + HOUR;
        control.stands_still_from(over);
        let most = over + MOST_STILL;
        for at in [over, over + 2 * STOP_GRACE, most] {
            assert!(matches!(control.look(at), Look::Later(_)));
            assert!(control.is_stopped());
        }
        assert!(matches!(control.look(most + STOP_GRACE), Look::Stuck));
        let (_run, neighbour) = start(program("export default 1").tenant(2));
        assert_eq!(neighbour.recv(), Ok(OK));
        drop(reserved(None));
        assert_eq!(ended.recv(), Ok(LIMIT));
        let (_run, neighbour) = start(program("export default 1").tenant(2));
        assert_eq!(neighbour.recv(), Ok(OK), "the process is leaving");
    }

    #[test]
    fn a_program_that_finds_no_place_waits_until_it_is_gone() {
        if !is_alone("spare::tests::a_program_that_finds_no_place_waits_until_it_is_gone") {
            return;
        }
        // Each large array is cut short, and what stays of it pins its place. In the end no hole has 24 MiB.
        let program = Program::new(
            "const pins = [];
            for (let i = 0; i < 250; i++) {
                const it = new Array(24 * 262144 - 1000);
                it.length = 40_000;
                pins.push(it);
            }
            export default new Array(40 * 262144).length",
        );
        let limits = Limits {
            heap_bytes: 600 << 20,
            wall_time: std::time::Duration::MAX,
            cpu_time: std::time::Duration::MAX,
            ..Limits::default()
        };
        pretend_one_that_goes();
        // Here it was not in the way, so there is no place after that either.
        assert_ne!(waits_until_it_is_gone(program.limits(limits), || ()), OK);
    }

    #[test]
    fn a_program_that_is_counted_while_the_range_is_short_waits_until_it_is_gone() {
        if !is_alone(
            "spare::tests::a_program_that_is_counted_while_the_range_is_short_waits_until_it_is_gone",
        ) {
            return;
        }
        // Garbage, so that V8 collects it.
        let code = "export default (_, { go }) => {
            go();
            for (let i = 0; i < 400; i++) new Array(1 << 18).fill(i);
            return 1;
        }";
        let program = Program::new(code).host_function("go");
        waits_until_it_is_gone(program, || {
            heap::tests::fill_up();
            pretend_one_that_goes();
        });
    }

    /// Nobody's run is lost with it, so there is no run to report. The process must not end at once: others go on in it.
    #[test]
    fn a_thread_lost_with_one_says_that_the_process_must_go() {
        if !is_alone("spare::tests::a_thread_lost_with_one_says_that_the_process_must_go") {
            return;
        }
        const CALL: u8 = 255;
        struct Says(mpsc::Sender<u8>);
        impl Outlet for Says {
            fn call(&self, _: u32, _: &mut Vec<u8>) {
                self.0.send(CALL).unwrap();
            }
            fn leaving(&self, _: Lost) {
                unreachable!("no program is lost");
            }
            fn worn_out(&self, _: u32) {
                unreachable!("nothing is left behind");
            }
            fn ended(&self, body: Vec<u8>) {
                self.0.send(body[0]).unwrap();
            }
            fn broken(&self, violation: Violation) -> ! {
                panic!("{violation}")
            }
        }
        let start = |code: &str| {
            let (says, said) = mpsc::channel();
            (
                crate::start(Program::new(code).host_function("go"), Says(says)).unwrap(),
                said,
            )
        };
        let (leaves, left) = mpsc::channel();
        keep_a_spare(move |why| leaves.send(why).unwrap());
        let (neighbour, ends) = start("export default (_, { go }) => { go(); for (;;); }");
        assert_eq!(ends.recv(), Ok(CALL), "it has begun");
        // V8 loses a thread in one of these two ways.
        let _lost = std::thread::spawn(|| {
            isolate::for_no_run(|| isolate::lose_this_thread(Lost::OutOfMemory));
        });
        assert_eq!(left.recv(), Ok(Lost::OutOfMemory));
        let _lost = std::thread::spawn(|| isolate::for_no_run(|| isolate::lose_in_malloc()));
        assert_eq!(left.recv(), Ok(Lost::OutOfMemory));
        const NOT_BEGUN: u8 = 8;
        assert_eq!(start("export default 1").1.recv(), Ok(NOT_BEGUN));
        assert!(ends.try_recv().is_err());
        neighbour.cancel();
        const CANCELLED: u8 = 3;
        assert_eq!(ends.recv(), Ok(CANCELLED));
    }

    /// Lost while it holds the lock, a program would keep it. This can fail on macOS only.
    #[test]
    fn a_program_that_makes_one_go_takes_no_memory() {
        if !is_alone("spare::tests::a_program_that_makes_one_go_takes_no_memory") {
            return;
        }
        keep_a_spare(|_| std::process::abort());
        // The first one: nobody has waited for it yet, or heard of it.
        lock().place = Place::Making;
        crate::malloc::without_room(&Arc::default(), let_go);
        assert!(has_to_go());
    }

    /// A place for one from this state.
    fn reserved(snapshot: Option<&Snapshot>) -> Reserved {
        let program = Program::new("");
        let fits = Fits::of(&match snapshot {
            Some(snapshot) => program.snapshot(snapshot),
            None => program,
        });
        Reserved {
            fits: fits.expect("the limits leave room for it"),
            snapshot: snapshot.map(Snapshot::for_a_spare),
        }
    }

    /// Without the size of the state it could be loaded into a range that has no place for any object more.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn one_is_made_only_if_there_is_a_place_beside_its_state() {
        if !is_alone("spare::tests::one_is_made_only_if_there_is_a_place_beside_its_state") {
            return;
        }
        let state = crate::snapshot::tests::large();
        // Enough for the largest object, but not for the state too.
        heap::tests::leave_one_place(0);
        assert!(Spare::make(reserved(None)).is_some());
        assert!(Spare::make(reserved(Some(&state))).is_none());
        heap::tests::leave_one_place(LARGEST_STATE);
        assert!(Spare::make(reserved(Some(&state))).is_some());
    }

    /// The largest object has a place, but not beside the state of the run. So the isolate that is there for others goes first.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn one_goes_before_a_run_loads_a_state_that_has_no_place() {
        if !is_alone("spare::tests::one_goes_before_a_run_loads_a_state_that_has_no_place") {
            return;
        }
        let state = crate::snapshot::tests::large();
        lock().is_wanted = true;
        let spare = std::thread::spawn(|| about_to_make_one().make().is_none());
        while !has_spare() {}
        heap::tests::leave_one_place(0);
        let (says, ended) = mpsc::channel();
        let program = Program::new("export default m.size").snapshot(&state);
        let _run = crate::start(program, OnCall(says, || ())).unwrap();
        ended.recv().unwrap();
        assert_eq!(counts::counts().spares_dropped, 1);
        assert!(spare.join().unwrap(), "it was not for this run");
    }

    /// The pages that V8 keeps can be in the only place there is. While it gives them back somebody may come who needs the room.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_large_state_gets_the_place_of_kept_pages_unless_a_run_needs_it() {
        if !is_alone(
            "spare::tests::a_large_state_gets_the_place_of_kept_pages_unless_a_run_needs_it",
        ) {
            return;
        }
        let state = crate::snapshot::tests::large();
        let make = |stays, then: fn()| {
            heap::tests::leave_one_place(0);
            let _pages = heap::tests::keep_pages();
            heap::tests::when_the_store_is_empty(move || {
                heap::tests::leave_one_place(LARGEST_STATE);
                then();
            });
            let mut reserved = reserved(Some(&state));
            reserved.fits.stays = stays;
            lock().place = Place::Making;
            Spare::make(reserved).is_some()
        };
        assert!(make(true, || ()));
        let given_up = heap::tests::given_up();
        assert!(!make(true, let_go));
        assert_eq!(heap::tests::given_up() - given_up, 1, "the run hears of it");
        assert!(!make(false, || ()), "that is not worth it");
    }

    /// One that waits, but for [`Spare::wait`].
    pub(crate) fn ready_one() -> Spare {
        let spare = Spare::make(reserved(None));
        pretend_one();
        spare.expect("there is room")
    }

    /// As if one waited.
    pub(crate) fn pretend_one() {
        lock().place = Place::Ready;
    }

    /// A thread is about to make one.
    pub(crate) fn about_to_make_one() -> Reserved {
        lock().place = Place::Making;
        reserved(None)
    }

    pub(crate) fn has_to_go() -> bool {
        is_going()
    }
}
