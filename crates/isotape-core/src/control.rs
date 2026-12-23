//! Who stopped a run, and why. One [`Control`] per run, never reused.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::outcome::Limit;

/// The first limit that stops a run wins, and nothing can stop it once it has finished.
///
/// Both rules hold because deciding and calling V8's `terminate_execution` happen under one
/// lock: when `finish` returns, no thread is about to terminate this isolate any more.
pub(crate) struct Control {
    /// How long guest code may take, from [`attach`](Self::attach) on.
    wall_time: Duration,
    state: Mutex<State>,
    stopped: Condvar,
}

#[derive(Default)]
struct State {
    phase: Phase,
    isolate: Option<v8::IsolateHandle>,
    /// When guest code began to run.
    started: Option<Instant>,
}

impl State {
    fn time_left(&self, wall_time: Duration) -> Duration {
        let used = self.started.map_or(Duration::ZERO, |at| at.elapsed());
        wall_time.saturating_sub(used)
    }
}

#[derive(Default, Clone, Copy)]
enum Phase {
    #[default]
    Running,
    Stopped(Limit),
    Finished,
}

impl Control {
    pub(crate) fn new(wall_time: Duration) -> Self {
        Self {
            wall_time,
            state: Mutex::default(),
            stopped: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Guest code is about to run in `isolate`; its wall time starts. A run stopped before this
    /// point is terminated at once. Returns the time of the start.
    pub(crate) fn attach(&self, isolate: v8::IsolateHandle) -> Instant {
        let mut state = self.lock();
        if let Phase::Stopped(_) = state.phase {
            isolate.terminate_execution();
        }
        state.isolate = Some(isolate);
        *state.started.insert(Instant::now())
    }

    /// What is left of the wall time. All of it if guest code does not run yet.
    pub(crate) fn time_left(&self) -> Duration {
        self.lock().time_left(self.wall_time)
    }

    /// Stops the run because of `limit`, unless it was stopped before or has finished.
    pub(crate) fn stop(&self, limit: Limit) {
        let mut state = self.lock();
        if let Phase::Running = state.phase {
            state.phase = Phase::Stopped(limit);
            if let Some(isolate) = &state.isolate {
                isolate.terminate_execution();
            }
            self.stopped.notify_all();
        }
    }

    /// The limit that stopped the run, if one did.
    pub(crate) fn stopped(&self) -> Option<Limit> {
        match self.lock().phase {
            Phase::Stopped(limit) => Some(limit),
            Phase::Running | Phase::Finished => None,
        }
    }

    /// Ends the run. From here on no limit can stop it. Returns the limit that did before, or
    /// the wall time if it is over and the thread that watches it was not quick enough.
    pub(crate) fn finish(&self) -> Option<Limit> {
        let mut state = self.lock();
        match state.phase {
            Phase::Stopped(limit) => Some(limit),
            Phase::Running if state.time_left(self.wall_time).is_zero() => {
                state.phase = Phase::Stopped(Limit::WallTime);
                Some(Limit::WallTime)
            }
            Phase::Running | Phase::Finished => {
                state.phase = Phase::Finished;
                None
            }
        }
    }

    /// Sleeps until `due` or until the run is stopped, whichever comes first.
    pub(crate) fn sleep_until(&self, due: Instant) {
        let mut state = self.lock();
        while let Phase::Running = state.phase {
            let Some(left) = due.checked_duration_since(Instant::now()) else {
                return;
            };
            if left.is_zero() {
                return;
            }
            state = self
                .stopped
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_limit_wins() {
        let control = Control::new(Duration::MAX);
        control.stop(Limit::Heap);
        control.stop(Limit::WallTime);
        assert_eq!(control.stopped(), Some(Limit::Heap));
        assert_eq!(control.finish(), Some(Limit::Heap));
    }

    #[test]
    fn a_finished_run_cannot_be_stopped() {
        let control = Control::new(Duration::MAX);
        assert_eq!(control.finish(), None);
        control.stop(Limit::WallTime);
        assert_eq!(control.stopped(), None);
    }

    #[test]
    fn a_run_that_finishes_too_late_has_not_finished() {
        let control = Control::new(Duration::ZERO);
        assert_eq!(control.finish(), Some(Limit::WallTime));
        assert_eq!(control.stopped(), Some(Limit::WallTime));
    }

    #[test]
    fn stopping_ends_a_sleep() {
        let control = Control::new(Duration::MAX);
        std::thread::scope(|threads| {
            threads.spawn(|| control.stop(Limit::WallTime));
            // Returns only because of the stop: the due time is a day away.
            control.sleep_until(Instant::now() + Duration::from_secs(86_400));
        });
        assert_eq!(control.stopped(), Some(Limit::WallTime));
    }
}
