//! Gives back the pages that V8 keeps of ended programs, once nobody uses them any more.
//!
//! V8 keeps them for the next program, and mostly gives them back by itself after 8 to 16 seconds. But its task for
//! that ends when it finds none, and V8 starts the next one only when another page comes, and not within 12 seconds.
//! What programs leave in that time stays until one ends or collects garbage later. If none does, it would stay for
//! as long as the process lives. <https://github.com/rifty-labs/isotape/issues/174>

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use crate::{counts, heap, malloc, threads};

/// Less than this may stay: small programs leave much less, and the next one begins sooner with it.
const MAY_STAY: usize = 16 * 1024 * 1024;

/// After so many looks the pages go though programs still leave some. Else a tenant with a run now and then could keep
/// those of all others.
const MOST_LOOKS: u32 = 4;

/// Longer than the 12 seconds in which V8 starts no task. For tests it can be another time.
static LOOK_EVERY_MS: AtomicU64 = AtomicU64::new(15_000);

/// How often programs have left pages, or may have.
static LEFT: AtomicU32 = AtomicU32::new(0);

/// Whether there is a thread that looks.
static IS_WATCHED: AtomicBool = AtomicBool::new(false);

static LOOKS: Mutex<Looks> = Mutex::new(Looks { left: 0, count: 0 });

/// What that thread has seen.
struct Looks {
    /// [`LEFT`] at the last look.
    left: u32,
    /// Since the pages began to be many, or were given back.
    count: u32,
}

impl Looks {
    /// Whether the pages have to go now. While programs follow each other they use them.
    fn is_time(&mut self, left: u32) -> bool {
        let is_quiet = std::mem::replace(&mut self.left, left) == left;
        self.count += 1;
        let is_time = is_quiet || self.count >= MOST_LOOKS;
        if is_time {
            self.count = 0;
        }
        is_time
    }
}

/// A program has ended or has collected garbage. Not under a lock of [`heap`].
pub(crate) fn pages_were_left() {
    let left = LEFT.fetch_add(1, Ordering::Relaxed) + 1;
    if !has_much() || IS_WATCHED.swap(true, Ordering::SeqCst) {
        return;
    }
    *LOOKS.lock().unwrap_or_else(PoisonError::into_inner) = Looks { left, count: 0 };
    // It is no part of the program on this thread.
    let begun = malloc::uncounted(|| {
        // Not the watchdog: a lost thread can keep a lock of V8, and whoever makes an isolate may wait for it for ever.
        thread::Builder::new()
            .name("isotape-quiet".into())
            .stack_size(threads::STACK_BYTES)
            .spawn(watch)
    });
    if begun.is_err() {
        // The next program that leaves something tries again.
        IS_WATCHED.store(false, Ordering::SeqCst);
    }
}

fn has_much() -> bool {
    heap::nobodys() > MAY_STAY
}

/// Until little is left.
fn watch() {
    loop {
        let pause = Duration::from_millis(LOOK_EVERY_MS.load(Ordering::Relaxed));
        thread::sleep(pause);
        look_for_quiet();
        if !has_much() {
            IS_WATCHED.store(false, Ordering::SeqCst);
            // Whoever left something just before that has started no other thread.
            if !has_much() || IS_WATCHED.swap(true, Ordering::SeqCst) {
                return;
            }
        }
    }
}

/// What the thread does each time. For tests.
#[doc(hidden)]
pub fn look_for_quiet() {
    let left = LEFT.load(Ordering::Relaxed);
    let mut looks = LOOKS.lock().unwrap_or_else(PoisonError::into_inner);
    let is_time = looks.is_time(left);
    drop(looks);
    if is_time && has_much() {
        give_back();
    }
}

/// How long the thread waits before each look. For tests.
#[doc(hidden)]
pub fn look_for_quiet_every(time: Duration) {
    let time = time.as_millis().try_into().unwrap_or(u64::MAX);
    LOOK_EVERY_MS.store(time, Ordering::Relaxed);
}

fn give_back() {
    /// Much more than V8 needs to close all there can be. On a busy machine it may be too short, and then force helps.
    const SOON: Duration = Duration::from_secs(1);
    const OFTEN: Duration = Duration::from_millis(10);
    let before = heap::nobodys();
    // An isolate that goes leaves pages. So V8 starts its task, on a thread of its own, and no program waits for that.
    malloc::uncounted(|| drop(counts::isolate(v8::CreateParams::default())));
    for _ in 0..SOON.as_millis() / OFTEN.as_millis() {
        // Programs may leave new ones meanwhile.
        if heap::nobodys() < before / 2 {
            return;
        }
        thread::sleep(OFTEN);
    }
    // V8 did not. This always helps, but meanwhile no program gets a page that V8 keeps, or leaves one there.
    heap::empty_the_store();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_time_when_nothing_was_left_since_the_last_look_and_at_every_fourth() {
        let mut looks = Looks { left: 7, count: 0 };
        assert!(looks.is_time(7), "nothing since the program that began it");
        assert_eq!(
            [8, 9, 9].map(|left| looks.is_time(left)),
            [false, false, true]
        );
        let busy = [10, 11, 12, 13, 14, 15, 16, 17].map(|left| looks.is_time(left));
        assert_eq!(busy, [false, false, false, true, false, false, false, true]);
    }
}
