//! One thread for all runs of the process. It stops programs whose time is over or that hold too much
//! memory outside the heap, and reports for those that do not stop.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use crate::code;
use crate::control::Look;
use crate::garbage;
use crate::malloc::{self, Account, LeftBy};
use crate::process::{self, Looked, WornOut};
use crate::run::Running;

struct Watched {
    runs: Vec<Arc<Running>>,
    /// When the thread wakes by itself. Runs that end leave it as it is: waking once for nothing
    /// is cheaper than a call to the system for each run.
    wakes: Option<Instant>,
    /// When a program last came while there was none.
    began: Option<Instant>,
}

static WATCHED: Mutex<Watched> = Mutex::new(Watched {
    runs: Vec::new(),
    wakes: None,
    began: None,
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
    if watched.runs.is_empty() {
        watched.began = Some(now);
    }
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

/// Somebody holds much more than before, or has collected its garbage.
static NEWS: AtomicBool = AtomicBool::new(false);

/// Looks for garbage soon. Like [`wake`], but however often it is called, it wakes the thread at most twice in each
/// [`OFTEN`], to take the news and to hear that there is more: a program can take and give back memory without end, and nobody
/// pays for the looks.
pub(crate) fn news() {
    if !NEWS.swap(true, Ordering::Release) {
        wake();
    }
}

/// When the thread last heard of news.
#[derive(Default)]
struct Heard(Option<Instant>);

impl Heard {
    /// Takes `news`, or returns when to do so: until then more of it wakes nobody.
    fn hear(&mut self, news: &AtomicBool, now: Instant) -> Option<Instant> {
        if let Some(at) = self.0.map(|last| last + OFTEN).filter(|&at| now < at) {
            return news.load(Ordering::Relaxed).then_some(at);
        }
        if news.swap(false, Ordering::Acquire) {
            self.0 = Some(now);
        }
        None
    }
}

static LOOKS: AtomicU32 = AtomicU32::new(0);

/// How often it has looked at all runs. For tests.
pub fn looks() -> u32 {
    LOOKS.load(Ordering::Relaxed)
}

fn watch() {
    let mut left = LeftBy::default();
    let mut heard = Heard::default();
    loop {
        LOOKS.fetch_add(1, Ordering::Relaxed);
        // Before the look: what comes later wakes this thread again.
        let again = heard.hear(&NEWS, Instant::now());
        // Both without the lock, for which starts, ends and cancels wait: this looks at a large table, and the next one asks
        // the system.
        left.look();
        let has_runs = !lock().runs.is_empty();
        let looks = has_runs || process::looks_without_anybody();
        let looked = looks.then(|| process::look(Instant::now())).flatten();
        let (found, runs) = {
            let mut watched = lock();
            let found = look_at_all(&mut watched, looked, &left);
            let is_too_much = garbage::is_too_much(&watched.runs);
            (found, is_too_much.then(|| watched.runs.clone()))
        };
        let Found {
            stuck,
            overdue,
            worn_out,
            for_code,
            mut next,
        } = found;
        // Reporting takes locks of others, who may be waiting for ours.
        // Before `give_up`, after which it could not be said any more. And before the programs stop: whoever hears of an
        // end may start the next run at once, and that has to go to another process.
        if let Some((run, WornOut { all_go })) = worn_out {
            // Nobody knows whose doing it is.
            run.wear_out(0);
            if all_go {
                for run in &lock().runs {
                    run.control.memory.stop_with_all();
                }
                // They are told at the next look.
                next = Some(Instant::now());
            }
        }
        // Before `say_overdue`: this may keep the process from one more run that would be handed back.
        for run in stuck {
            run.give_up();
        }
        for run in overdue {
            run.say_overdue();
        }
        // Without our lock: V8 allocates for an interrupt.
        if let Some(run) = for_code {
            run.control.ask_to_collect(Instant::now());
        }
        if let Some(runs) = runs
            && let Some(until) = garbage::ask(runs, Instant::now())
        {
            next = Some(next.map_or(until, |next| until.min(next)));
        }
        let next = next.into_iter().chain(again).min();
        // Whoever has woken this thread meanwhile keeps it from sleeping.
        match next {
            None => thread::park(),
            Some(at) => thread::park_timeout(at.saturating_duration_since(Instant::now())),
        }
    }
}

/// While all programs together hold too much, or have news without end. Another one may pass the first in the meantime.
const OFTEN: Duration = Duration::from_millis(5);

type Runs = Vec<Arc<Running>>;

struct Found {
    /// They do not stop.
    stuck: Runs,
    /// Their end is to be said though their thread may come back.
    overdue: Runs,
    /// Nothing may begin here any more. Any of the runs can say it.
    worn_out: Option<(Arc<Running>, WornOut)>,
    /// It is to collect its garbage, for the room for machine code.
    for_code: Option<Arc<Running>>,
    /// When to look again.
    next: Option<Instant>,
}

/// Stops the runs that have to. `looked`: what was found about the memory of the whole process.
fn look_at_all(watched: &mut Watched, looked: Option<Looked>, left: &LeftBy) -> Found {
    let now = Instant::now();
    let accounts: Vec<&Arc<Account>> = watched.runs.iter().map(|run| &run.control.memory).collect();
    let counts: Vec<&Account> = accounts.iter().map(|account| &***account).collect();
    let is_too_much = malloc::stop_largest(&counts, left);
    let code = code::look(&watched.runs, now);
    let mut next = (is_too_much || code.is_too_much).then_some(now + OFTEN);
    let (process, worn_out) = looked.map_or((None, None), |looked| {
        process::act(looked, &accounts, watched.began, now)
    });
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
    let process = process.or_else(|| {
        // One may have come since we asked whether there are any.
        let has_runs = !watched.runs.is_empty();
        has_runs.then(|| process::first_look(now)).flatten()
    });
    next = next.into_iter().chain(process).min();
    // Whoever comes to an empty process wakes the thread, see [`add`], also if it was about to look again: else it could find nobody each time.
    watched.wakes = next.filter(|_| !watched.runs.is_empty());
    Found {
        stuck,
        overdue,
        worn_out,
        for_code: code.asks,
        next,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "ptrcomp")]
    use crate::kept_pages;
    #[cfg(feature = "ptrcomp")]
    use crate::run::tests::{is_alone, running};

    /// Whoever was asked may not hear it. If nobody opens anything then, nothing else would wake the thread.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn it_looks_again_soon_while_there_is_too_much_machine_code() {
        if !is_alone("watchdog::tests::it_looks_again_soon_while_there_is_too_much_machine_code") {
            return;
        }
        let (run, _hears) = running(1);
        let looks_soon = || {
            // It has no thread, so it is not kept there.
            let mut watched = Watched {
                runs: vec![run.clone()],
                wakes: None,
                began: None,
            };
            let found = look_at_all(&mut watched, None, &LeftBy::default());
            let is_soon = (found.next).is_some_and(|next| next <= Instant::now() + OFTEN);
            (is_soon, found.for_code.is_some())
        };
        assert_eq!(looks_soon(), (false, false));
        run.control.memory.javascript.fill_for_tests();
        assert_eq!(looks_soon(), (true, true));
        assert_eq!(looks_soon(), (true, false));
    }

    /// A program that comes meanwhile must not wait for that look: between short programs, one after the other, it would find nobody
    /// again and again.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn it_looks_again_at_an_empty_process_and_whoever_comes_wakes_it() {
        if !is_alone(
            "watchdog::tests::it_looks_again_at_an_empty_process_and_whoever_comes_wakes_it",
        ) {
            return;
        }
        let looks = || {
            let mut watched = Watched {
                runs: Vec::new(),
                wakes: None,
                began: None,
            };
            let looks = process::looks_without_anybody();
            let looked = looks.then(|| process::look(Instant::now())).flatten();
            let found = look_at_all(&mut watched, looked, &LeftBy::default());
            (found.next.is_some(), watched.wakes.is_some())
        };
        crate::bound_process_at(0, 0, || Ok(1 << 50));
        // V8 has not given back what this one has left.
        process::one_is_gone(false);
        assert_eq!(looks(), (true, false));
        // It has seen all, and then it sleeps.
        crate::bound_process_at(0, 0, || Ok(1 << 50));
        assert!(kept_pages::give_back_what_is_asked_for(|| true));
        for _ in 0..2 {
            assert_eq!(looks(), (false, false));
        }
    }

    /// That the thread wakes at that time shows in `tests/garbage.rs`: else a program there waits for ever.
    #[test]
    fn news_without_end_is_heard_now_and_then_and_none_is_lost() {
        let (news, mut heard, now) = (AtomicBool::new(true), Heard::default(), Instant::now());
        let is_there = || news.load(Ordering::Relaxed);
        assert_eq!(heard.hear(&news, now), None);
        assert!(!is_there());
        // Nothing to look for.
        assert_eq!(heard.hear(&news, now), None);
        news.store(true, Ordering::Relaxed);
        for later in [now, now + OFTEN / 2] {
            assert_eq!(heard.hear(&news, later), Some(now + OFTEN));
            assert!(is_there());
        }
        assert_eq!(heard.hear(&news, now + OFTEN), None);
        assert!(!is_there());
    }
}
