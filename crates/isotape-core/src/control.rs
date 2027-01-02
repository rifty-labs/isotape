//! What reaches a run from outside while it goes on: answers, and the order to stop. One
//! [`Control`] per run, never reused.

use std::collections::VecDeque;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use isotape_protocol::Usage;

use crate::counts;
use crate::garbage::Garbage;
use crate::heap::Hold;
use crate::isolate;
use crate::malloc::{self, Account};
use crate::outcome::{GuestError, Limit};
use crate::program::{Answered, Program};
use crate::run::Outlet;
use crate::sys::ThreadClock;
use crate::watchdog;

/// The end of a run is said this long after its program was told to stop, whether it did or not.
/// V8 stops JavaScript at once, but a few of its own functions, such as `indexOf` on an object that
/// claims a length of 2^53, loop without ever looking. Nor does V8 look in each round of a loop that calls nothing but
/// its own functions: only when the function around the loop has used up a budget, which goes by bytecode and not by time.
/// In a large function, or once the loop is optimized, that can be never. `json` mends it for the two that ordinary
/// programs call like that.
pub const STOP_GRACE: Duration = Duration::from_secs(1);

/// A thread that still does not come back is lost at the latest this long after the stop, or after
/// [`STOP_GRACE`] if its program runs [`among_strangers`](crate::Program::among_strangers). Up to 5 s in which it stands still
/// because an isolate that no run waited for has to go come on top, see [`wall_time`](crate::Limits::wall_time).
pub const LOST_AFTER: Duration = Duration::from_secs(5);

/// When to stop waiting for a program that was told to stop.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Grace {
    /// Its end is said.
    pub(crate) end: Duration,
    /// It has worked so long, by [`Control::worked`], that it will not come back. Only time it had a
    /// processor counts, since on a busy machine it may have to wait for one. And not the time of full
    /// collections: when the heap is full V8 makes up to seven before it looks whether it should
    /// stop, and with a large heap that takes seconds. A `Map` that has filled 128 MiB worked for 0.3 s after the stop on
    /// GitHub's Macs, and for 0.54 s in the slowest of 363 runs.
    pub(crate) work: Duration,
    /// It will not come back, whatever it does.
    pub(crate) wall: Duration,
}

impl Grace {
    pub(crate) const USUAL: Self = Self {
        end: STOP_GRACE,
        // A little less than `end`: then the service hears of most lost programs before their
        // end, and does not give the process one more run.
        work: Duration::from_millis(900),
        wall: LOST_AFTER,
    };

    /// While its end is said and its thread is not back, all others wait. A program could do that to
    /// other tenants again and again, so among them there is no such time.
    const AMONG_STRANGERS: Self = Self {
        wall: STOP_GRACE,
        ..Self::USUAL
    };

    pub(crate) fn of(program: &Program) -> Self {
        if program.among_strangers {
            Self::AMONG_STRANGERS
        } else {
            Self::USUAL
        }
    }
}

/// So much of [`Still`] is taken off the times of a run, and no more: its wall time and its time to stop together. Else a tenant
/// could have others wait for a run of its own for ever: it brings such waits about with other runs. And the service would end the
/// process, with all runs in it: it does so once a run is this and a few seconds more past its limit, see `LATE_MS` in
/// packages/isotape/src/process.ts.
pub(crate) const MOST_STILL: Duration = Duration::from_secs(5);

/// A program whose processor time is nearly over, but which waits, would be looked at again and
/// again.
const OFTEN: Duration = Duration::from_millis(5);

/// 584 years fit.
pub(crate) fn nanos(time: Duration) -> u64 {
    time.as_nanos() as u64
}

/// The first reason to stop a run wins, nothing can stop it once it has finished, and it ends
/// once: [`finish`](Self::finish) and [`give_up`](Self::give_up) exclude each other.
///
/// These hold because deciding and calling V8's `terminate_execution` happen under one lock: when
/// `finish` returns, no thread is about to terminate this isolate any more.
pub(crate) struct Control {
    wall_time: Duration,
    cpu_time: Duration,
    /// What V8 holds for the run outside its heap.
    pub(crate) memory: Arc<Account>,
    pub(crate) garbage: Garbage,
    grace: Grace,
    accepted: Instant,
    worked: Worked,
    state: Mutex<State>,
    /// An answer came, or the order to stop.
    news: Condvar,
    /// The thread sleeps in [`wait`](Self::wait), or looks for a moment before it does. Only that thread writes it, and nobody waits for it to change.
    is_waiting: AtomicBool,
    /// The program has to stop: `state` says so too, or an exception has left a job. For loops that ask
    /// often.
    is_stopped: AtomicBool,
}

#[derive(Default)]
struct State {
    phase: Phase,
    /// What left a job. The program is told to stop, but V8's own functions still run as jobs, so its
    /// limits go on and go before it.
    thrown: Option<GuestError>,
    isolate: Option<v8::IsolateHandle>,
    started: Option<Started>,
    answers: VecDeque<Answered>,
    /// The program is in [`Outlet::reads`], and does not hear of `news` there.
    reads: Option<Arc<dyn Outlet>>,
    /// When the program was asked to collect its garbage, until it has.
    asked: Option<Instant>,
    still: Still,
}

/// How long the thread stood still for what is not the program's, see [`Control::stand_still`]. No more than [`MOST_STILL`].
#[derive(Default)]
struct Still {
    before: Duration,
    since: Option<Instant>,
}

impl Still {
    fn until(&self, now: Instant) -> Duration {
        let since = self.since.map(|since| now.saturating_duration_since(since));
        MOST_STILL.min(self.before + since.unwrap_or_default())
    }

    fn end(&mut self, now: Instant) {
        *self = Self {
            before: self.until(now),
            since: None,
        };
    }
}

/// `wall` and `cpu` are 0 if no guest code has run.
#[derive(Default)]
struct Times {
    /// From when the run was accepted to when guest code began to run, if it did. And what of [`Still`] is not in `wall`.
    waited: Duration,
    wall: Duration,
    cpu: Duration,
}

/// When guest code began to run, by both clocks.
#[derive(Clone, Copy)]
struct Started {
    at: Instant,
    clock: ThreadClock,
    cpu: Duration,
}

impl Started {
    fn cpu(&self) -> Duration {
        self.clock.now().saturating_sub(self.cpu)
    }
}

/// What a run's thread has worked, in nanoseconds of its own clock, without what full collections
/// took. No lock: V8 calls us in the middle of its work, and a thread that is lost there would
/// keep it.
#[derive(Default)]
struct Worked {
    /// In a full collection: what it had worked when that began. Else 0.
    until: AtomicU64,
    /// What the collections took that are over.
    collected: AtomicU64,
}

#[derive(Default)]
enum Phase {
    #[default]
    Running,
    Stopped {
        why: Stop,
        told: Told,
    },
    /// Its end was said, but its thread is not back. Whoever ends this phase has the hold: the thread if
    /// it comes back, or the watchdog, which must keep it until the process says that it is leaving.
    Overdue(Told, Hold),
    Finished,
}

/// The order to stop.
#[derive(Clone, Copy)]
struct Told {
    at: Instant,
    /// How long it had stood still by then.
    still: Duration,
    /// See [`Control::worked`].
    worked: Duration,
}

/// Why a run was stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    Limit(Limit),
    Cancelled,
}

/// What the end of a run says beside its result.
#[derive(Debug)]
pub(crate) struct Finish {
    pub(crate) stopped: Option<Stop>,
    /// What left a job, if nothing stopped the run.
    pub(crate) thrown: Option<GuestError>,
    /// Whether guest code has run.
    pub(crate) has_begun: bool,
    pub(crate) usage: Usage,
    /// Host calls that still waited for room. Only the thread of the program can count them, and does it last.
    pub(crate) calls_not_sent: u32,
    /// The program holds so much that its run keeps its place until the isolate is gone. The same goes for that.
    pub(crate) clears_up: bool,
}

impl Finish {
    /// Whether the run did not come to its own end.
    pub(crate) fn is_early(&self) -> bool {
        self.stopped.is_some() || self.thrown.is_some()
    }
}

/// What [`Control::look`] found.
pub(crate) enum Look {
    /// Look again then.
    Later(Instant),
    /// Say its end, and look again then.
    Overdue(Instant),
    /// It does not stop.
    Stuck,
    Finished,
}

/// Why [`Control::finish`] has nothing to say: the end of the run was said before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Late {
    /// The thread was still awaited, and now it is back.
    Back,
    /// It was given up, and the process is about to end.
    Lost,
}

/// What [`Control::give_up`] found.
pub(crate) enum GivenUp {
    /// The thread is back, or was given up before.
    Finished,
    /// The end was said before. Nothing may begin before the process says that it is leaving.
    Overdue(Hold),
    Now(Finish),
}

/// Why [`Control::wait`] returned.
pub(crate) enum News {
    Answers(VecDeque<Answered>),
    /// The time it was given has come.
    Due,
    /// Collect the garbage, and wait again: see [`Control::ask_to_collect`].
    Collect,
    Stopped,
}

impl Control {
    pub(crate) fn new(wall_time: Duration, cpu_time: Duration, memory: Account) -> Self {
        /// About 136 years. The clock can count that far from now.
        const NEVER: Duration = Duration::from_secs(u32::MAX as u64);
        let news = Condvar::new();
        // Its first use takes memory there. Under our lock the program could be lost for that, and the lock
        // with it.
        if cfg!(target_os = "macos") {
            news.notify_all();
        }
        Self {
            wall_time: wall_time.min(NEVER),
            cpu_time: cpu_time.min(NEVER),
            memory: Arc::new(memory),
            garbage: Garbage::default(),
            grace: Grace::USUAL,
            accepted: Instant::now(),
            worked: Worked::default(),
            state: Mutex::default(),
            news,
            is_waiting: AtomicBool::new(false),
            is_stopped: AtomicBool::new(false),
        }
    }

    pub(crate) fn with_grace(self, grace: Grace) -> Self {
        Self { grace, ..self }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // Whoever says that a thread is lost needs it too.
        malloc::reach_ahead();
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Guest code is about to run in `isolate`, on this thread; its time starts. Returns the start,
    /// or `None` if the run was stopped before, or its input alone holds too much memory: then nothing
    /// of it may run.
    pub(crate) fn attach(&self, isolate: v8::IsolateHandle) -> Option<Instant> {
        let clock = ThreadClock::of_this_thread();
        // Uses the lock in the handle once before it is used under ours: see `new`.
        isolate.is_execution_terminating();
        let mut state = self.lock();
        if !matches!(state.phase, Phase::Running) || self.memory.is_over() {
            return None;
        }
        state.isolate = Some(isolate);
        // Before that it was a part of the wait.
        state.still = Still::default();
        let started = state.started.insert(Started {
            at: Instant::now(),
            clock,
            cpu: clock.now(),
        });
        Some(started.at)
    }

    /// Stops the run, unless it was stopped before or has finished.
    pub(crate) fn stop(&self, why: Stop) {
        let now = Instant::now();
        if self.stop_in(&mut self.lock(), why, now) {
            // Without the lock: the watchdog takes ours while it holds its own.
            watchdog::look_by(now + self.grace.end);
        }
    }

    fn stop_in(&self, state: &mut State, why: Stop, at: Instant) -> bool {
        if !matches!(state.phase, Phase::Running) {
            return false;
        }
        // Whoever finds no room takes it for the program's own fault. Its account may have said before that it is not.
        let why = match why {
            Stop::Limit(Limit::Memory) => Stop::Limit(self.memory.limit().unwrap_or(Limit::Memory)),
            why => why,
        };
        // Before the start nobody watches it.
        let worked = state.started.map(|started| self.worked(started.clock));
        let worked = worked.unwrap_or_default();
        let still = state.still.until(at);
        let told = Told { at, still, worked };
        state.phase = Phase::Stopped { why, told };
        self.memory.mark();
        self.is_stopped.store(true, Ordering::Relaxed);
        if let Some(isolate) = &state.isolate {
            isolate.terminate_execution();
        }
        self.tell(state);
        true
    }

    /// There is news for the program, if it waits. With the lock.
    fn tell(&self, state: &State) {
        match &state.reads {
            Some(outlet) => outlet.ring(),
            None => self.news.notify_all(),
        }
    }

    /// An exception has left a job, on the run's own thread. Others are waiting, and none may run
    /// JavaScript.
    pub(crate) fn fail(&self, thrown: GuestError) {
        let mut state = self.lock();
        state.thrown.get_or_insert(thrown);
        self.is_stopped.store(true, Ordering::Relaxed);
        // Also if the run was stopped before: V8 forgets that when it asks what was thrown for its text.
        if let Some(isolate) = &state.isolate {
            isolate.terminate_execution();
        }
    }

    /// Stops the program as V8 would by itself: nobody here knows.
    #[cfg(test)]
    pub(crate) fn terminate_unseen(&self) {
        let state = self.lock();
        if let (Phase::Running, Some(isolate)) = (&state.phase, &state.isolate) {
            isolate.terminate_execution();
        }
    }

    /// Whether the program has begun, and has ended within its limits and without having been told to stop.
    pub(crate) fn has_ended_by_itself(&self) -> bool {
        let state = self.lock();
        let has_ended = matches!(state.phase, Phase::Finished) && state.started.is_some();
        has_ended && !self.is_stopped() && !self.memory.is_over()
    }

    /// Whether the program was told to stop.
    pub(crate) fn is_stopped(&self) -> bool {
        self.is_stopped.load(Ordering::Relaxed)
    }

    /// Asks the program to collect its garbage, between two of its steps or while it waits, see
    /// [`isolate::collect_if_asked`]. From another thread, with no lock of V8 held. False if the program has ended,
    /// or is about to.
    pub(crate) fn ask_to_collect(&self, now: Instant) -> bool {
        let isolate = {
            let mut state = self.lock();
            if !matches!(state.phase, Phase::Running) || self.is_stopped() {
                return false;
            }
            state.asked = Some(now);
            self.tell(&state);
            state.isolate.clone()
        };
        // Without the lock: V8 allocates for that.
        if let Some(isolate) = isolate {
            isolate.request_interrupt(isolate::collect_between_steps, ptr::null_mut());
        }
        true
    }

    /// When it was asked, if it has not collected since and still runs.
    pub(crate) fn asked_at(&self) -> Option<Instant> {
        let state = self.lock();
        state
            .asked
            .filter(|_| matches!(state.phase, Phase::Running) && !self.is_stopped())
    }

    pub(crate) fn has_collected(&self) {
        #[cfg(test)]
        tests::is_about_to_forget();
        self.lock().asked = None;
    }

    /// Whether what the program holds is about to be free: it was told to stop no longer than `patience` ago, or is told
    /// now. Not if an exception has ended it: nobody knows since when, and it hears nothing any more.
    pub(crate) fn leaves_soon(&self, now: Instant, patience: Duration) -> bool {
        match self.lock().phase {
            Phase::Running => self.memory.is_over(),
            Phase::Stopped { told, .. } => now < told.at + patience,
            Phase::Overdue(..) => false,
            Phase::Finished => true,
        }
    }

    /// `wait` is on the run's own thread, for something that is not the program's: an isolate that others left there. Its wall time
    /// stands meanwhile, and so does the time it has to stop: it cannot come back before, and all others would lose the process.
    /// For [`MOST_STILL`] in all, and not once it is [`overdue`](Self::overdue).
    pub(crate) fn stand_still<R>(&self, wait: impl FnOnce() -> R) -> R {
        // The clock is read under the lock. Else what was read before a stop could be written after it.
        let mut state = self.lock();
        state.still.since = Some(Instant::now());
        drop(state);
        let result = wait();
        let mut state = self.lock();
        state.still.end(Instant::now());
        result
    }

    #[cfg(test)]
    pub(crate) fn stands_still(&self) -> bool {
        self.lock().still.since.is_some()
    }

    /// It stands still already, but as if only since then.
    #[cfg(test)]
    pub(crate) fn stands_still_from(&self, at: Instant) {
        let since = &mut self.lock().still.since;
        assert!(since.replace(at).is_some());
    }

    /// A full collection begins, on the run's own thread.
    pub(crate) fn collection_begins(&self) {
        let worked = self.worked(ThreadClock::of_this_thread());
        self.worked.until.store(nanos(worked), Ordering::Release);
    }

    /// It is over.
    pub(crate) fn collection_ends(&self) {
        let Worked { until, collected } = &self.worked;
        let worked = until.load(Ordering::Relaxed);
        if worked != 0 {
            let now = nanos(ThreadClock::of_this_thread().now());
            collected.store(now.saturating_sub(worked), Ordering::Release);
            until.store(0, Ordering::Release);
        }
    }

    /// Processor time of the run's thread, whose clock this is, outside full collections. Only the
    /// difference of two such times means something.
    pub(crate) fn worked(&self, clock: ThreadClock) -> Duration {
        let Worked { until, collected } = &self.worked;
        loop {
            let worked = until.load(Ordering::Acquire);
            if worked != 0 {
                return Duration::from_nanos(worked);
            }
            let before = collected.load(Ordering::Acquire);
            let now = nanos(clock.now());
            // Else one has begun meanwhile, and maybe ended.
            if until.load(Ordering::Acquire) == 0 && collected.load(Ordering::Acquire) == before {
                return Duration::from_nanos(now.saturating_sub(before));
            }
        }
    }

    /// For the watchdog: stops the run if it holds too much memory or one of its times is over.
    pub(crate) fn look(&self, now: Instant) -> Look {
        let mut state = self.lock();
        let Some(started) = state.started else {
            return Look::Finished;
        };
        let still = state.still.until(now);
        // While its times stand, their end moves on with the clock. And the end of that wakes nobody.
        let is_still = state.still.since.is_some();
        let soon = |at: Instant| if is_still { at.max(now + OFTEN) } else { at };
        let told_at = |told: Told| told.at + still.saturating_sub(told.still);
        match state.phase {
            Phase::Finished => return Look::Finished,
            Phase::Stopped { told, .. } if now < told_at(told) + self.grace.end => {
                return Look::Later(soon(told_at(told) + self.grace.end));
            }
            Phase::Stopped { told, .. } => {
                return match self.lost_by(now, told_at(told), told.worked, started.clock) {
                    Some(at) => Look::Overdue(at),
                    None => Look::Stuck,
                };
            }
            Phase::Overdue(told, _) => {
                return match self.lost_by(now, told.at, told.worked, started.clock) {
                    Some(at) => Look::Later(at),
                    None => Look::Stuck,
                };
            }
            Phase::Running => {}
        }
        let over = started.at + still + self.wall_time;
        // One thread cannot use more processor time than time passes.
        let cpu_left = self.cpu_time.saturating_sub(started.cpu());
        let limit = if let Some(limit) = self.memory.limit() {
            limit
        } else if now >= over {
            Limit::Wall
        } else if cpu_left.is_zero() {
            Limit::Cpu
        } else {
            return Look::Later(soon(over.min(now + cpu_left.max(OFTEN))));
        };
        self.stop_in(&mut state, Stop::Limit(limit), now);
        Look::Later(now + self.grace.end)
    }

    /// When to look again whether the thread is lost, which was told to stop `at` a time when it had `worked` so much. `None`: it is.
    fn lost_by(
        &self,
        now: Instant,
        at: Instant,
        worked: Duration,
        clock: ThreadClock,
    ) -> Option<Instant> {
        let last = at + self.grace.wall;
        let worked = self.worked(clock).saturating_sub(worked);
        let left = self.grace.work.saturating_sub(worked);
        (now < last && !left.is_zero()).then(|| last.min(now + left.max(OFTEN)))
    }

    fn times(&self, state: &State) -> Times {
        let Some(started) = state.started else {
            return Times {
                waited: self.accepted.elapsed(),
                ..Times::default()
            };
        };
        let now = Instant::now();
        let still = state.still.until(now);
        Times {
            waited: started.at - self.accepted + still,
            wall: (now - started.at).saturating_sub(still),
            cpu: started.cpu(),
        }
    }

    /// Ends the run, on its own thread. From here on nothing can stop it.
    pub(crate) fn finish(&self) -> Result<Finish, Late> {
        self.memory.javascript.goes();
        // Dropped after the lock. The thread is back, and others may begin.
        let _hold;
        self.memory.ends();
        let mut state = self.lock();
        let times = self.times(&state);
        let stopped = match std::mem::replace(&mut state.phase, Phase::Finished) {
            Phase::Finished => return Err(Late::Lost),
            Phase::Overdue(_, hold) => {
                _hold = hold;
                return Err(Late::Back);
            }
            Phase::Stopped { why, .. } => Some(why),
            // The watchdog was not quick enough.
            Phase::Running if let Some(limit) = self.memory.limit() => Some(Stop::Limit(limit)),
            Phase::Running if times.wall >= self.wall_time => Some(Stop::Limit(Limit::Wall)),
            Phase::Running if times.cpu >= self.cpu_time => Some(Stop::Limit(Limit::Cpu)),
            Phase::Running => None,
        };
        if stopped.is_some() {
            self.is_stopped.store(true, Ordering::Relaxed);
        }
        Ok(state.finish(stopped, times))
    }

    /// The end of a run that was stopped and whose thread is still busy. `None` if it is back. Keeps
    /// `hold` until the thread is.
    pub(crate) fn overdue(&self, hold: Hold) -> Option<Finish> {
        let mut state = self.lock();
        self.overdue_in(&mut state, hold, Instant::now())
    }

    fn overdue_in(&self, state: &mut State, hold: Hold, now: Instant) -> Option<Finish> {
        let Phase::Stopped { why, mut told } = state.phase else {
            return None;
        };
        // From here on its time goes on also while it stands still: the service, and a run that waits for `hold`, count on it.
        told.at += state.still.until(now).saturating_sub(told.still);
        let times = self.times(state);
        let finish = state.finish(Some(why), times);
        state.phase = Phase::Overdue(told, hold);
        Some(finish)
    }

    /// Ends a run whose thread will not.
    pub(crate) fn give_up(&self) -> GivenUp {
        // What it holds comes back with the end of the process.
        self.memory.ends();
        let mut state = self.lock();
        let times = self.times(&state);
        let stopped = match std::mem::replace(&mut state.phase, Phase::Finished) {
            Phase::Finished => return GivenUp::Finished,
            Phase::Overdue(_, hold) => return GivenUp::Overdue(hold),
            Phase::Stopped { why, .. } => why,
            // The watchdog may have been about to stop it.
            Phase::Running => Stop::Limit(self.memory.limit().unwrap_or(Limit::Memory)),
        };
        self.is_stopped.store(true, Ordering::Relaxed);
        GivenUp::Now(state.finish(Some(stopped), times))
    }

    /// Gives the program what host functions answered. Dropped if the run is over.
    pub(crate) fn answer(&self, answers: impl IntoIterator<Item = Answered>) {
        let mut state = self.lock();
        if matches!(state.phase, Phase::Running) {
            state.answers.extend(answers);
            counts::answers_are_handed();
            if state.reads.is_some() {
                return self.tell(&state);
            }
            // Before that the program would wake to find the lock taken, and sleep once more.
            drop(state);
            self.news.notify_all();
        }
    }

    /// Sleeps until answers are there, until `due`, or until the run is stopped. Answers go first,
    /// so whoever waits for `due` asks again after them.
    #[cfg(test)]
    pub(crate) fn wait(&self, due: Option<Instant>) -> News {
        self.wait_on(due, None)
    }

    /// The same. `outlet` may read the answers meanwhile, on this thread.
    pub(crate) fn wait_on(&self, due: Option<Instant>, outlet: Option<&Arc<dyn Outlet>>) -> News {
        let mut has_looked = false;
        let mut state = self.lock();
        loop {
            if !matches!(state.phase, Phase::Running) {
                return News::Stopped;
            }
            if state.asked.is_some() {
                return News::Collect;
            }
            if !state.answers.is_empty() {
                return News::Answers(std::mem::take(&mut state.answers));
            }
            let left = due.map(|due| due.saturating_duration_since(Instant::now()));
            let is_due = left == Some(Duration::ZERO);
            // Also if it is due: a program with a timer that always is would never hear of its answers otherwise.
            if let Some(outlet) = outlet
                && !(is_due && has_looked)
                // Out of memory here, the thread would keep the lock. On macOS the first use of a lock may take some.
                && malloc::uncounted(|| outlet.takes_over(due))
            {
                self.is_waiting.store(!is_due, Ordering::Relaxed);
                // From here on whoever has news rings. What came before was seen above.
                state.reads = Some(outlet.clone());
                drop(state);
                let mut answers = VecDeque::new();
                malloc::uncounted(|| outlet.reads(due, &mut answers));
                has_looked = true;
                state = self.lock();
                state.reads = None;
                self.is_waiting.store(false, Ordering::Relaxed);
                if !answers.is_empty() {
                    counts::answers_are_handed();
                    // Those that another thread has given since then came later.
                    malloc::uncounted(|| answers.append(&mut state.answers));
                    state.answers = answers;
                }
                continue;
            }
            if is_due {
                return News::Due;
            }
            self.is_waiting.store(true, Ordering::Relaxed);
            state = match left {
                None => self
                    .news
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(left) => {
                    self.news
                        .wait_timeout(state, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
            self.is_waiting.store(false, Ordering::Relaxed);
        }
    }

    /// Whether the program waits for an answer or a timer, and needs no processor, but for a moment at first.
    pub(crate) fn is_waiting(&self) -> bool {
        self.is_waiting.load(Ordering::Relaxed)
    }
}

impl State {
    fn finish(&mut self, stopped: Option<Stop>, times: Times) -> Finish {
        self.phase = Phase::Finished;
        // They may be large, and nobody takes them any more.
        self.answers = VecDeque::new();
        let ms = |time: Duration| time.as_secs_f64() * 1000.0;
        let thrown = self.thrown.take().filter(|_| stopped.is_none());
        Finish {
            stopped,
            thrown,
            has_begun: self.started.is_some(),
            usage: Usage {
                waited_ms: ms(times.waited),
                wall_ms: ms(times.wall),
                cpu_ms: ms(times.cpu),
            },
            calls_not_sent: 0,
            clears_up: false,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::Cell;
    use std::sync::atomic::AtomicU32;

    use super::*;
    use crate::program::Answer;

    #[cfg(feature = "ptrcomp")]
    pub(crate) fn lock(control: &Control) -> impl Sized {
        control.lock()
    }

    thread_local! {
        /// What happens just before the program on this thread forgets the next time that it was asked to collect.
        pub(crate) static BEFORE_IT_FORGETS: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
    }

    pub(super) fn is_about_to_forget() {
        if let Some(happens) = BEFORE_IT_FORGETS.take() {
            happens();
        }
    }

    fn endless() -> Control {
        Control::new(Duration::MAX, Duration::MAX, Account::default())
    }

    #[test]
    fn the_first_reason_wins() {
        let control = endless();
        control.stop(Stop::Limit(Limit::Memory));
        control.stop(Stop::Cancelled);
        let finish = control.finish().unwrap();
        assert_eq!(finish.stopped, Some(Stop::Limit(Limit::Memory)));
    }

    #[test]
    fn a_limit_goes_before_an_exception_that_left_a_job() {
        crate::engine::start(crate::engine::abort);
        let ends = |wall_time, cpu_time, stop: Option<Stop>| {
            let control = Control::new(wall_time, cpu_time, Account::default());
            let isolate = &mut crate::counts::isolate(Default::default());
            control.attach(isolate.thread_safe_handle()).unwrap();
            control.fail(GuestError::ours("Error", "left a job".into()));
            if let Some(stop) = stop {
                control.stop(stop);
            }
            let finish = control.finish().unwrap();
            assert_eq!(finish.thrown.is_some(), finish.stopped.is_none());
            finish.stopped
        };
        const NO_LIMIT: Duration = Duration::MAX;
        let (wall, cpu) = (Stop::Limit(Limit::Wall), Stop::Limit(Limit::Cpu));
        let memory = Stop::Limit(Limit::Memory);
        assert_eq!(ends(Duration::ZERO, NO_LIMIT, None), Some(wall));
        assert_eq!(ends(NO_LIMIT, Duration::ZERO, None), Some(cpu));
        assert_eq!(ends(NO_LIMIT, NO_LIMIT, Some(memory)), Some(memory));
        assert_eq!(ends(NO_LIMIT, NO_LIMIT, None), None);
    }

    /// V8's own functions may still run as jobs then, for as long as the limits allow.
    #[test]
    fn an_exception_that_left_a_job_leaves_the_program_its_time() {
        crate::engine::start(crate::engine::abort);
        let wall_time = 100 * STOP_GRACE;
        let control = Control::new(wall_time, Duration::MAX, Account::default());
        let isolate = &mut crate::counts::isolate(Default::default());
        let start = control.attach(isolate.thread_safe_handle()).unwrap();
        control.fail(GuestError::ours("Error", "left a job".into()));
        let over = start + wall_time;
        assert!(matches!(control.look(start + 2 * STOP_GRACE), Look::Later(at) if at == over));
        assert!(matches!(control.look(over), Look::Later(at) if at == over + STOP_GRACE));
        assert_eq!(
            control.finish().unwrap().stopped,
            Some(Stop::Limit(Limit::Wall))
        );
    }

    #[test]
    fn a_finished_run_cannot_be_stopped() {
        let control = endless();
        assert_eq!(control.finish().unwrap().stopped, None);
        control.stop(Stop::Cancelled);
        assert!(!control.is_stopped());
    }

    /// Lost while it holds the lock, a program would keep it, and the watchdog and whoever cancels would
    /// wait for ever. If this fails, the process aborts; with `--nocapture` it says `out-of-memory: outside
    /// any program`.
    #[test]
    fn a_run_takes_no_memory_while_it_holds_its_lock() {
        crate::engine::start(crate::engine::abort);
        // Each has a `Condvar` that nobody has used, and V8's handle a `Mutex`. The first use of ours may
        // take memory: nobody waits for it then.
        let (waits, stops, fails) = (endless(), endless(), endless());
        drop(waits.lock());
        let isolates = [&stops, &fails].map(|control| {
            let isolate = crate::counts::isolate(Default::default());
            control.attach(isolate.thread_safe_handle()).unwrap();
            isolate
        });
        crate::malloc::without_room(&waits.memory, || {
            waits.wait(Some(Instant::now() + Duration::from_millis(1)));
        });
        crate::malloc::without_room(&stops.memory, || {
            stops.stop_in(&mut stops.lock(), Stop::Cancelled, Instant::now());
        });
        let thrown = GuestError::ours("Error", "thrown".into());
        crate::malloc::without_room(&fails.memory, || fails.fail(thrown));
        assert!(stops.is_stopped() && fails.is_stopped());
        // The last one made goes first.
        isolates.into_iter().rev().for_each(drop);
    }

    /// Reads on the thread of the program, until it is rung or has what is in `brings`.
    #[derive(Default)]
    struct Reads {
        brings: Mutex<Vec<u32>>,
        rung: Mutex<bool>,
        bell: Condvar,
        /// How often it was in `reads`.
        times: AtomicU32,
        /// Is given an answer by another thread at the end of `reads`, once.
        given: Mutex<Option<(Arc<Control>, u32)>>,
    }

    impl Outlet for Reads {
        fn call(&self, _: u32, _: &mut Vec<u8>) {}
        fn leaving(&self, _: crate::Lost) {}
        fn worn_out(&self, _: u32) {}
        fn ended(&self, _: Vec<u8>) {}
        fn broken(&self, violation: isotape_protocol::Violation) -> ! {
            panic!("{violation}")
        }
        fn takes_over(&self, _: Option<Instant>) -> bool {
            // As the first use of a lock may on macOS.
            std::hint::black_box(Box::new(0));
            true
        }
        fn reads(&self, until: Option<Instant>, answers: &mut VecDeque<Answered>) {
            self.times.fetch_add(1, Ordering::Relaxed);
            answers.extend(self.brings.lock().unwrap().drain(..).map(answered));
            if until.is_none() && answers.is_empty() {
                let rung = self.rung.lock().unwrap();
                *self.bell.wait_while(rung, |rung| !*rung).unwrap() = false;
            }
            if let Some((control, call)) = self.given.lock().unwrap().take() {
                assert!(control.is_waiting());
                control.answer([answered(call)]);
            }
        }
        fn ring(&self) {
            *self.rung.lock().unwrap() = true;
            self.bell.notify_all();
        }
    }

    fn answered(call: u32) -> Answered {
        Answered {
            call,
            answer: crate::Answer::Failed,
            bytes: 0,
        }
    }

    fn calls(news: News) -> Vec<u32> {
        let News::Answers(answers) = news else {
            panic!("no answers");
        };
        answers.into_iter().map(|answer| answer.call).collect()
    }

    /// Whoever wants to stop the run would wait for the lock of a thread that is out of memory.
    #[test]
    fn a_program_that_read_its_answers_takes_no_memory_for_them_while_it_holds_its_lock() {
        crate::engine::start(crate::engine::abort);
        let control = Arc::new(endless());
        let outlet: Arc<dyn Outlet> = Arc::new(Reads {
            brings: Mutex::new(vec![1, 2, 3, 4]),
            // There is no room for one more.
            given: Mutex::new(Some((control.clone(), 5))),
            ..Reads::default()
        });
        // On macOS the first use of a lock may take memory: nobody waits for it then.
        drop(control.lock());
        let news =
            crate::malloc::without_room(&control.memory, || control.wait_on(None, Some(&outlet)));
        assert_eq!(calls(news), [1, 2, 3, 4, 5]);
    }

    /// The thread of the program may be slow to come back. Then the other one reads what comes next, and gives it first.
    #[test]
    fn what_a_program_read_itself_goes_before_what_it_was_given_meanwhile() {
        let control = Arc::new(endless());
        let outlet: Arc<dyn Outlet> = Arc::new(Reads {
            brings: Mutex::new(vec![1, 2]),
            given: Mutex::new(Some((control.clone(), 3))),
            ..Reads::default()
        });
        assert_eq!(calls(control.wait_on(None, Some(&outlet))), [1, 2, 3]);
    }

    /// A program with `setTimeout(f, 0)` in a loop has one that is due at each wait.
    #[test]
    fn a_program_with_a_timer_that_is_due_looks_once_for_answers() {
        let reads = Arc::new(Reads::default());
        let outlet: Arc<dyn Outlet> = reads.clone();
        let control = endless();
        for times in 1..=2 {
            let news = control.wait_on(Some(Instant::now()), Some(&outlet));
            assert!(matches!(news, News::Due));
            assert_eq!(reads.times.load(Ordering::Relaxed), times);
        }
        reads.brings.lock().unwrap().push(5);
        let news = control.wait_on(Some(Instant::now()), Some(&outlet));
        assert_eq!(calls(news), [5]);
    }

    #[test]
    fn a_program_that_reads_its_answers_hears_of_everything_else() {
        type Tell = fn(&Control);
        type Hears = fn(News) -> bool;
        let all: [(Tell, Hears); 4] = [
            (
                |control| {
                    control.stop(Stop::Cancelled);
                },
                |news| matches!(news, News::Stopped),
            ),
            (
                |control| {
                    control.stop(Stop::Limit(Limit::Wall));
                },
                |news| matches!(news, News::Stopped),
            ),
            (
                |control| {
                    control.ask_to_collect(Instant::now());
                },
                |news| matches!(news, News::Collect),
            ),
            (
                |control| control.answer([answered(7)]),
                |news| calls(news) == [7],
            ),
        ];
        for (tell, hears) in all {
            // Before it reads, or while it does: both have to work, whichever it is.
            for waits_for_it in [true, false] {
                let reads = Arc::new(Reads::default());
                let outlet: Arc<dyn Outlet> = reads.clone();
                let control = endless();
                std::thread::scope(|scope| {
                    let program = scope.spawn(|| hears(control.wait_on(None, Some(&outlet))));
                    while waits_for_it && reads.times.load(Ordering::Relaxed) == 0 {
                        std::thread::yield_now();
                    }
                    tell(&control);
                    assert!(program.join().unwrap());
                });
            }
        }
    }

    /// The watchdog looks a moment later than a limit is over, and the program may have come to its end by then.
    #[test]
    fn a_program_past_its_time_has_not_ended_by_itself() {
        crate::engine::start(crate::engine::abort);
        let ends = |wall_time, cpu_time| {
            let control = Control::new(wall_time, cpu_time, Account::default());
            let isolate = crate::counts::isolate(Default::default());
            control.attach(isolate.thread_safe_handle()).unwrap();
            control.finish().unwrap();
            control.has_ended_by_itself()
        };
        assert!(ends(Duration::MAX, Duration::MAX));
        assert!(!ends(Duration::ZERO, Duration::MAX));
        assert!(!ends(Duration::MAX, Duration::ZERO));
    }

    #[test]
    fn a_run_ends_once() {
        let control = endless();
        assert!(matches!(control.give_up(), GivenUp::Now(_)));
        assert!(matches!(control.finish(), Err(Late::Lost)));
        assert!(matches!(control.give_up(), GivenUp::Finished));
    }

    /// So long that no test gets there.
    const HOURS: Duration = Duration::from_secs(10_000);

    /// Uses `time` of the processor.
    fn work(time: Duration) {
        let clock = ThreadClock::of_this_thread();
        let end = clock.now() + time;
        while clock.now() < end {
            std::hint::spin_loop();
        }
    }

    /// The control of a run on this thread.
    fn started(grace: Grace) -> Control {
        crate::engine::start(crate::engine::abort);
        let isolate = crate::counts::isolate(Default::default());
        let control = endless().with_grace(grace);
        control.attach(isolate.thread_safe_handle()).unwrap();
        control
    }

    #[test]
    fn a_thread_that_waits_is_overdue_and_then_lost() {
        let control = started(Grace {
            work: HOURS,
            ..Grace::USUAL
        });
        let before = Instant::now();
        control.stop(Stop::Cancelled);
        let after = Instant::now();
        assert!(matches!(control.look(after), Look::Later(at) if at >= before + STOP_GRACE));
        let Look::Overdue(at) = control.look(after + STOP_GRACE) else {
            panic!("the end is not due");
        };
        assert!(at >= before + LOST_AFTER && at <= after + LOST_AFTER);
        let finish = control.overdue(Hold::new()).unwrap();
        assert_eq!(finish.stopped, Some(Stop::Cancelled));
        // Said once, but still looked at.
        assert!(control.overdue(Hold::new()).is_none());
        assert!(matches!(control.look(after + STOP_GRACE), Look::Later(_)));
        assert!(matches!(control.look(after + LOST_AFTER), Look::Stuck));
        assert!(matches!(control.give_up(), GivenUp::Overdue(_)));
        assert!(matches!(control.look(after + LOST_AFTER), Look::Finished));
        assert!(matches!(control.finish(), Err(Late::Lost)));
    }

    #[test]
    fn a_thread_that_comes_back_after_its_end_was_said_is_not_lost() {
        let control = started(Grace::USUAL);
        control.stop(Stop::Cancelled);
        assert!(control.overdue(Hold::new()).is_some());
        assert!(matches!(control.finish(), Err(Late::Back)));
        let late = Instant::now() + LOST_AFTER;
        assert!(matches!(control.look(late), Look::Finished));
        assert!(matches!(control.give_up(), GivenUp::Finished));
    }

    #[test]
    fn a_thread_that_works_on_is_lost_and_full_collections_are_no_work() {
        const WORK: Duration = Duration::from_millis(20);
        let control = started(Grace {
            end: Duration::ZERO,
            work: WORK,
            wall: HOURS,
        });
        let is_lost = || matches!(control.look(Instant::now()), Look::Stuck);
        // Before the stop nothing counts. The order comes in the middle of a collection.
        work(WORK);
        control.collection_begins();
        work(WORK);
        control.stop(Stop::Cancelled);
        assert!(!is_lost());
        work(WORK);
        assert!(!is_lost());
        control.collection_ends();
        control.collection_begins();
        work(WORK);
        assert!(!is_lost());
        control.collection_ends();
        assert!(!is_lost());
        work(WORK);
        assert!(is_lost());
    }

    /// The times that docs/protocol.md names, "Leaving". What a thread has worked is set here, so no clock has a part in it.
    #[test]
    fn a_thread_is_lost_once_it_has_worked_for_900_ms_or_its_time_is_over() {
        let clock = ThreadClock::of_this_thread();
        let at = Instant::now();
        for (grace, wall) in [(Grace::USUAL, 5000), (Grace::AMONG_STRANGERS, 1000)] {
            let control = endless().with_grace(grace);
            let is_lost = |worked: u64, passed: u64| {
                let before = Duration::from_millis(7);
                let worked = before + Duration::from_millis(worked);
                control.worked.until.store(nanos(worked), Ordering::Relaxed);
                let now = at + Duration::from_millis(passed);
                control.lost_by(now, at, before, clock).is_none()
            };
            assert!(!is_lost(899, wall - 1));
            assert!(is_lost(900, wall - 1));
            assert!(is_lost(0, wall));
        }
    }

    const SECOND: Duration = Duration::from_secs(1);

    /// Another tenant's environment may be loading.
    #[test]
    fn a_thread_that_stands_still_for_others_keeps_its_times() {
        crate::engine::start(crate::engine::abort);
        let control = Control::new(100 * SECOND, Duration::MAX, Account::default())
            .with_grace(Grace::AMONG_STRANGERS);
        let isolate = crate::counts::isolate(Default::default());
        let start = control.attach(isolate.thread_safe_handle()).unwrap();
        let begin = |at| control.lock().still.since = Some(at);
        let is_later = |now, then| matches!(control.look(now), Look::Later(at) if at == then);

        let before = MOST_STILL - SECOND;
        let over = start + 100 * SECOND + before;
        begin(start);
        assert!(is_later(start + before, over));
        control.lock().still.end(start + before);
        assert!(is_later(over - SECOND, over));
        assert!(is_later(over, over + STOP_GRACE));
        // The time to stop stands for what is left. It is not looked at in a loop, however near the end is.
        let nearly = over + STOP_GRACE - Duration::from_nanos(1);
        begin(nearly);
        let now = nearly + SECOND / 2;
        assert!(is_later(now, now + OFTEN));
        let now = nearly + SECOND;
        control.lock().still.end(now);
        assert!(is_later(now, now + Duration::from_nanos(1)));
        // The program can bring about more of them after the stop too. Then the others would never have their time to end.
        begin(now);
        assert!(matches!(control.look(now + SECOND), Look::Stuck));
    }

    #[test]
    fn what_a_program_stood_still_before_the_stop_is_not_counted_again_after_it() {
        crate::engine::start(crate::engine::abort);
        let control = Control::new(100 * SECOND, Duration::MAX, Account::default())
            .with_grace(Grace::AMONG_STRANGERS);
        let isolate = crate::counts::isolate(Default::default());
        let start = control.attach(isolate.thread_safe_handle()).unwrap();
        control.lock().still.since = Some(start);
        assert!(control.stop_in(&mut control.lock(), Stop::Cancelled, start + 2 * SECOND));
        let now = start + 4 * SECOND;
        let last = now + STOP_GRACE;
        assert!(matches!(control.look(now), Look::Later(at) if at == last));
        let last = start + MOST_STILL + STOP_GRACE;
        assert!(matches!(control.look(last), Look::Stuck));
    }

    #[test]
    fn a_thread_that_stands_still_when_its_time_is_nearly_over_is_not_looked_at_in_a_loop() {
        crate::engine::start(crate::engine::abort);
        let control = Control::new(100 * SECOND, Duration::MAX, Account::default());
        let isolate = crate::counts::isolate(Default::default());
        let start = control.attach(isolate.thread_safe_handle()).unwrap();
        let nearly = start + 100 * SECOND - Duration::from_nanos(1);
        control.lock().still.since = Some(nearly);
        let now = nearly + SECOND;
        assert!(matches!(control.look(now), Look::Later(at) if at == now + OFTEN));
    }

    /// A run of its tenant may wait for it, and the service has told its end: both go by [`LOST_AFTER`] less [`STOP_GRACE`].
    #[test]
    fn a_thread_that_is_overdue_has_no_more_time_for_standing_still() {
        crate::engine::start(crate::engine::abort);
        let control = Control::new(100 * SECOND, Duration::MAX, Account::default());
        let isolate = crate::counts::isolate(Default::default());
        let start = control.attach(isolate.thread_safe_handle()).unwrap();
        // A second before the stop, and one after it that is not over when its end is said.
        control.lock().still.since = Some(start);
        control.lock().still.end(start + SECOND);
        let over = start + 101 * SECOND;
        assert!(matches!(control.look(over), Look::Later(_)));
        let since = over + STOP_GRACE - Duration::from_nanos(1);
        control.lock().still.since = Some(since);
        let now = since + SECOND;
        let told = now - STOP_GRACE + Duration::from_nanos(1);
        let said = control.overdue_in(&mut control.lock(), Hold::new(), now);
        assert!(said.is_some());

        let last = told + LOST_AFTER;
        let nearly = last - Duration::from_nanos(1);
        assert!(matches!(control.look(nearly), Look::Later(at) if at == last));
        assert!(matches!(control.look(last), Look::Stuck));
    }

    /// A thread can come to the lock long after it has read the clock. This never fails without a reason, but may not notice one.
    #[test]
    fn a_wait_begins_and_ends_when_its_thread_has_the_lock() {
        let control = endless();
        let (says, said) = std::sync::mpsc::channel();
        let (go, may_go) = std::sync::mpsc::channel();
        let is_next_at_the_lock = || {
            said.recv().unwrap();
            for _ in 0..10_000 {
                std::thread::yield_now();
            }
            Instant::now()
        };
        let (begun, since, ended) = std::thread::scope(|threads| {
            let state = control.lock();
            let control = &control;
            threads.spawn(move || {
                says.send(()).unwrap();
                control.stand_still(|| {
                    says.send(()).unwrap();
                    may_go.recv().unwrap();
                    says.send(()).unwrap();
                });
            });
            let begun = is_next_at_the_lock();
            drop(state);
            said.recv().unwrap();
            let state = control.lock();
            let since = state.still.since.unwrap();
            go.send(()).unwrap();
            let ended = is_next_at_the_lock();
            drop(state);
            (begun, since, ended)
        });
        assert!(since >= begun);
        assert!(control.lock().still.before >= MOST_STILL.min(ended - since));
    }

    /// [`Control::finish`] goes by these too. No clock has to be right for it.
    #[test]
    fn what_a_program_stood_still_for_others_it_has_waited() {
        crate::engine::start(crate::engine::abort);
        let mut control = Control::new(Duration::MAX, Duration::MAX, Account::default());
        let isolate = crate::counts::isolate(Default::default());
        // Before the program begins it is a part of the wait as it is.
        control.lock().still.before = SECOND;
        let start = control.attach(isolate.thread_safe_handle()).unwrap();
        assert_eq!(control.lock().still.before, Duration::ZERO);
        // As if it had waited for a second and begun 10 seconds ago.
        let start = start - 10 * SECOND;
        control.accepted = start - SECOND;
        let mut state = control.lock();
        state.started.as_mut().unwrap().at = start;
        for (still, free) in [(2 * SECOND, 2 * SECOND), (8 * SECOND, MOST_STILL)] {
            state.still.before = still;
            let times = control.times(&state);
            assert_eq!(times.waited, SECOND + free);
            assert!(times.wall + free <= start.elapsed());
        }
    }

    /// It can bring them about with other runs of its tenant.
    #[test]
    fn no_program_goes_on_for_ever_with_such_waits() {
        crate::engine::start(crate::engine::abort);
        let control = Control::new(100 * SECOND, Duration::MAX, Account::default());
        let isolate = crate::counts::isolate(Default::default());
        let start = control.attach(isolate.thread_safe_handle()).unwrap();
        let mut now = start;
        for _ in 0..2 * 105 {
            assert!(!control.is_stopped());
            control.lock().still.since = Some(now);
            now += SECOND / 2;
            control.lock().still.end(now);
            control.look(now);
        }
        assert_eq!(now - start, 100 * SECOND + MOST_STILL);
        assert!(control.is_stopped());
    }

    #[test]
    fn stopping_and_answers_end_a_wait() {
        let control = endless();
        std::thread::scope(|threads| {
            let answer = Answered {
                call: 7,
                answer: Answer::Failed,
                bytes: 0,
            };
            threads.spawn(|| control.answer([answer]));
            let News::Answers(answers) = control.wait(None) else {
                panic!("no answers");
            };
            assert_eq!(answers[0].call, 7);
            threads.spawn(|| control.stop(Stop::Cancelled));
            assert!(matches!(control.wait(None), News::Stopped));
        });
    }
}
