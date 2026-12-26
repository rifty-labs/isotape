//! Whose turn it is to go far past its share of the [range](crate::heap) until it has stopped.
//!
//! V8 cannot give up a request in the middle: an array or a `Map` that grows gets its next size, or the thread is lost, and all
//! runs of the process with it. That size can be far more than what is left of a share. What no share needs has room for one
//! such program, not for two. So they go one after another, and each is stopped with what it asked for.
//!
//! 1. There is one turn. Whoever needs more than its share takes it if it is free. If not, it waits, for [`LONGEST_WAIT`] at most in all,
//!    and not once it is told to stop: it needs all of its time for that.
//! 2. Next is the tenant that had a turn the longest time ago. By the order in which programs come, a tenant with many would have all others
//!    wait for each of them.
//! 3. A turn is over when the isolate is gone, when the program goes on after all, or when its thread is lost. Never because time has passed:
//!    what that program has taken would still be there. A thread that did not stop in time can still come back, so it keeps the turn until
//!    its process ends.
//! 4. Whoever has waited in vain goes on without the turn, and gets what is free then. That can be too little, and then its thread is lost.
//! 5. The turn is no promise of room. [`Share::takes_what_is_free`] looks at that itself, under the lock of the heap.
//!
//! They go one after another also while the shares leave much free. V8 does not say how much it needs, and it can be three times what the program
//! has: many that look at once would all find enough, and then it is not.
//!
//! [`Share::takes_what_is_free`]: crate::heap::Share::takes_what_is_free

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::heap::SLOTS;
use crate::{counts, malloc};

/// How long a program waits, all its waits together. In our tests eight that came at once had all had their turns by
/// then, but on a machine with much other work. In a unit test it is so long that a slow machine does not end it.
pub(crate) const LONGEST_WAIT: Duration = Duration::from_secs(if cfg!(test) { 60 } else { 3 });

/// The slot of the program that has the turn, and 1. 0 if nobody has it. Somebody gets it only under the lock of [`LINE`].
static TURN: AtomicUsize = AtomicUsize::new(0);

/// A bit for each slot whose thread was lost, maybe while it waited. [`line`] takes it out.
static LOST: AtomicU64 = AtomicU64::new(0);
const _: () = assert!(SLOTS <= u64::BITS as usize);

static LINE: Mutex<Line> = Mutex::new(Line::new());

/// Whoever holds this allocates nothing, and takes no other lock.
fn line() -> MutexGuard<'static, Line> {
    malloc::reach_ahead();
    let mut line = LINE.lock().unwrap_or_else(PoisonError::into_inner);
    if LOST.load(Ordering::Relaxed) != 0 {
        let lost = LOST.swap(0, Ordering::Relaxed);
        for (slot, waits) in line.waiting.iter_mut().enumerate() {
            if lost & 1 << slot != 0 {
                *waits = None;
            }
        }
    }
    line
}

struct Line {
    /// By slot: who waits.
    waiting: [Option<Waits>; SLOTS],
    /// The tenants that had a turn last. One that is no longer here had its own before 64 others.
    served: [Option<Served>; SLOTS],
    /// Counts whoever comes and each turn.
    count: u64,
}

#[derive(Clone, Copy)]
struct Waits {
    tenant: u32,
    came: u64,
}

#[derive(Clone, Copy)]
struct Served {
    tenant: u32,
    at: u64,
}

impl Line {
    const fn new() -> Self {
        Self {
            waiting: [None; SLOTS],
            served: [None; SLOTS],
            count: 0,
        }
    }

    fn count(&mut self) -> u64 {
        self.count += 1;
        self.count
    }

    /// If it waits already it keeps its place.
    fn comes(&mut self, slot: usize, tenant: u32) {
        if self.waiting[slot].is_none() {
            let came = self.count();
            self.waiting[slot] = Some(Waits { tenant, came });
        }
    }

    /// When the tenant last had a turn. 0: never, or long ago.
    fn last_served(&self, tenant: u32) -> u64 {
        let mut served = self.served.iter().flatten();
        served.find(|it| it.tenant == tenant).map_or(0, |it| it.at)
    }

    fn first(&self) -> Option<usize> {
        let waiting = self.waiting.iter().enumerate();
        waiting
            .filter_map(|(slot, waits)| Some((slot, (*waits)?)))
            .min_by_key(|(_, waits)| (self.last_served(waits.tenant), waits.came))
            .map(|(slot, _)| slot)
    }

    fn serve(&mut self, slot: usize, tenant: u32) {
        self.waiting[slot] = None;
        let at = self.count();
        let same = |it: &Option<Served>| it.is_some_and(|it| it.tenant == tenant);
        let place = self.served.iter().position(same).unwrap_or_else(|| {
            let places = self.served.iter().enumerate();
            let oldest = places.min_by_key(|(_, it)| it.map_or(0, |it| it.at));
            oldest.map_or(0, |(place, _)| place)
        });
        self.served[place] = Some(Served { tenant, at });
    }
}

/// See [`heap::get_ready`](crate::heap::get_ready).
pub(crate) fn get_ready() {
    drop(line());
}

/// Whether the program in this slot has the turn now. It gets it if nobody has it, and if nobody else is to have it first.
pub(crate) fn takes(slot: usize, tenant: u32) -> bool {
    let mut line = line();
    // What the last one closed counts as closed after this.
    match TURN.load(Ordering::Acquire) {
        0 => {}
        has => return has == slot + 1,
    }
    if line.first().is_some_and(|first| first != slot) {
        return false;
    }
    TURN.store(slot + 1, Ordering::Relaxed);
    line.serve(slot, tenant);
    true
}

/// Waits until the program has its turn, for `left` at most, which is less afterwards, and only until it `has_to_stop`. Whether it has the turn
/// now. For the thread of the program, which holds no lock that another one needs.
pub(crate) fn wait(
    slot: usize,
    tenant: u32,
    left: &Cell<Duration>,
    has_to_stop: impl Fn() -> bool,
) -> bool {
    struct InLine(usize);
    impl Drop for InLine {
        fn drop(&mut self) {
            line().waiting[self.0] = None;
        }
    }
    line().comes(slot, tenant);
    let _in_line = InLine(slot);
    counts::waits_to_stop();
    let mut before = Instant::now();
    loop {
        if has_to_stop() {
            return false;
        }
        if takes(slot, tenant) {
            return true;
        }
        if left.get().is_zero() {
            return false;
        }
        thread::sleep(Duration::from_millis(1));
        let now = Instant::now();
        left.set(left.get().saturating_sub(now - before));
        before = now;
    }
}

pub(crate) fn has_the_turn(slot: usize) -> bool {
    TURN.load(Ordering::Relaxed) == slot + 1
}

/// Whether anybody has the turn or waits for it. Between two turns nobody has it for a moment.
pub(crate) fn is_taken() -> bool {
    // Nobody can go from the line to the turn while we look.
    let line = line();
    line.waiting.iter().any(Option::is_some) || TURN.load(Ordering::Relaxed) != 0
}

/// The turn of the program in this slot is over, if it has it.
pub(crate) fn is_over(slot: usize) {
    // That is asked for each piece that V8 opens.
    if has_the_turn(slot) {
        let _ = TURN.compare_exchange(slot + 1, 0, Ordering::Release, Ordering::Relaxed);
    }
}

/// The same for one whose thread is lost, and it no longer waits. Runs in a signal handler too: it takes no lock and allocates nothing.
pub(crate) fn is_lost(slot: usize) {
    is_over(slot);
    LOST.fetch_or(1 << slot, Ordering::Relaxed);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::run::tests::is_alone;

    /// Until [`is_over`].
    pub(crate) fn has_the_turn_for_long(slot: usize) {
        assert!(takes(slot, u32::MAX));
    }

    /// Until the test is over.
    pub(crate) fn waits_in_line(slot: usize) {
        line().comes(slot, u32::MAX);
    }

    /// Whoever comes by when a turn is over does not go before those that wait.
    #[test]
    fn a_turn_goes_to_whoever_is_first_in_the_line() {
        if !is_alone("to_stop::tests::a_turn_goes_to_whoever_is_first_in_the_line") {
            return;
        }
        assert!(takes(0, 1));
        line().comes(1, 1);
        line().comes(2, 2);
        is_over(0);
        assert!(!takes(3, 3) && !takes(1, 1));
        assert!(takes(2, 2));
        // That is over, and not the turn of another one.
        is_over(0);
        assert!(has_the_turn(2));
        is_over(2);
        assert!(takes(1, 1));
        is_over(1);
        assert!(takes(3, 3), "nobody waits any more");
    }

    /// V8 comes to its limit for one array after the other. Who waits for the turn waits for this one.
    #[test]
    fn whoever_has_the_turn_does_not_stand_in_line_for_it() {
        if !is_alone("to_stop::tests::whoever_has_the_turn_does_not_stand_in_line_for_it") {
            return;
        }
        assert!(takes(0, 1));
        line().comes(1, 2);
        assert!(takes(0, 1) && has_the_turn(0));
    }

    #[test]
    fn a_wait_has_an_end_and_leaves_the_line() {
        if !is_alone("to_stop::tests::a_wait_has_an_end_and_leaves_the_line") {
            return;
        }
        has_the_turn_for_long(0);
        let left = Cell::new(Duration::from_millis(5));
        let looks = Cell::new(0);
        let looks_once_more = || {
            looks.set(looks.get() + 1);
            false
        };
        assert!(!wait(1, 1, &left, looks_once_more));
        assert!(!has_the_turn(1) && left.get().is_zero());
        assert!(line().first().is_none());
        // The next one does not wait any more.
        looks.set(0);
        assert!(!wait(1, 1, &left, looks_once_more));
        assert_eq!(looks.get(), 1);

        // Once it has to stop it does so at once, and takes no turn then.
        left.set(Duration::from_secs(20));
        let has_to_stop = || {
            is_over(0);
            true
        };
        assert!(!wait(1, 1, &left, has_to_stop));
        assert!(!is_taken() && line().first().is_none());
        assert!(!left.get().is_zero());

        assert!(wait(1, 1, &left, || false));
        assert!(has_the_turn(1) && line().first().is_none());
    }

    /// Its thread does not come back to leave the line.
    #[test]
    fn a_thread_that_is_lost_while_it_waits_is_in_nobodys_way() {
        if !is_alone("to_stop::tests::a_thread_that_is_lost_while_it_waits_is_in_nobodys_way") {
            return;
        }
        assert!(takes(0, 1));
        line().comes(1, 2);
        is_lost(1);
        assert!(has_the_turn(0));
        is_over(0);
        assert!(takes(2, 3));
    }

    /// All that wait, in the order in which they get their turns.
    fn order(line: &mut Line) -> Vec<usize> {
        std::iter::from_fn(|| {
            let slot = line.first()?;
            let tenant = line.waiting[slot].unwrap().tenant;
            line.serve(slot, tenant);
            Some(slot)
        })
        .collect()
    }

    #[test]
    fn turns_go_round_by_tenant() {
        let mut line = Line::new();
        for slot in 0..8 {
            line.comes(slot, 1);
        }
        line.comes(8, 2);
        line.comes(9, 3);
        line.comes(10, 2);
        assert_eq!(order(&mut line), [0, 8, 9, 1, 10, 2, 3, 4, 5, 6, 7]);
        // It is remembered when nobody waits any more.
        line.comes(0, 1);
        line.comes(1, 3);
        line.comes(2, 4);
        assert_eq!(order(&mut line), [2, 1, 0]);
    }

    /// Whoever comes back again and again stays behind those that have waited since.
    #[test]
    fn a_tenant_that_comes_again_at_once_does_not_go_before_another() {
        let mut line = Line::new();
        line.comes(9, 2);
        for round in 0..3 {
            line.serve(round, 1);
            line.comes(round, 1);
            assert_eq!(line.first(), Some(9));
        }
    }

    #[test]
    fn only_the_tenants_that_were_served_longest_ago_are_forgotten() {
        let mut line = Line::new();
        for tenant in 0..=SLOTS as u32 {
            line.serve(0, tenant);
        }
        assert_eq!(line.last_served(0), 0);
        assert!((1..=SLOTS as u32).all(|tenant| line.last_served(tenant) > 0));
    }
}
