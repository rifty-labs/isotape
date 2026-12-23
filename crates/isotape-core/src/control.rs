//! What reaches a run from outside while it goes on: answers, and the order to stop. One
//! [`Control`] per run, never reused.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use isotape_protocol::Usage;

use crate::outcome::{GuestError, Limit};
use crate::program::Answer;
use crate::sys::ThreadClock;
use crate::watchdog;

/// How long a program may take to stop once it was told to. V8 stops JavaScript at once, but a few
/// of its own functions, such as `indexOf` on an object that claims a length of 2^53, loop without
/// ever looking.
pub const STOP_GRACE: Duration = Duration::from_secs(1);

/// The first reason to stop a run wins, nothing can stop it once it has finished, and it ends
/// once: [`finish`](Self::finish) and [`give_up`](Self::give_up) exclude each other.
///
/// These hold because deciding and calling V8's `terminate_execution` happen under one lock: when
/// `finish` returns, no thread is about to terminate this isolate any more.
pub(crate) struct Control {
    wall_time: Duration,
    cpu_time: Duration,
    state: Mutex<State>,
    /// An answer came, or the order to stop.
    news: Condvar,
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
    answers: VecDeque<(u32, Answer)>,
}

/// When guest code began to run, by both clocks.
#[derive(Clone, Copy)]
struct Started {
    at: Instant,
    clock: ThreadClock,
    cpu: Duration,
}

impl Started {
    fn wall(&self) -> Duration {
        self.at.elapsed()
    }

    fn cpu(&self) -> Duration {
        self.clock.now().saturating_sub(self.cpu)
    }
}

#[derive(Default, Clone, Copy)]
enum Phase {
    #[default]
    Running,
    Stopped {
        why: Stop,
        at: Instant,
    },
    Finished,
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
    /// `None` if no guest code has run.
    pub(crate) usage: Option<Usage>,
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
    /// It does not stop.
    Stuck,
    Finished,
}

/// Why [`Control::wait`] returned.
pub(crate) enum News {
    Answers(VecDeque<(u32, Answer)>),
    /// The time it was given has come.
    Due,
    Stopped,
}

impl Control {
    pub(crate) fn new(wall_time: Duration, cpu_time: Duration) -> Self {
        /// About 136 years. The clock can count that far from now.
        const NEVER: Duration = Duration::from_secs(u32::MAX as u64);
        Self {
            wall_time: wall_time.min(NEVER),
            cpu_time: cpu_time.min(NEVER),
            state: Mutex::default(),
            news: Condvar::new(),
            is_stopped: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Guest code is about to run in `isolate`, on this thread; its time starts. Returns the start,
    /// or `None` if the run was stopped before: then nothing of it may run.
    pub(crate) fn attach(&self, isolate: v8::IsolateHandle) -> Option<Instant> {
        let clock = ThreadClock::of_this_thread();
        let mut state = self.lock();
        if !matches!(state.phase, Phase::Running) {
            return None;
        }
        state.isolate = Some(isolate);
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
            watchdog::look_by(now + STOP_GRACE);
        }
    }

    fn stop_in(&self, state: &mut State, why: Stop, at: Instant) -> bool {
        if !matches!(state.phase, Phase::Running) {
            return false;
        }
        state.phase = Phase::Stopped { why, at };
        self.is_stopped.store(true, Ordering::Relaxed);
        if let Some(isolate) = &state.isolate {
            isolate.terminate_execution();
        }
        self.news.notify_all();
        true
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

    /// Whether the program was told to stop.
    pub(crate) fn is_stopped(&self) -> bool {
        self.is_stopped.load(Ordering::Relaxed)
    }

    /// For the watchdog: stops the run if one of its times is over.
    pub(crate) fn look(&self, now: Instant) -> Look {
        /// Near the end of its processor time a program that waits would be looked at again and
        /// again.
        const OFTEN: Duration = Duration::from_millis(5);
        let mut state = self.lock();
        let Some(started) = state.started else {
            return Look::Finished;
        };
        match state.phase {
            Phase::Finished => return Look::Finished,
            Phase::Stopped { at, .. } if now >= at + STOP_GRACE => return Look::Stuck,
            Phase::Stopped { at, .. } => return Look::Later(at + STOP_GRACE),
            Phase::Running => {}
        }
        let over = started.at + self.wall_time;
        // One thread cannot use more processor time than time passes.
        let cpu_left = self.cpu_time.saturating_sub(started.cpu());
        let limit = if now >= over {
            Limit::Wall
        } else if cpu_left.is_zero() {
            Limit::Cpu
        } else {
            return Look::Later(over.min(now + cpu_left.max(OFTEN)));
        };
        self.stop_in(&mut state, Stop::Limit(limit), now);
        Look::Later(now + STOP_GRACE)
    }

    /// Ends the run, on its own thread. From here on nothing can stop it. `None` if it was given up:
    /// its end has been reported then.
    pub(crate) fn finish(&self) -> Option<Finish> {
        let mut state = self.lock();
        let usage = state.started.map(|started| (started.wall(), started.cpu()));
        let stopped = match (state.phase, usage) {
            (Phase::Finished, _) => return None,
            (Phase::Stopped { why, .. }, _) => Some(why),
            // The watchdog was not quick enough.
            (Phase::Running, Some((wall, _))) if wall >= self.wall_time => {
                Some(Stop::Limit(Limit::Wall))
            }
            (Phase::Running, Some((_, cpu))) if cpu >= self.cpu_time => {
                Some(Stop::Limit(Limit::Cpu))
            }
            (Phase::Running, _) => None,
        };
        Some(state.finish(stopped, usage))
    }

    /// Ends a run whose thread will not. `None` if it has ended.
    pub(crate) fn give_up(&self) -> Option<Finish> {
        let mut state = self.lock();
        let usage = state.started.map(|started| (started.wall(), started.cpu()));
        let stopped = match state.phase {
            Phase::Finished => return None,
            Phase::Stopped { why, .. } => why,
            Phase::Running => Stop::Limit(Limit::Memory),
        };
        self.is_stopped.store(true, Ordering::Relaxed);
        Some(state.finish(Some(stopped), usage))
    }

    /// Gives the program what a host function answered. Dropped if the run is over.
    pub(crate) fn answer(&self, call: u32, answer: Answer) {
        let mut state = self.lock();
        if matches!(state.phase, Phase::Running) {
            state.answers.push_back((call, answer));
            self.news.notify_all();
        }
    }

    /// Sleeps until answers are there, until `due`, or until the run is stopped. Answers go first,
    /// so whoever waits for `due` asks again after them.
    pub(crate) fn wait(&self, due: Option<Instant>) -> News {
        let mut state = self.lock();
        loop {
            if !matches!(state.phase, Phase::Running) {
                return News::Stopped;
            }
            if !state.answers.is_empty() {
                return News::Answers(std::mem::take(&mut state.answers));
            }
            state = match due.map(|due| due.saturating_duration_since(Instant::now())) {
                None => self
                    .news
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(Duration::ZERO) => return News::Due,
                Some(left) => {
                    self.news
                        .wait_timeout(state, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
        }
    }
}

impl State {
    fn finish(&mut self, stopped: Option<Stop>, usage: Option<(Duration, Duration)>) -> Finish {
        self.phase = Phase::Finished;
        // They may be large, and nobody takes them any more.
        self.answers = VecDeque::new();
        let ms = |time: Duration| time.as_secs_f64() * 1000.0;
        let thrown = self.thrown.take().filter(|_| stopped.is_none());
        Finish {
            stopped,
            thrown,
            usage: usage.map(|(wall, cpu)| Usage {
                wall_ms: ms(wall),
                cpu_ms: ms(cpu),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endless() -> Control {
        Control::new(Duration::MAX, Duration::MAX)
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
            let control = Control::new(wall_time, cpu_time);
            let isolate = &mut v8::Isolate::new(Default::default());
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
        let control = Control::new(wall_time, Duration::MAX);
        let isolate = &mut v8::Isolate::new(Default::default());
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

    #[test]
    fn a_run_ends_once() {
        let control = endless();
        assert!(control.give_up().is_some());
        assert!(control.finish().is_none());
        assert!(control.give_up().is_none());
    }

    #[test]
    fn stopping_and_answers_end_a_wait() {
        let control = endless();
        std::thread::scope(|threads| {
            threads.spawn(|| control.answer(7, Answer::Failed));
            let News::Answers(answers) = control.wait(None) else {
                panic!("no answers");
            };
            assert_eq!(answers[0].0, 7);
            threads.spawn(|| control.stop(Stop::Cancelled));
            assert!(matches!(control.wait(None), News::Stopped));
        });
    }
}
