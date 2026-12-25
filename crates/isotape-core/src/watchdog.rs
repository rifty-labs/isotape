//! One thread for all runs of the process. It stops programs whose time is over or that hold too much
//! memory outside the heap, and reports for those that do not stop.

use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use crate::control::Look;
use crate::malloc::{self, Account, LeftBy};
use crate::process::{self, Looked, WornOut};
use crate::run::Running;

struct Watched {
    runs: Vec<Arc<Running>>,
    /// When the thread wakes by itself. Runs that end leave it as it is: waking once for nothing
    /// is cheaper than a call to the system for each run.
    wakes: Option<Instant>,
}

static WATCHED: Mutex<Watched> = Mutex::new(Watched {
    runs: Vec::new(),
    wakes: None,
});
static THREAD: OnceLock<Thread> = OnceLock::new();

fn lock() -> MutexGuard<'static, Watched> {
    WATCHED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Starts the thread, if there is none yet.
pub(crate) fn start() -> std::io::Result<()> {
    let _alone = lock();
    if THREAD.get().is_none() {
        let started = thread::Builder::new()
            .name("isotape-watch".into())
            .stack_size(256 * 1024)
            .spawn(watch)?;
        THREAD.get_or_init(|| started.thread().clone());
    }
    Ok(())
}

pub(crate) fn is_started() -> bool {
    THREAD.get().is_some()
}

/// Watches `run`, whose guest code is about to start, until its thread is back, see
/// [`forget`], or lost.
pub(crate) fn add(run: &Arc<Running>, now: Instant) {
    let mut watched = lock();
    // Others wait for the lock.
    malloc::uncounted(|| watched.runs.push(run.clone()));
    let look = match run.control.look(now) {
        Look::Later(at) => Some(at),
        _ => None,
    };
    if let Some(at) = look.into_iter().chain(process::first_look(now)).min() {
        wake_by(&mut watched, at);
    }
}

pub(crate) fn forget(run: &Arc<Running>) {
    lock().runs.retain(|other| !Arc::ptr_eq(other, run));
}

/// How many programs wait for an answer or a timer.
pub(crate) fn how_many_wait() -> usize {
    let watched = lock();
    let waiting = watched.runs.iter().filter(|run| run.control.is_waiting());
    waiting.count()
}

/// Looks at all runs at `at` or before.
pub(crate) fn look_by(at: Instant) {
    wake_by(&mut lock(), at);
}

fn wake_by(watched: &mut Watched, at: Instant) {
    if watched.wakes.is_none_or(|wakes| at < wakes) {
        watched.wakes = Some(at);
        wake();
    }
}

/// Looks at all runs soon. Called inside `malloc`, under any lock of V8, so it only wakes the thread:
/// that neither allocates nor takes a lock.
pub(crate) fn wake() {
    if let Some(thread) = THREAD.get() {
        thread.unpark();
    }
}

fn watch() {
    let mut left = LeftBy::default();
    loop {
        // Both without the lock, for which starts, ends and cancels wait: this looks at a large table, and the next one asks
        // the system.
        left.look();
        let has_runs = !lock().runs.is_empty();
        let looked = has_runs.then(|| process::look(Instant::now())).flatten();
        let Found {
            stuck,
            overdue,
            worn_out,
            next,
        } = look_at_all(&mut lock(), looked, &left);
        // Reporting takes locks of others, who may be waiting for ours.
        // Before `give_up`, after which it could not be said any more. And before the programs stop: whoever hears of an
        // end may start the next run at once, and that has to go to another process.
        if let Some((run, WornOut { by, all_go })) = worn_out {
            run.wear_out(by);
            if all_go {
                for run in &lock().runs {
                    // Told at the next look.
                    run.control.memory.stop_for_all();
                }
            }
        }
        // Before `say_overdue`: this may keep the process from one more run that would be handed back.
        for run in stuck {
            run.give_up();
        }
        for run in overdue {
            run.say_overdue();
        }
        // Whoever has woken this thread meanwhile keeps it from sleeping.
        match next {
            None => thread::park(),
            Some(at) => thread::park_timeout(at.saturating_duration_since(Instant::now())),
        }
    }
}

type Runs = Vec<Arc<Running>>;

struct Found {
    /// They do not stop.
    stuck: Runs,
    /// Their end is to be said though their thread may come back.
    overdue: Runs,
    /// Nothing may begin here any more. Any of the runs can say it.
    worn_out: Option<(Arc<Running>, WornOut)>,
    /// When to look again.
    next: Option<Instant>,
}

/// Stops the runs that have to. `looked`: what was found about the memory of the whole process.
fn look_at_all(watched: &mut Watched, looked: Option<Looked>, left: &LeftBy) -> Found {
    /// While all programs together hold too much. Another one may pass the first in the meantime.
    const OFTEN: Duration = Duration::from_millis(5);
    let now = Instant::now();
    let accounts: Vec<&Arc<Account>> = watched.runs.iter().map(|run| &run.control.memory).collect();
    let counts: Vec<&Account> = accounts.iter().map(|account| &***account).collect();
    let mut next = malloc::stop_largest(&counts, left).then_some(now + OFTEN);
    let (process, worn_out) =
        looked.map_or((None, None), |looked| process::act(looked, &accounts, now));
    let worn_out = watched.runs.first().cloned().zip(worn_out);
    let mut look_at = |at| next = Some(next.map_or(at, |next| at.min(next)));
    let mut stuck = Vec::new();
    let mut overdue = Vec::new();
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
    // One may have come since we asked whether there are any.
    let process = process.or(process::first_look(now));
    if !watched.runs.is_empty() {
        next = next.into_iter().chain(process).min();
    }
    watched.wakes = next;
    Found {
        stuck,
        overdue,
        worn_out,
        next,
    }
}
