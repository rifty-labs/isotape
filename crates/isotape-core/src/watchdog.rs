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
    if let Some(at) = look.into_iter().chain(process::first_look(now)).min() {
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

/// Takes what there is, where no watchdog does.
#[cfg(test)]
pub(crate) fn take_news() -> bool {
    NEWS.swap(false, Ordering::Relaxed)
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
        let (found, runs) = ask_and_look(&left, Instant::now());
        let Found {
            stuck,
            overdue,
            speaks,
            worn_out,
            for_code,
            for_memory,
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
        for run in for_memory {
            run.control.ask_to_collect(Instant::now());
        }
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
    /// They are to collect theirs before they have to stop for what they hold.
    for_memory: Runs,
    /// When to look again.
    next: Option<Instant>,
}

/// Asks how much memory the process has, and looks at all runs. Returns them too if they hold too much garbage.
fn ask_and_look(left: &LeftBy, now: Instant) -> (Found, Option<Runs>) {
    // It is let go of without our lock: its outlet can go with it.
    let seen = lock().runs.first().cloned();
    let mut looked = seen.as_ref().and_then(|_| process::look(now));
    let mut watched = lock();
    // All that were there can have ended while we asked. What was found counts all the same, else programs that are short enough
    // are never seen. The one that was there says it: that can come after its end.
    let mut worn_out = None;
    if watched.runs.is_empty()
        && let (Some(seen), Some(looked)) = (&seen, looked.take())
    {
        worn_out = process::act(looked, &[&seen.control.memory], watched.began, now).1;
    }
    let mut found = look_at_all(&mut watched, looked, left);
    if worn_out.is_some() {
        // Whoever comes now was not there: it does not have to stop for this look.
        found.worn_out = Some(WornOut { all_go: false });
        found.speaks = seen.clone();
    }
    let is_too_much = garbage::is_too_much(&watched.runs);
    let runs = is_too_much.then(|| watched.runs.clone());
    drop(watched);
    (found, runs)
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
    let speaks = watched.runs.first().cloned();
    let mut look_at = |at| next = Some(next.map_or(at, |next| at.min(next)));
    let mut stuck = Vec::new();
    let mut overdue = Vec::new();
    let mut for_memory = Vec::new();
    // One collection is enough for both.
    let is_for_code =
        |run: &Arc<Running>| code.asks.as_ref().is_some_and(|it| Arc::ptr_eq(it, run));
    watched.runs.retain(|run| match run.control.look(now) {
        Look::Later(at) => {
            look_at(at);
            let control = &run.control;
            if control.memory.wants()
                && !control.is_stopped()
                && control.asked_at().is_none()
                && !is_for_code(run)
            {
                for_memory.push(run.clone());
            }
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
        speaks,
        worn_out,
        for_memory,
        for_code: code.asks,
        next,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
                all_have_to_go: false,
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

    /// The shortest programs are over before the system has answered. What it says counts all the same, before a break and after it,
    /// and the program that was there says what follows.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_look_counts_if_the_program_ends_while_the_system_is_asked() {
        if !is_alone("watchdog::tests::a_look_counts_if_the_program_ends_while_the_system_is_asked")
        {
            return;
        }
        process::bound_process(|| {
            let run = lock().runs[0].clone();
            forget(&run);
            Ok(1 << 50)
        });
        let start = Instant::now();
        let ends_while_we_ask = |began| {
            let (run, _hears) = running(1);
            add(&run, began);
            let (found, _) = ask_and_look(&LeftBy::default(), began);
            assert!(lock().runs.is_empty());
            let speaks = found
                .speaks
                .is_some_and(|speaks| Arc::ptr_eq(&speaks, &run));
            (found.worn_out, speaks)
        };
        assert_eq!(ends_while_we_ask(start), (None, false));
        // Nobody has to stop for it: whoever comes now was not there.
        let after_a_break = start + Duration::from_secs(1);
        let worn_out = Some(WornOut { all_go: false });
        assert_eq!(ends_while_we_ask(after_a_break), (worn_out, true));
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
