//! Whose turn it is to go far past its share of the [range](crate::heap) until it has stopped.
//!
//! V8 cannot give up a request in the middle: an array or a `Map` that grows gets its next size, or the thread is lost, and all
//! runs of the process with it. That size can be far more than what is left of a share. What no share needs has room for one
//! such program, not for two. So they go one after another, and each is stopped with what it asked for.
//!
//! **Who waits:** only a program that V8 cannot go on with otherwise, see [`Share::gets_room_to_stop`], and only if what the shares leave
//! free is not enough for it and for all that go on already. Those have not taken it yet: V8 collects their garbage first. It waits on its own
//! thread and holds no lock meanwhile. Whoever comes to its turn too late gets what is free then, which may be too little. Once it is told to stop
//! it waits no longer: it needs all of its time for that.
//!
//! **Whose turn is next:** that of the tenant who had one the longest time ago. By the order in which programs come, a tenant with
//! many would have all others wait for each of them.
//!
//! **When a turn is over:** when the isolate is gone, when the program goes on after all, or when its thread is lost. If somebody waits,
//! also when it has taken nothing for [`LONGEST_TURN`], and V8 is not collecting its garbage: it may be in a call that V8 cannot stop. And when it
//! has had it for [`LONGEST_WAIT`], whatever it takes. If it has so much that there is no room for the next one, that one waits on for as long as it can.
//! [`Share::takes_what_is_free`] looks at the room itself, whoever has the turn.
//!
//! [`Share::gets_room_to_stop`]: crate::heap::Share::gets_room_to_stop
//! [`Share::takes_what_is_free`]: crate::heap::Share::takes_what_is_free

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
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

/// The slot of the program that has the turn, and 1. 0 if nobody has it. Somebody gets it only under the lock of [`LINE`].
static TURN: AtomicUsize = AtomicUsize::new(0);

/// By slot: the programs that go on, in their turn or because there is enough for them, and are not through yet. When they did, or last took
/// something: see [`after_began`]. One less if V8 has collected its garbage since then, so it is about to take something. 0 for all others. Only the
/// thread of the program changes it.
static GOING: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
/// In place of the time while V8 collects garbage: it is always later than now, and odd.
const NOT_YET: u64 = u64::MAX;

/// By slot: how much each of these can still take of what the shares leave. Only the thread of the program changes it.
static NEEDS: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(0) }; SLOTS];

/// A bit for each slot whose thread was lost, maybe while it waited. [`line`] takes it out.
static LOST: AtomicU64 = AtomicU64::new(0);
const _: () = assert!(SLOTS <= u64::BITS as usize);

#[cfg(not(test))]
static BEGAN: LazyLock<Instant> = LazyLock::new(Instant::now);
/// Long enough ago for a turn to be over.
#[cfg(test)]
static BEGAN: LazyLock<Instant> = LazyLock::new(|| Instant::now() - LONGEST_TURN);

static LINE: Mutex<Line> = Mutex::new(Line::new());

/// Whoever holds this allocates nothing, and waits at most for the lock of [`heap`](crate::heap). Nobody holds that one and asks for this.
fn line() -> MutexGuard<'static, Line> {
    // So far that the stack does not end while we take the other lock.
    malloc::reach_far_ahead();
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

/// In half microseconds, always even, and never 0.
fn after_began(at: Instant) -> u64 {
    ticks(at.saturating_duration_since(*BEGAN)) + 2
}

fn whose_turn() -> Option<usize> {
    TURN.load(Ordering::Relaxed).checked_sub(1)
}

/// Whether the program in this slot goes on past its share, and is not through yet.
pub(crate) fn is_going(slot: usize) -> bool {
    GOING[slot].load(Ordering::Relaxed) != 0
}

const fn ticks(time: Duration) -> u64 {
    time.as_micros() as u64 * 2
}

/// Whether `since` was too long before `now` for one that takes something.
fn is_too_long(since: u64, now: u64) -> bool {
    now.saturating_sub(since) >= ticks(LONGEST_TURN)
}

/// What those of `whom` that go on can still take. Whoever has taken nothing for long is not on its way.
fn needed_by(now: u64, whom: impl Fn(usize) -> bool) -> usize {
    let going = GOING.iter().zip(&NEEDS).enumerate();
    going
        .filter(|(slot, (since, _))| {
            let since = since.load(Ordering::Relaxed);
            whom(*slot) && since != 0 && !is_too_long(since, now)
        })
        .map(|(_, (_, needs))| needs.load(Ordering::Relaxed))
        .sum()
}

/// A program that needs more than its share to stop.
#[derive(Clone, Copy)]
pub(crate) struct Asks {
    pub(crate) slot: usize,
    pub(crate) tenant: u32,
    /// The most that it can take of what the shares leave, until it asks again.
    pub(crate) needs: usize,
}

struct Line {
    /// By slot: who waits.
    waiting: [Option<Waits>; SLOTS],
    /// The tenants that had a turn last. One that is no longer here had its own before 64 others.
    served: [Option<Served>; SLOTS],
    /// Counts whoever comes and each turn.
    count: u64,
    /// When the one that has the turn got it, see [`after_began`].
    turn_began: u64,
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
            turn_began: 0,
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

    /// Under the lock, so that two do not count on the same.
    fn goes_on(&mut self, asks: Asks, now: u64) {
        NEEDS[asks.slot].store(asks.needs, Ordering::Relaxed);
        GOING[asks.slot].store(now, Ordering::Relaxed);
    }
}

/// Whether there is room for a program that [`Asks`].
pub(crate) struct Room<Rest, Beside> {
    /// How much the shares leave beside what it is given, which it asks for under the lock of [`heap`](crate::heap).
    pub(crate) rest: Rest,
    /// Whether what is nobody's leaves room for the turn of this one.
    pub(crate) is_beside: Beside,
}

/// Whether the program can go on: it has the turn now, or the shares leave enough for it and all others that go on. It gets the turn if nobody has it
/// any more, and nobody else is to have it first. If somebody has had it for too long, only if there is room beside what that one keeps. One that keeps
/// taking has it for no longer than others can wait, [`LONGEST_WAIT`].
///
/// `is_last`: it does not wait any more. So it takes the turn also without that room.
pub(crate) fn goes_on(
    asks: Asks,
    now: Instant,
    room: &Room<impl Fn(&dyn Fn() -> usize) -> usize, impl Fn() -> bool>,
    is_last: bool,
) -> bool {
    let slot = asks.slot;
    let mut line = line();
    let now = after_began(now);
    let had = TURN.load(Ordering::Acquire).checked_sub(1);
    if had == Some(slot) {
        // Others wait for it, and not it for them. And to ask is not to take: its time does not begin again.
        NEEDS[slot].store(asks.needs, Ordering::Relaxed);
        return true;
    }
    let is_first = line.first().is_none_or(|first| first == slot);
    // Not before one that needs more: others could go by for as long as that one waits.
    let is_enough = (is_first || is_going(slot))
        && (room.rest)(&|| needed_by(now, |other| other != slot)) >= asks.needs;
    let is_over = had.is_none_or(|had| {
        let since = GOING[had].load(Ordering::Relaxed);
        let is_at_its_end = since.is_multiple_of(2) && line.turn_began + ticks(LONGEST_WAIT) <= now;
        (is_too_long(since, now) || is_at_its_end) && (is_last || (room.is_beside)())
    });
    // One that counts on what is left would find it taken.
    let is_alone = || needed_by(now, |other| other != slot && Some(other) != had) == 0;
    let is_mine = is_first && is_over && (is_enough || is_last || is_alone());
    if is_mine {
        // Whoever had it can be through meanwhile, or take something: then its own thread sees that it has the turn no longer.
        TURN.swap(slot + 1, Ordering::Acquire);
        line.turn_began = now;
        line.serve(slot, asks.tenant);
    }
    if is_mine || is_enough {
        line.goes_on(asks, now);
    }
    is_mine || is_enough
}

/// It goes on as it is: it cannot wait. Others count what it needs.
pub(crate) fn goes_on_anyway(asks: Asks) {
    line().goes_on(asks, after_began(Instant::now()));
}

/// Waits until the program can go on, for `left` at most, which is less afterwards, and only until it `has_to_go_on` as it is. For the thread of
/// the program, which holds no lock that another one needs.
pub(crate) fn wait(
    asks: Asks,
    left: &Cell<Duration>,
    room: &Room<impl Fn(&dyn Fn() -> usize) -> usize, impl Fn() -> bool>,
    has_to_go_on: impl Fn() -> bool,
) {
    struct InLine(usize);
    impl Drop for InLine {
        fn drop(&mut self) {
            line().waiting[self.0] = None;
        }
    }
    // What it has taken stays counted, and it takes no more meanwhile.
    is_over(asks.slot);
    line().comes(asks.slot, asks.tenant);
    let _in_line = InLine(asks.slot);
    counts::waits_to_stop();
    let mut now = Instant::now();
    loop {
        let is_last = left.get().is_zero();
        let has_to = has_to_go_on();
        if !has_to && goes_on(asks, now, room, is_last) {
            return;
        }
        if has_to || is_last {
            return goes_on_anyway(asks);
        }
        thread::sleep(Duration::from_millis(1));
        let before = now;
        now = Instant::now();
        left.set(left.get().saturating_sub(now - before));
    }
}

pub(crate) fn has_the_turn(slot: usize) -> bool {
    whose_turn() == Some(slot)
}

/// The program in this slot had `had` bytes of what the shares leave, and has `has` now. What it gives back it can need again. Call this under the
/// lock of [`heap`](crate::heap), so that nobody sees the one without the other.
pub(crate) fn has_of_the_rest(slot: usize, had: usize, has: usize) {
    if is_going(slot) {
        let needs = NEEDS[slot].load(Ordering::Relaxed);
        NEEDS[slot].store((needs + had).saturating_sub(has), Ordering::Relaxed);
    }
}

/// Whether anybody has the turn.
pub(crate) fn is_taken() -> bool {
    whose_turn().is_some()
}

/// The program in this slot has taken something, so it is on its way.
pub(crate) fn has_taken(slot: usize, now: Instant) {
    if is_going(slot) {
        GOING[slot].store(after_began(now), Ordering::Relaxed);
    }
}

/// V8 has collected its garbage. What it did that for comes next, so it keeps its turn for that, however long all of it took.
pub(crate) fn has_collected(slot: usize, now: Instant) {
    if is_going(slot) {
        GOING[slot].store(after_began(now) - 1, Ordering::Relaxed);
    }
}

/// V8 begins to collect the garbage of the program in this slot, which can take seconds if the heap is large. It counts as on its way until
/// [`has_collected`] is called after that.
pub(crate) fn is_collecting(slot: usize) {
    if is_going(slot) {
        GOING[slot].store(NOT_YET, Ordering::Relaxed);
    }
}

/// The program in this slot is through, and its turn is over if it has it.
pub(crate) fn is_over(slot: usize) {
    if is_going(slot) {
        GOING[slot].store(0, Ordering::Relaxed);
        // If that fails it is the turn of another one by now.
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

    /// Until [`is_over`], however long this test takes.
    pub(crate) fn has_the_turn_for_long(slot: usize) {
        let mut line = line();
        NEEDS[slot].store(crate::heap::TO_STOP_ALONE, Ordering::Relaxed);
        line.turn_began = after_began(Instant::now());
        GOING[slot].store(NOT_YET, Ordering::Relaxed);
        TURN.store(slot + 1, Ordering::Relaxed);
    }

    /// Since long ago.
    pub(crate) fn has_had_the_turn_for_too_long(slot: usize) {
        LazyLock::force(&BEGAN);
        let mut line = line();
        line.turn_began = 2;
        GOING[slot].store(2, Ordering::Relaxed);
        TURN.store(slot + 1, Ordering::Relaxed);
    }

    /// The shares leave nothing.
    fn beside(
        is_beside: impl Fn() -> bool,
    ) -> Room<impl Fn(&dyn Fn() -> usize) -> usize, impl Fn() -> bool> {
        let rest = |_: &dyn Fn() -> usize| 0;
        Room { rest, is_beside }
    }

    /// So much beside what those that go on need.
    fn leaves(rest: usize) -> Room<impl Fn(&dyn Fn() -> usize) -> usize, impl Fn() -> bool> {
        let rest = move |others: &dyn Fn() -> usize| rest.saturating_sub(others());
        let is_beside = || true;
        Room { rest, is_beside }
    }

    fn asks(slot: usize, tenant: u32) -> Asks {
        Asks {
            slot,
            tenant,
            needs: 1,
        }
    }

    /// Where there is room.
    pub(crate) fn takes(slot: usize, tenant: u32, now: Instant) -> bool {
        goes_on(asks(slot, tenant), now, &beside(|| true), false)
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
        has_collected(0, after(100));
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
        let is_no_room = beside(|| false);
        assert!(!goes_on(asks(1, 2), Instant::now(), &is_no_room, false));
        let left = Cell::new(Duration::from_secs(20));
        let looks = Cell::new(0);
        let is_room = || {
            looks.set(looks.get() + 1);
            looks.get() == 3
        };
        wait(asks(1, 2), &left, &beside(is_room), || false);
        assert!(has_the_turn(1));

        has_had_the_turn_for_too_long(0);
        left.set(Duration::from_millis(5));
        wait(asks(1, 2), &left, &is_no_room, || false);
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

    /// What is left is enough for it, and not for the first in the line. One after the other would keep that one waiting.
    #[test]
    fn whoever_needs_less_does_not_go_before_the_first_in_the_line() {
        if !is_alone("to_stop::tests::whoever_needs_less_does_not_go_before_the_first_in_the_line")
        {
            return;
        }
        let now = *BEGAN;
        let left = leaves(3);
        let much = Asks {
            needs: 9,
            ..asks(9, 2)
        };
        assert!(goes_on(asks(0, 1), now, &left, false));
        line().comes(9, 2);
        line().comes(1, 1);
        assert!(!goes_on(much, now, &left, false));
        assert!(!goes_on(asks(1, 1), now, &left, false));
        is_over(0);
        assert!(!goes_on(asks(1, 1), now, &left, false));
        assert!(goes_on(much, now, &left, false));
    }

    /// V8 comes to its limit for one array after the other. Who waits for the turn waits for this one.
    #[test]
    fn whoever_has_the_turn_does_not_stand_in_line_for_it() {
        if !is_alone("to_stop::tests::whoever_has_the_turn_does_not_stand_in_line_for_it") {
            return;
        }
        let now = *BEGAN;
        assert!(takes(0, 1, now));
        line().comes(1, 2);
        assert!(takes(0, 1, now) && has_the_turn(0));
        // Nor does one that goes on beside it, as long as there is enough.
        let enough = leaves(9);
        goes_on_anyway(asks(2, 3));
        assert!(goes_on(asks(2, 3), Instant::now(), &enough, false));
    }

    /// If what is left is no longer enough for it, it takes nothing while it waits, and nobody waits for it.
    #[test]
    fn whoever_waits_is_not_counted_among_those_that_go_on() {
        if !is_alone("to_stop::tests::whoever_waits_is_not_counted_among_those_that_go_on") {
            return;
        }
        has_the_turn_for_long(0);
        goes_on_anyway(asks(1, 2));
        let left = Cell::new(Duration::from_secs(20));
        wait(asks(1, 2), &left, &beside(|| true), || {
            assert!(!is_going(1));
            true
        });
        assert!(is_going(1), "it goes on as it is");
    }

    /// Its garbage does not count, but what it does beside that has an end, whoever is the first to come after that.
    #[test]
    fn nobody_has_a_turn_for_longer_than_others_can_wait() {
        if !is_alone("to_stop::tests::nobody_has_a_turn_for_longer_than_others_can_wait") {
            return;
        }
        let end = *BEGAN + LONGEST_WAIT;
        let just_before = end - Duration::from_millis(1);
        assert!(takes(0, 1, *BEGAN));
        has_taken(0, just_before);
        let is_last = |now| goes_on(asks(1, 2), now, &beside(|| false), true);
        assert!(!takes(1, 2, just_before) && !is_last(just_before));
        is_collecting(0);
        assert!(!takes(1, 2, end) && !is_last(end));
        has_collected(0, end);
        assert!(!takes(1, 2, end) && !is_last(end), "it takes something now");
        has_taken(0, end);
        assert!(!goes_on(asks(1, 2), end, &beside(|| false), false));
        assert!(takes(1, 2, end) && has_the_turn(1));
    }

    /// The new one would take first what the other one counts on.
    #[test]
    fn nobody_takes_over_a_turn_beside_one_that_counts_on_what_is_left() {
        if !is_alone(
            "to_stop::tests::nobody_takes_over_a_turn_beside_one_that_counts_on_what_is_left",
        ) {
            return;
        }
        let after = |part: u32| *BEGAN + LONGEST_TURN / 4 * part;
        let left = leaves(2);
        assert!(goes_on(asks(0, 1), after(0), &left, false));
        assert!(goes_on(asks(1, 2), after(2), &left, false) && !has_the_turn(1));
        let much = Asks {
            needs: 2,
            ..asks(2, 3)
        };
        assert!(!goes_on(much, after(4), &left, false));
        assert!(goes_on(much, after(6), &left, false) && has_the_turn(2));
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
        wait(asks(1, 1), &left, &beside(|| true), looks_once_more);
        assert!(!has_the_turn(1) && left.get().is_zero());
        assert!(line().first().is_none());
        // The next one does not wait any more.
        looks.set(0);
        wait(asks(1, 1), &left, &beside(|| true), looks_once_more);
        assert_eq!(looks.get(), 1);

        // Once it has to go on it does so at once, and takes no turn then.
        left.set(Duration::from_secs(20));
        wait(asks(1, 1), &left, &beside(|| true), || {
            is_over(0);
            true
        });
        assert!(!has_the_turn(1) && line().first().is_none());
        assert!(!left.get().is_zero());
    }

    /// Its thread does not come back to leave the line.
    #[test]
    fn a_thread_that_is_lost_while_it_waits_is_in_nobodys_way() {
        if !is_alone("to_stop::tests::a_thread_that_is_lost_while_it_waits_is_in_nobodys_way") {
            return;
        }
        let now = Instant::now();
        assert!(takes(0, 1, now));
        line().comes(1, 2);
        is_lost(1);
        is_over(0);
        assert!(takes(2, 3, now));
    }

    /// Whoever goes on because there was enough can still take it. The one that has the turn next would take it first.
    #[test]
    fn a_turn_does_not_begin_beside_one_that_counts_on_what_is_left() {
        if !is_alone("to_stop::tests::a_turn_does_not_begin_beside_one_that_counts_on_what_is_left")
        {
            return;
        }
        let now = *BEGAN;
        assert!(goes_on(asks(0, 1), now, &leaves(2), false));
        assert!(goes_on(asks(1, 2), now, &leaves(2), false) && !has_the_turn(1));
        assert!(!goes_on(asks(2, 3), now, &leaves(2), false));
        has_of_the_rest(0, 0, 1);
        assert!(!goes_on(asks(2, 3), now, &leaves(1), false));
        assert!(goes_on(asks(2, 3), now, &leaves(2), false));
        is_over(2);
        is_over(0);
        assert!(!goes_on(asks(2, 3), now, &leaves(1), false));
        assert!(goes_on(asks(2, 3), now + LONGEST_TURN, &leaves(1), false));
        assert!(has_the_turn(2), "the other one is not on its way");
        is_over(1);
        is_over(2);
        goes_on_anyway(asks(1, 2));
        assert!(!takes(2, 3, Instant::now()));
        assert!(goes_on(asks(2, 3), Instant::now(), &leaves(0), true));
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
