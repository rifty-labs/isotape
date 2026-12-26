//! Whose turn it is to go far past its share of the [range](crate::heap) until it has stopped.
//!
//! V8 cannot give up a request in the middle: an array or a `Map` that grows gets its next size, or the thread is lost, and all
//! runs of the process with it. That size can be far more than what is left of a share. What no share needs has room for one
//! such program, not for two. So they go one after another, and each is stopped with what it asked for.
//!
//! **Who waits:** only a program that V8 cannot go on with otherwise, see [`Share::gets_room_to_stop`]. It waits on its own thread and
//! holds no lock meanwhile. Whoever comes to its turn too late gets what is free then, which may be too little. Once it is told to stop it waits
//! no longer: it needs all of its time for that, since V8 collects its garbage first.
//!
//! **Whose turn is next:** that of the tenant who had one the longest time ago. By the order in which programs come, a tenant with
//! many would have all others wait for each of them.
//!
//! **When a turn is over:** when the isolate is gone, when the program goes on after all, or when its thread is lost. If somebody waits,
//! also when it has taken nothing for [`LONGEST_TURN`], and V8 is not collecting its garbage: it may be in a call that V8 cannot stop. If it has
//! so much that there is no room for the next one, that one waits on for as long as it can. [`Share::takes_what_is_free`] looks at the room itself,
//! whoever has the turn.
//!
//! [`Share::gets_room_to_stop`]: crate::heap::Share::gets_room_to_stop
//! [`Share::takes_what_is_free`]: crate::heap::Share::takes_what_is_free

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::heap::SLOTS;
use crate::{counts, malloc};

/// How long a program waits, all its waits together. In our tests eight that came at once, on eight processors with other work,
/// had all had their turns after 2.4 seconds.
pub(crate) const LONGEST_WAIT: Duration = Duration::from_secs(3);

/// How long a program can have the turn and take nothing while others wait. Most were through in less than half of it.
const LONGEST_TURN: Duration = Duration::from_secs(1);

/// The slot of the program that has the turn, and 1. Above [`SLOT_BITS`]: when it got it or last took something, see [`after_began`].
/// 0 if nobody has it. Changes from 0, and from one program to another, only under the lock of [`LINE`].
static TURN: AtomicU64 = AtomicU64::new(0);
const SLOT_BITS: u32 = 8;
const _: () = assert!(SLOTS < 1 << SLOT_BITS);
/// In place of the time while V8 collects garbage: it is always later than now.
const NOT_YET: u64 = u64::MAX >> SLOT_BITS;

static BEGAN: LazyLock<Instant> = LazyLock::new(Instant::now);

static LINE: Mutex<Line> = Mutex::new(Line::new());

/// Whoever holds this waits for nothing and allocates nothing.
fn line() -> MutexGuard<'static, Line> {
    malloc::reach_ahead();
    LINE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// In microseconds.
fn after_began(at: Instant) -> u64 {
    at.saturating_duration_since(*BEGAN).as_micros() as u64
}

fn whose(turn: u64) -> Option<usize> {
    (turn as usize & ((1 << SLOT_BITS) - 1)).checked_sub(1)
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

/// Whether the program in this slot has the turn now. It gets it if nobody has it any more, and nobody else is to have it first. If somebody
/// has had it for too long, only if there `is_room` beside what that one keeps.
pub(crate) fn takes_its_turn(
    slot: usize,
    tenant: u32,
    now: Instant,
    is_room: impl Fn() -> bool,
) -> bool {
    let mut line = line();
    let turn = TURN.load(Ordering::Relaxed);
    if whose(turn) == Some(slot) {
        return true;
    }
    let now = after_began(now);
    let since = turn >> SLOT_BITS;
    let is_too_long = || now.saturating_sub(since) >= LONGEST_TURN.as_micros() as u64;
    if turn != 0 && !(is_too_long() && is_room()) {
        return false;
    }
    if line.first().is_some_and(|first| first != slot) {
        return false;
    }
    let mine = now << SLOT_BITS | (slot as u64 + 1);
    // Whoever has it can take something just now, or be through.
    let is_mine = TURN.compare_exchange(turn, mine, Ordering::Acquire, Ordering::Relaxed);
    if is_mine.is_ok() {
        line.serve(slot, tenant);
    }
    is_mine.is_ok()
}

/// Waits for the turn, for `left` at most, which is less afterwards, and only until it `has_to_go_on` without. At the end of `left` it takes the turn of
/// one that has had it for too long also if there is no room. For the thread of the program, which holds no lock that another one needs.
pub(crate) fn wait(
    slot: usize,
    tenant: u32,
    left: &Cell<Duration>,
    is_room: impl Fn() -> bool,
    has_to_go_on: impl Fn() -> bool,
) {
    struct InLine(usize);
    impl Drop for InLine {
        fn drop(&mut self) {
            line().waiting[self.0] = None;
        }
    }
    line().comes(slot, tenant);
    let _in_line = InLine(slot);
    counts::waits_to_stop();
    let mut now = Instant::now();
    loop {
        let is_last = left.get().is_zero();
        if has_to_go_on() || takes_its_turn(slot, tenant, now, || is_last || is_room()) || is_last {
            return;
        }
        thread::sleep(Duration::from_millis(1));
        let before = now;
        now = Instant::now();
        left.set(left.get().saturating_sub(now - before));
    }
}

pub(crate) fn has_the_turn(slot: usize) -> bool {
    whose(TURN.load(Ordering::Relaxed)) == Some(slot)
}

/// The program in this slot has taken something, or V8 has collected its garbage. So it is on its way.
pub(crate) fn has_taken(slot: usize, now: Instant) {
    let turn = TURN.load(Ordering::Relaxed);
    if whose(turn) == Some(slot) {
        let mine = after_began(now) << SLOT_BITS | (slot as u64 + 1);
        // If that fails it is the turn of another one by now.
        let _ = TURN.compare_exchange(turn, mine, Ordering::Relaxed, Ordering::Relaxed);
    }
}

/// V8 begins to collect the garbage of the program in this slot, which can take seconds if the heap is large. Nobody else gets its turn until
/// [`has_taken`] is called after that.
pub(crate) fn is_collecting(slot: usize) {
    let turn = TURN.load(Ordering::Relaxed);
    if whose(turn) == Some(slot) {
        let mine = NOT_YET << SLOT_BITS | (slot as u64 + 1);
        let _ = TURN.compare_exchange(turn, mine, Ordering::Relaxed, Ordering::Relaxed);
    }
}

/// If the program in this slot has the turn, that is over. Runs in a signal handler too: it takes no lock and allocates nothing.
pub(crate) fn is_over(slot: usize) {
    let turn = TURN.load(Ordering::Relaxed);
    if whose(turn) == Some(slot) {
        let _ = TURN.compare_exchange(turn, 0, Ordering::Release, Ordering::Relaxed);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::run::tests::is_alone;

    /// Until [`is_over`], however long this test takes.
    pub(crate) fn has_the_turn_for_long(slot: usize) {
        TURN.store(NOT_YET << SLOT_BITS | (slot as u64 + 1), Ordering::Relaxed);
    }

    /// Since long ago.
    pub(crate) fn has_had_the_turn_for_too_long(slot: usize) {
        LazyLock::force(&BEGAN);
        thread::sleep(LONGEST_TURN);
        TURN.store(slot as u64 + 1, Ordering::Relaxed);
    }

    /// Where there is room.
    fn takes(slot: usize, tenant: u32, now: Instant) -> bool {
        takes_its_turn(slot, tenant, now, || true)
    }

    #[test]
    fn whoever_takes_nothing_for_a_while_loses_its_turn_to_one_that_waits() {
        if !is_alone(
            "to_stop::tests::whoever_takes_nothing_for_a_while_loses_its_turn_to_one_that_waits",
        ) {
            return;
        }
        let begun = *BEGAN;
        let after = |part: u32| begun + LONGEST_TURN / 4 * part;
        assert!(takes(0, 1, after(0)));
        assert!(!takes(1, 2, after(3)));
        has_taken(0, after(3));
        assert!(!takes(1, 2, after(6)));
        assert!(takes(0, 1, after(6)), "it has it still");
        assert!(takes(1, 2, after(7)));
        // What it does now says nothing about the other one.
        has_taken(0, after(20));
        is_collecting(0);
        is_over(0);
        assert!(has_the_turn(1) && !takes(0, 1, after(10)));
        assert!(takes(0, 1, after(11)));
        is_over(0);
        assert!(takes(1, 2, after(11)));
    }

    /// V8 can need seconds for that, and the program can do nothing meanwhile.
    #[test]
    fn nobody_loses_its_turn_while_its_garbage_is_collected() {
        if !is_alone("to_stop::tests::nobody_loses_its_turn_while_its_garbage_is_collected") {
            return;
        }
        let after = |turns: u32| *BEGAN + LONGEST_TURN * turns;
        assert!(takes(0, 1, after(0)));
        is_collecting(0);
        assert!(!takes(1, 2, after(100)));
        has_taken(0, after(100));
        assert!(!takes(1, 2, after(100)));
        assert!(takes(1, 2, after(101)));
    }

    /// Without room the next one would be refused what it needs, and lost, though it can still wait.
    #[test]
    fn nobody_takes_over_a_turn_without_room_before_the_end_of_its_wait() {
        if !is_alone(
            "to_stop::tests::nobody_takes_over_a_turn_without_room_before_the_end_of_its_wait",
        ) {
            return;
        }
        has_had_the_turn_for_too_long(0);
        assert!(!takes_its_turn(1, 2, Instant::now(), || false));
        let left = Cell::new(Duration::from_secs(20));
        let looks = Cell::new(0);
        let is_room = || {
            looks.set(looks.get() + 1);
            looks.get() == 3
        };
        wait(1, 2, &left, is_room, || false);
        assert!(has_the_turn(1));

        has_had_the_turn_for_too_long(0);
        left.set(Duration::from_millis(5));
        wait(1, 2, &left, || false, || false);
        assert!(has_the_turn(1), "it tries at least");
    }

    /// Whoever comes by when a turn is over does not go before those that wait.
    #[test]
    fn a_turn_goes_to_whoever_is_first_in_the_line() {
        if !is_alone("to_stop::tests::a_turn_goes_to_whoever_is_first_in_the_line") {
            return;
        }
        let now = Instant::now();
        assert!(takes(0, 1, now));
        line().comes(1, 1);
        line().comes(2, 2);
        is_over(0);
        assert!(!takes(3, 3, now) && !takes(1, 1, now));
        assert!(takes(2, 2, now));
        is_over(2);
        assert!(takes(1, 1, now));
        is_over(1);
        assert!(takes(3, 3, now), "nobody waits any more");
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
        wait(1, 1, &left, || true, looks_once_more);
        assert!(!has_the_turn(1) && left.get().is_zero());
        assert!(line().first().is_none());
        // The next one does not wait any more.
        looks.set(0);
        wait(1, 1, &left, || true, looks_once_more);
        assert_eq!(looks.get(), 1);

        // Once it has to go on it does so at once, and takes no turn then.
        left.set(Duration::from_secs(20));
        wait(
            1,
            1,
            &left,
            || true,
            || {
                is_over(0);
                true
            },
        );
        assert!(!has_the_turn(1) && line().first().is_none());
        assert!(!left.get().is_zero());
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
