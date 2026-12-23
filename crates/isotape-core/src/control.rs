//! Who stopped a run, and why. One [`Control`] per run, never reused.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use crate::outcome::Limit;

/// The first limit that stops a run wins, and nothing can stop it once it has finished.
///
/// Both rules hold because deciding and calling V8's `terminate_execution` happen under one
/// lock: when `finish` returns, no thread is about to terminate this isolate any more.
#[derive(Default)]
pub(crate) struct Control {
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

#[derive(Default, Clone, Copy)]
enum Phase {
    #[default]
    Running,
    Stopped(Limit),
    Finished,
}

impl Control {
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

    pub(crate) fn started(&self) -> Option<Instant> {
        self.lock().started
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

    /// Ends the run. From here on no limit can stop it. Returns the limit that did before.
    pub(crate) fn finish(&self) -> Option<Limit> {
        let mut state = self.lock();
        match state.phase {
            Phase::Stopped(limit) => Some(limit),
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
        let control = Control::default();
        control.stop(Limit::Heap);
        control.stop(Limit::WallTime);
        assert_eq!(control.stopped(), Some(Limit::Heap));
        assert_eq!(control.finish(), Some(Limit::Heap));
    }

    #[test]
    fn a_finished_run_cannot_be_stopped() {
        let control = Control::default();
        assert_eq!(control.finish(), None);
        control.stop(Limit::WallTime);
        assert_eq!(control.stopped(), None);
    }

    #[test]
    fn stopping_ends_a_sleep() {
        let control = Control::default();
        std::thread::scope(|threads| {
            threads.spawn(|| control.stop(Limit::WallTime));
            // Returns only because of the stop: the due time is a day away.
            control.sleep_until(Instant::now() + std::time::Duration::from_secs(86_400));
        });
        assert_eq!(control.stopped(), Some(Limit::WallTime));
    }
}
