//! One thread for all runs of the process. It stops programs whose time is over, and reports for
//! those that do not stop.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Instant;

use crate::control::Look;
use crate::run::Running;

struct Watched {
    started: bool,
    runs: Vec<Arc<Running>>,
    /// When the thread wakes by itself. Runs that end leave it as it is: waking once for nothing
    /// is cheaper than a call to the system for each run.
    wakes: Option<Instant>,
}

static WATCHED: Mutex<Watched> = Mutex::new(Watched {
    started: false,
    runs: Vec::new(),
    wakes: None,
});
static EARLIER: Condvar = Condvar::new();

fn lock() -> MutexGuard<'static, Watched> {
    WATCHED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Starts the thread, if there is none yet.
pub(crate) fn start() -> std::io::Result<()> {
    let mut watched = lock();
    if !watched.started {
        thread::Builder::new()
            .name("isotape-watch".into())
            .stack_size(256 * 1024)
            .spawn(watch)?;
        watched.started = true;
    }
    Ok(())
}

/// Watches `run`, whose guest code is about to start, until its thread is back, see
/// [`forget`], or given up.
pub(crate) fn add(run: &Arc<Running>, now: Instant) {
    let mut watched = lock();
    watched.runs.push(run.clone());
    if let Look::Later(at) = run.control.look(now) {
        wake_by(&mut watched, at);
    }
}

pub(crate) fn forget(run: &Arc<Running>) {
    lock().runs.retain(|other| !Arc::ptr_eq(other, run));
}

/// Looks at all runs at `at` or before.
pub(crate) fn look_by(at: Instant) {
    wake_by(&mut lock(), at);
}

fn wake_by(watched: &mut Watched, at: Instant) {
    if watched.wakes.is_none_or(|wakes| at < wakes) {
        watched.wakes = Some(at);
        EARLIER.notify_one();
    }
}

fn watch() {
    let mut watched = lock();
    loop {
        let now = Instant::now();
        watched = match watched.wakes {
            None => EARLIER
                .wait(watched)
                .unwrap_or_else(PoisonError::into_inner),
            Some(at) if at > now => {
                EARLIER
                    .wait_timeout(watched, at - now)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
            Some(_) => {
                let mut overdue = Vec::new();
                let mut stuck = Vec::new();
                let mut next: Option<Instant> = None;
                let mut look_at = |at| next = Some(next.map_or(at, |next| at.min(next)));
                watched.runs.retain(|run| match run.control.look(now) {
                    Look::Later(at) => {
                        look_at(at);
                        true
                    }
                    Look::Overdue(at) => {
                        look_at(at);
                        overdue.push(run.clone());
                        true
                    }
                    Look::Stuck => {
                        stuck.push(run.clone());
                        false
                    }
                    Look::Finished => false,
                });
                watched.wakes = next;
                // Reporting takes locks of others, who may be waiting for ours.
                drop(watched);
                // First: this may keep the process from one more run that would be handed back.
                for run in stuck {
                    run.give_up();
                }
                for run in overdue {
                    run.say_overdue();
                }
                lock()
            }
        };
    }
}
