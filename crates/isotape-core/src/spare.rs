//! One isolate ahead: made before there is a run for it, so that the run need not wait for that.
//!
//! It is empty, with a context in which nothing but our own code has run, and it waits on the thread it was made on: V8
//! binds an isolate to its thread, and its limits are set when it is made. The next plain run with these limits is handed
//! to that thread, whoever's it is. Until then the isolate is nobody's: no tenant, account or share is in it, and
//! [`RunIsolate::from_blank`](crate::isolate::RunIsolate::from_blank) puts in those of the run.
//!
//! - **When it is made.** On the thread of a plain run that came to its own end, after that was said and all of the run is
//!   gone. Nobody waits for it: a run that comes meanwhile makes its own isolate as always. And only if the last
//!   two plain runs had the same limits, so runs whose limits always change cause no work.
//! - **How many.** One, or one that is being made. So for each run that ends there is at most one more isolate.
//! - **When it goes.** It has no share of the heap, so it keeps no run from being accepted. It is made only if there is
//!   room for more than it needs, see [`Room::ahead`], and is the first thing to go when that gets less.
//!
//! [`let_go`] is called inside of V8, under its locks. So nothing here allocates, or calls V8, while it has the lock.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::counts;
use crate::heap::{self, Room};
use crate::isolate::Blank;
use crate::program::Program;
use crate::run::{self, Running};

/// A run that was accepted.
pub(crate) struct Job {
    // In this order: see `run::on_thread`.
    pub(crate) program: Program,
    pub(crate) running: Arc<Running>,
}

/// On the thread it was made on.
pub(crate) struct Spare {
    pub(crate) context: v8::Global<v8::Context>,
    pub(crate) blank: Blank,
}

/// The limits that are set when an isolate is made. All others are the run's.
#[derive(Clone, Copy, PartialEq)]
struct Fits {
    heap_bytes: usize,
    array_buffer_bytes: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Place {
    Empty,
    /// A thread makes one, or is about to.
    Making,
    /// It waits for a run.
    Ready,
    /// `State::job` is for it.
    Taken,
    /// Its thread has yet to see that it has to go.
    Unwanted {
        /// There is little room, so its pages have to go too.
        is_tight: bool,
    },
}

struct State {
    is_wanted: bool,
    /// Of the plain run that was accepted last.
    last: Option<Fits>,
    /// Those of the one before were the same.
    came_again: bool,
    place: Place,
    /// Of the isolate that has the place.
    fits: Option<Fits>,
    job: Option<Job>,
}

static STATE: Mutex<State> = Mutex::new(State {
    is_wanted: false,
    last: None,
    came_again: false,
    place: Place::Empty,
    fits: None,
    job: None,
});
static CHANGED: Condvar = Condvar::new();

fn lock() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

impl State {
    fn drop_spare(&mut self, is_tight: bool) {
        if matches!(self.place, Place::Making | Place::Ready) {
            self.place = Place::Unwanted { is_tight };
            CHANGED.notify_all();
        }
    }
}

/// From now on the process keeps one isolate ready for the next run without a [snapshot](Program::snapshot), so that
/// this run begins sooner. Off if this is not called.
///
/// It is made when such a run has come to its own end, if the last two had the same
/// [`heap_bytes`](crate::Limits::heap_bytes) and [`array_buffer_bytes`](crate::Limits::array_buffer_bytes), and serves
/// one run with these, of any [tenant](Program::tenant). No program has run in it. While it waits it takes
/// 1 to 3 MB and a thread. It goes when the heaps of the programs need the room, and no run is refused because of it.
///
/// It does not make the work less, only earlier: a process that is busy all the time gains nothing.
///
/// ```
/// isotape_core::keep_a_spare();
/// ```
pub fn keep_a_spare() {
    lock().is_wanted = true;
}

/// Nothing begins in this process any more, or nothing new should.
pub(crate) fn keep_none() {
    let mut state = lock();
    state.is_wanted = false;
    state.drop_spare(false);
}

/// Others need the room. Returns before it is there.
pub(crate) fn let_go() {
    lock().drop_spare(true);
}

/// Hands the run to the spare isolate. Gives it back if there is none for it.
pub(crate) fn give(job: Job) -> Option<Job> {
    if job.program.snapshot.is_some() {
        return Some(job);
    }
    let fits = Fits {
        heap_bytes: job.program.limits.heap_bytes,
        array_buffer_bytes: job.program.limits.array_buffer_bytes,
    };
    let mut state = lock();
    state.came_again = state.last.replace(fits) == Some(fits);
    if state.place != Place::Ready {
        return Some(job);
    }
    if state.fits == Some(fits) {
        state.place = Place::Taken;
        state.job = Some(job);
        CHANGED.notify_all();
        return None;
    }
    if state.came_again {
        // The end of this run makes the place free for one that fits.
        state.drop_spare(false);
    }
    Some(job)
}

/// The place for a spare one, which this thread will make.
pub(crate) struct Reserved(Fits);

/// A plain run has come to its end on this thread. Whether to make a spare isolate here once all of it is gone.
pub(crate) fn reserve() -> Option<Reserved> {
    let mut state = lock();
    let fits = state.last.filter(|_| state.came_again)?;
    if !state.is_wanted || state.place != Place::Empty {
        return None;
    }
    state.place = Place::Making;
    state.fits = Some(fits);
    Some(Reserved(fits))
}

impl Reserved {
    /// Makes it, and waits until there is a run for it. `None` if it has to go before that.
    pub(crate) fn make(self) -> Option<(Job, Spare)> {
        let Some(spare) = Spare::make(self.0) else {
            set_empty(&mut lock());
            return None;
        };
        let mut state = lock();
        if state.place == Place::Making {
            state.place = Place::Ready;
            CHANGED.notify_all();
        }
        loop {
            match state.place {
                Place::Taken => {
                    let job = state.job.take().expect("`give` sets both at once");
                    set_empty(&mut state);
                    return Some((job, spare));
                }
                Place::Unwanted { is_tight } => {
                    drop(state);
                    counts::spare_dropped();
                    drop(spare);
                    if is_tight {
                        // V8 has kept its pages for the next isolate.
                        heap::empty_the_store();
                    }
                    set_empty(&mut lock());
                    return None;
                }
                _ => state = CHANGED.wait(state).unwrap_or_else(PoisonError::into_inner),
            }
        }
    }
}

fn set_empty(state: &mut State) {
    state.place = Place::Empty;
    state.fits = None;
    CHANGED.notify_all();
}

impl Spare {
    /// `None` if there is too little room.
    fn make(fits: Fits) -> Option<Self> {
        let room = Room::ahead(heap::ENOUGH_FOR_A_SPARE)?;
        let mut blank = Blank::ahead(fits.heap_bytes, fits.array_buffer_bytes);
        let context = {
            v8::scope!(let scope, &mut blank.isolate);
            let context = counts::context_ahead(scope);
            let scope = &mut v8::ContextScope::new(scope, context);
            run::open(scope)
                .expect("no program has run in this context yet that could make this fail");
            v8::Global::new(scope, context)
        };
        drop(room);
        Some(Self { context, blank })
    }
}

/// Whether there is a spare isolate, once it is known: waits for one that is being made or has to go. For tests: when
/// all of a run is gone, it is decided whether one will be made.
#[doc(hidden)]
pub fn has_spare() -> bool {
    let mut state = lock();
    while !matches!(state.place, Place::Empty | Place::Ready) {
        state = CHANGED.wait(state).unwrap_or_else(PoisonError::into_inner);
    }
    state.place == Place::Ready
}

#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) mod tests {
    use super::*;

    /// As if one waited.
    pub(crate) fn pretend_one() {
        lock().place = Place::Ready;
    }

    pub(crate) fn has_to_go() -> bool {
        matches!(lock().place, Place::Unwanted { .. })
    }
}
