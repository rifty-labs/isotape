//! Sees to it that V8 gives back the pages it keeps of ended programs.
//!
//! V8 keeps them for the next program. A task on a thread of V8's own closes them 8 to 16 seconds later, and goes on for
//! as long as it finds some. But when it finds none it ends, and V8 starts the next one only when another page comes and 12
//! seconds have passed since the last start. What programs leave in that time waits for a page that may never come:
//! <https://github.com/rifty-labs/isotape/issues/174>
//!
//! So a thread of ours leaves V8 a page now and then, with an isolate that is made and dropped. If V8's task is at work
//! that changes nothing, else it starts it. Whatever other programs do meanwhile, it cannot keep V8 from that. The task closes
//! the pages without the lock of V8's store, so no program waits for that.
//!
//! If the process is not far from its [bound](crate::bound_process), it does not wait for that task: it has V8 give back all
//! at once, see [`give_back`].
//!
//! The same thread sees to it that a state nobody starts from any more is not kept loaded, see [`spare::look`].

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use crate::{counts, engine, heap, isolate, spare, sys, threads};

/// Less than this may stay: small programs leave much less, and do not wake the thread.
const MAY_STAY: usize = 16 * 1024 * 1024;

/// Longer than the 12 seconds in which V8 starts no task. For tests it can be another time.
static LOOK_EVERY_MS: AtomicU64 = AtomicU64::new(15_000);

/// How often programs have left pages, or may have.
static LEFT: AtomicU32 = AtomicU32::new(0);

/// Whether the thread looks after them. Else it sleeps until it is woken.
static IS_AWAKE: AtomicBool = AtomicBool::new(false);

/// How many isolates were gone when somebody asked for what they have left, and those of whom V8 has given it back.
static ASKED_FOR: AtomicUsize = AtomicUsize::new(0);
static GIVEN_BACK: AtomicUsize = AtomicUsize::new(0);

static THREAD: OnceLock<Thread> = OnceLock::new();

/// Starts the thread, if there is none yet. It is not the watchdog: a lost thread can keep a lock of V8, and whoever makes
/// an isolate may wait for it for ever.
pub(crate) fn start() -> io::Result<()> {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    if THREAD.get().is_some() {
        return Ok(());
    }
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    if THREAD.get().is_none() {
        let started = thread::Builder::new()
            .name("isotape-pages".into())
            .stack_size(threads::STACK_BYTES)
            .spawn(watch)?;
        THREAD.get_or_init(|| started.thread().clone());
    }
    Ok(())
}

pub(crate) fn is_started() -> bool {
    THREAD.get().is_some()
}

/// A program has ended or has collected garbage. That can be anywhere on its stack, so this only wakes the thread: it
/// neither allocates nor takes a lock.
pub(crate) fn pages_were_left() {
    LEFT.fetch_add(1, Ordering::SeqCst);
    if may_be_much() {
        look_from_now_on();
    }
}

/// Wakes the thread. It neither allocates nor takes a lock.
pub(crate) fn look_from_now_on() {
    if !IS_AWAKE.load(Ordering::SeqCst)
        && !IS_AWAKE.swap(true, Ordering::SeqCst)
        && let Some(thread) = THREAD.get()
    {
        thread.unpark();
    }
}

/// Asks for all pages that V8 keeps of ended programs, without waiting for them. `gone`: how many isolates are gone. For the
/// watchdog, which must not do it itself: a lost thread can keep a lock of V8.
pub(crate) fn give_back(gone: usize) {
    ASKED_FOR.store(gone, Ordering::Release);
    if let Some(thread) = THREAD.get() {
        thread.unpark();
    }
}

/// Whether V8 keeps nothing of the `gone` isolates that are gone.
pub(crate) fn is_given_back(gone: usize) -> bool {
    GIVEN_BACK.load(Ordering::Acquire) == gone
}

/// `empty`: has V8 give back what it keeps, or says that there was no room for it: then it is still asked for. Whether somebody has
/// asked for that.
pub(crate) fn give_back_what_is_asked_for(empty: impl FnOnce() -> bool) -> bool {
    let asked_for = ASKED_FOR.load(Ordering::Acquire);
    let is_asked = !is_given_back(asked_for);
    if is_asked && empty() {
        GIVEN_BACK.store(asked_for, Ordering::Release);
    }
    is_asked
}

/// Sleeps for `pause`, or until it is woken if there is none, and does what is asked for meanwhile.
fn sleep(pause: Option<Duration>) {
    let until = pause.map(|pause| Instant::now() + pause);
    loop {
        give_back_what_is_asked_for(|| isolate::for_no_run(heap::empty_the_store_for_the_bound));
        match until.map(|until| until.saturating_duration_since(Instant::now())) {
            None if IS_AWAKE.load(Ordering::SeqCst) => return,
            None => thread::park(),
            Some(Duration::ZERO) => return,
            Some(rest) => thread::park_timeout(rest),
        }
    }
}

/// All that is open, so also what programs have. How much of it V8 keeps we do not know: a new program is charged for
/// more than it has opened, and one that got kept pages is not charged for them before it collects garbage.
fn may_be_much() -> bool {
    heap::heap_range().1 > MAY_STAY
}

fn watch() {
    if let Err(error) = sys::guard_stack() {
        engine::die(format_args!("the system refused to guard a stack: {error}"));
    }
    loop {
        sleep(None);
        look_until_it_is_done();
    }
}

fn look_until_it_is_done() {
    let mut seen = LEFT.load(Ordering::SeqCst);
    loop {
        let pause = Duration::from_millis(LOOK_EVERY_MS.load(Ordering::Relaxed));
        sleep(Some(pause));
        let left = LEFT.load(Ordering::SeqCst);
        // First: what goes with an isolate that was made ahead may be kept too.
        look_after_the_spare();
        let has_looked = look_after_kept_pages();
        if is_done(has_looked, left != seen, may_be_much()) {
            IS_AWAKE.store(false, Ordering::SeqCst);
            // Whoever left something just before that has not woken us.
            let is_more =
                spare::may_forget_a_state() || LEFT.load(Ordering::SeqCst) != left && may_be_much();
            if !is_more || IS_AWAKE.swap(true, Ordering::SeqCst) {
                return;
            }
        }
        seen = left;
    }
}

/// If nothing was left between two looks, what was left before is gone, or V8's task is at it. But a look that found no
/// room has asked V8 for nothing.
fn is_done(has_looked: bool, has_more: bool, may_be_much: bool) -> bool {
    !may_be_much || has_looked && !has_more
}

/// What the thread does each time for an isolate that was made ahead from a state: see [`spare::look`]. For tests.
#[doc(hidden)]
pub fn look_after_the_spare() -> bool {
    spare::look()
}

/// What the thread does each time. False if there was no room for it. For tests.
#[doc(hidden)]
pub fn look_after_kept_pages() -> bool {
    if !may_be_much() {
        return true;
    }
    // The process has to end if an isolate finds no room. Without it the pages stay for now: a run that needs the room
    // makes V8 close them itself.
    let Some(room) = heap::Room::ahead(0) else {
        return false;
    };
    isolate::for_no_run(|| heap::give_up(counts::isolate(v8::CreateParams::default())));
    drop(room);
    true
}

/// How long the thread waits before each look. For tests.
#[doc(hidden)]
pub fn look_after_kept_pages_every(time: Duration) {
    let time = time.as_millis().try_into().unwrap_or(u64::MAX);
    LOOK_EVERY_MS.store(time, Ordering::Relaxed);
}

/// Whether the thread looks. For tests.
#[doc(hidden)]
pub fn is_looking_after_kept_pages() -> bool {
    IS_AWAKE.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::tests::is_alone;

    /// Also when it has nothing else to do.
    #[test]
    fn the_thread_has_v8_give_back_what_is_asked_for() {
        if !is_alone("kept_pages::tests::the_thread_has_v8_give_back_what_is_asked_for") {
            return;
        }
        start().unwrap();
        for gone in 1..4 {
            assert!(!is_given_back(gone));
            give_back(gone);
            while !is_given_back(gone) {
                thread::yield_now();
            }
            // The second one comes while it sleeps between two looks.
            look_from_now_on();
        }
    }

    #[test]
    fn a_look_that_found_no_room_is_tried_again() {
        assert!(!is_done(false, false, true));
        assert!(
            !is_done(true, true, true),
            "nor is it done while programs leave more"
        );
        assert!(is_done(true, false, true));
        assert!(is_done(false, true, false), "little is open");
    }
}
