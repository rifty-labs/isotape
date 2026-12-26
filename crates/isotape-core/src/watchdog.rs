//! One thread for all runs of the process. It stops programs whose time is over or that hold too much
//! memory outside the heap, and reports for those that do not stop.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use crate::addresses;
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
    /// All programs had to stop for the addresses, see [`addresses`]. It was said before, so whoever comes later may end for it, too.
    all_have_to_go: bool,
}

static WATCHED: Mutex<Watched> = Mutex::new(Watched {
    runs: Vec::new(),
    wakes: None,
    began: None,
    all_have_to_go: false,
});
static THREAD: OnceLock<Thread> = OnceLock::new();

fn lock() -> MutexGuard<'static, Watched> {
    // Also from the thread of a program, at any depth of its stack.
    malloc::reach_ahead();
    WATCHED.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) fn lock_for_tests() -> impl Sized {
    lock()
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
    if watched.all_have_to_go {
        run.control.memory.stop_with_all();
    }
    let look = match run.control.look(now) {
        Look::Later(at) => Some(at),
        _ => None,
    };
    let of_process = process::first_look(now);
    let of_mappings = addresses::first_look_at_mappings(now);
    if let Some(at) = look.into_iter().chain(of_process).chain(of_mappings).min() {
        wake_by(&mut watched, at);
    }
}

pub(crate) fn forget(run: &Arc<Running>) {
    lock().runs.retain(|other| !Arc::ptr_eq(other, run));
}

/// For tests: as if all had to stop for the addresses.
#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) fn pretend_all_have_to_go() {
    lock().all_have_to_go = true;
}

#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) fn have_all_to_go() -> bool {
    lock().all_have_to_go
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
        let mappings = has_runs.then(|| addresses::look_at_mappings(Instant::now()));
        let mappings = mappings.flatten();
        let looked = has_runs.then(|| process::look(Instant::now())).flatten();
        let (found, runs) = {
            let mut watched = lock();
            let found = look_at_all(&mut watched, looked, mappings, &left);
            let is_too_much = garbage::is_too_much(&watched.runs);
            (found, is_too_much.then(|| watched.runs.clone()))
        };
        let Found {
            stuck,
            overdue,
            speaks,
            worn_out,
            for_code,
            mut next,
        } = found;
        // Reporting takes locks of others, who may be waiting for ours.
        // Before `give_up`, after which it could not be said any more. And before the programs stop: whoever hears of an
        // end may start the next run at once, and that has to go to another process.
        // It is let go of here: this thread may sleep for long after that.
        if let Some(run) = speaks {
            if let Some(WornOut { all_go }) = worn_out {
                // Nobody knows whose doing it is.
                run.wear_out(0);
                if all_go {
                    stop_all(&lock());
                }
            }
            say_news_of_addresses(&run);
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

/// They are told at the next look, which is soon.
fn stop_all(watched: &Watched) {
    for run in &watched.runs {
        run.control.memory.stop_with_all();
    }
    wake();
}

/// Has `run` say what [`addresses`] has to say. The thread does that only while it watches somebody, and a run can end before that, or before
/// the thread has looked. So each run asks before it says its end.
pub(crate) fn say_news_of_addresses(run: &Running) {
    addresses::tell_if_new(|all_go| {
        run.wear_out(0);
        if all_go {
            let mut watched = lock();
            watched.all_have_to_go = true;
            stop_all(&watched);
        }
    });
}

/// While all programs together hold too much, or have news without end. Another one may pass the first in the meantime.
const OFTEN: Duration = Duration::from_millis(5);

type Runs = Vec<Arc<Running>>;

struct Found {
    /// They do not stop.
    stuck: Runs,
    /// Their end is to be said though their thread may come back.
    overdue: Runs,
    /// Any of them, for what the service has to know of the process.
    speaks: Option<Arc<Running>>,
    /// Nothing may begin here any more.
    worn_out: Option<WornOut>,
    /// It is to collect its garbage, for the room for machine code.
    for_code: Option<Arc<Running>>,
    /// When to look again.
    next: Option<Instant>,
}

/// Stops the runs that have to. `looked`: what was found about the memory of the whole process. `mappings`: when to look at those again.
fn look_at_all(
    watched: &mut Watched,
    looked: Option<Looked>,
    mappings: Option<Instant>,
    left: &LeftBy,
) -> Found {
    let now = Instant::now();
    let accounts: Vec<&Arc<Account>> = watched.runs.iter().map(|run| &run.control.memory).collect();
    let counts: Vec<&Account> = accounts.iter().map(|account| &***account).collect();
    let is_too_much = malloc::stop_largest(&counts, left);
    let code = code::look(&watched.runs, now);
    let mut next = (is_too_much || code.is_too_much).then_some(now + OFTEN);
    let (process, worn_out) = looked.map_or((None, None), |looked| {
        process::act(looked, &accounts, watched.began, now)
    });
    let speaks = watched.runs.first().cloned();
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
    let mappings = mappings.or(addresses::first_look_at_mappings(now));
    if !watched.runs.is_empty() {
        next = next.into_iter().chain(process).chain(mappings).min();
    }
    watched.wakes = next;
    Found {
        stuck,
        overdue,
        speaks,
        worn_out,
        for_code: code.asks,
        next,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "ptrcomp")]
    use crate::run::tests::{in_a_run, is_alone, running};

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
                all_have_to_go: false,
            };
            let found = look_at_all(&mut watched, None, None, &LeftBy::default());
            let is_soon = (found.next).is_some_and(|next| next <= Instant::now() + OFTEN);
            (is_soon, found.for_code.is_some())
        };
        assert_eq!(looks_soon(), (false, false));
        run.control.memory.javascript.fill_for_tests();
        assert_eq!(looks_soon(), (true, true));
        assert_eq!(looks_soon(), (true, false));
    }

    /// Else each run that begins would wake the thread, though it wakes soon enough by itself.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn it_knows_that_it_wakes_for_the_mappings() {
        if !is_alone("watchdog::tests::it_knows_that_it_wakes_for_the_mappings") {
            return;
        }
        let (run, _hears) = running(1);
        let same = run.clone();
        in_a_run(
            || (),
            move |scope, _| {
                same.control.attach(scope.thread_safe_handle()).unwrap();
            },
        );
        let now = Instant::now();
        let mut watched = Watched {
            runs: vec![run],
            wakes: None,
            began: None,
            all_have_to_go: false,
        };
        let process = Some(Looked::NotBefore(now + 2 * OFTEN));
        let found = look_at_all(&mut watched, process, Some(now + OFTEN), &LeftBy::default());
        assert_eq!([found.next, watched.wakes], [Some(now + OFTEN); 2]);

        // The run came after the thread had asked whether there are any.
        let hour = Duration::from_secs(3600);
        addresses::bound_mappings(65_530, || unreachable!("no thread looks"));
        let process = Some(Looked::NotBefore(now + hour));
        look_at_all(&mut watched, process, None, &LeftBy::default());
        let first = addresses::first_look_at_mappings(Instant::now());
        assert!(watched.wakes.is_some_and(|wakes| Some(wakes) <= first));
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
