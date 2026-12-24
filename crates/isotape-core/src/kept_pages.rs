//! Sees to it that V8 gives back the pages it keeps of ended programs.
//!
//! V8 keeps them for the next program. A task on a thread of V8's own closes them 8 to 16 seconds later, and goes on for
//! as long as it finds some. But when it finds none it ends, and V8 starts the next one only when another page comes and 12
//! seconds have passed since the last start. What programs leave in that time waits for a page that may never come:
//! <https://github.com/rifty-labs/isotape/issues/174>
//!
//! So a thread of ours leaves V8 a page now and then, with an isolate that is made and dropped. If V8's task is at work
//! that changes nothing, else it starts it. Whatever other programs do meanwhile, it cannot keep V8 from that. No program
//! waits: the task closes the pages without the lock of V8's store.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use crate::{counts, heap, malloc, threads};

/// Less than this may stay: small programs leave much less, and need no thread.
const MAY_STAY: usize = 16 * 1024 * 1024;

/// Longer than the 12 seconds in which V8 starts no task. For tests it can be another time.
static LOOK_EVERY_MS: AtomicU64 = AtomicU64::new(15_000);

/// How often programs have left pages, or may have.
static LEFT: AtomicU32 = AtomicU32::new(0);

/// Whether there is a thread that looks after them.
static IS_WATCHED: AtomicBool = AtomicBool::new(false);

/// A program has ended or has collected garbage. Not under a lock of [`heap`].
pub(crate) fn pages_were_left() {
    LEFT.fetch_add(1, Ordering::SeqCst);
    if !may_be_much() || IS_WATCHED.swap(true, Ordering::SeqCst) {
        return;
    }
    // It is no part of the program on this thread.
    let begun = malloc::uncounted(|| {
        // Not the watchdog: a lost thread can keep a lock of V8, and whoever makes an isolate may wait for it for ever.
        thread::Builder::new()
            .name("isotape-pages".into())
            .stack_size(threads::STACK_BYTES)
            .spawn(watch)
    });
    if begun.is_err() {
        // The next program that leaves something tries again.
        IS_WATCHED.store(false, Ordering::SeqCst);
    }
}

/// All that is open, so also what programs have. How much of it V8 keeps we do not know: a new program is charged for
/// more than it has opened, and one that got kept pages is not charged for them before it collects garbage.
fn may_be_much() -> bool {
    heap::heap_range().1 > MAY_STAY
}

/// Until little is open, or nothing was left between two looks: what was left before is gone then, or V8's task is at it.
fn watch() {
    let mut seen = LEFT.load(Ordering::SeqCst);
    loop {
        let pause = Duration::from_millis(LOOK_EVERY_MS.load(Ordering::Relaxed));
        thread::sleep(pause);
        let left = LEFT.load(Ordering::SeqCst);
        let is_done = look_after_kept_pages() && left == seen;
        if is_done || !may_be_much() {
            IS_WATCHED.store(false, Ordering::SeqCst);
            // Whoever left something just before that has started no other thread.
            let is_more = LEFT.load(Ordering::SeqCst) != left && may_be_much();
            if !is_more || IS_WATCHED.swap(true, Ordering::SeqCst) {
                return;
            }
        }
        seen = left;
    }
}

/// What the thread does each time. False if there was no room for it. For tests.
#[doc(hidden)]
pub fn look_after_kept_pages() -> bool {
    if !may_be_much() {
        return true;
    }
    // V8 ends the process if an isolate finds no room. Without it the pages stay for now: a run that needs the room
    // makes V8 close them itself.
    let Some(room) = heap::Room::ahead(0) else {
        return false;
    };
    drop(counts::isolate(v8::CreateParams::default()));
    drop(room);
    true
}

/// How long the thread waits before each look. For tests.
#[doc(hidden)]
pub fn look_after_kept_pages_every(time: Duration) {
    let time = time.as_millis().try_into().unwrap_or(u64::MAX);
    LOOK_EVERY_MS.store(time, Ordering::Relaxed);
}
