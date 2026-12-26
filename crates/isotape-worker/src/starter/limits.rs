//! How much memory the workers may have, worked out from what the groups say. Only numbers go in and come out here.
//!
//! A worker that a program has taken over may take and give back tens of MiB while the numbers are read, one after the other, so that
//! they do not fit together. So nothing here gets larger by what a worker does to its own numbers: what one may have is counted from
//! what the *others* have, and what all may have from what the *rest* has, which is the service and all else beside the workers.

use std::collections::VecDeque;

const MIB: u64 = 1 << 20;
/// Less than one part of so many is left: then no worker may have more than half of all. As without groups.
const SHORT_PART: u64 = super::SHORT_PART;
/// If what the workers have differs by so many bytes before and after the rest was read, it is not clear what the rest has. Half of the
/// smallest [`margin`]. And so much they may have in any case, together.
pub const STILL: u64 = 8 * MIB;
/// So many readings have to agree before it is believed that the rest of the group has more or less than it had.
pub const TO_BE_SURE: usize = 8;

/// What the service can take between two looks without meeting its limit before the workers meet theirs.
fn margin(size: u64) -> u64 {
    (size / 32).clamp(16 * MIB, 256 * MIB)
}

/// The machine, or a group with a limit that the workers and the service lie in. Only one within which nothing can move to a disk: else the
/// kernel makes room there, and little that is left says nothing.
pub struct Level {
    pub size: u64,
    /// What all in it have.
    pub used: u64,
}

/// What was read at one look.
pub struct Reading {
    /// The workers of all starters.
    pub have: u64,
    /// The group of the service.
    pub service: u64,
    /// From the outside in, the same ones each time.
    pub levels: Vec<Level>,
    /// What names of open files take, which `service` and `used` do not count.
    pub open: u64,
    /// Whether the workers had about the same before and after the rest was read.
    pub is_steady: bool,
}

/// What each level has beside the workers and the group of the service, as far as it is known.
#[derive(Default)]
pub struct Rest(Vec<Known>);

#[derive(Default)]
struct Known {
    bytes: u64,
    /// The workers had about the same before and after it was read. Else the next reading counts instead.
    is_sure: bool,
    /// If a reading differs by more from what is believed, it is read again at once: a quarter of what is kept for the service there.
    in_doubt: u64,
    /// The last readings.
    last: VecDeque<u64>,
}

impl Rest {
    /// The sizes, each with what is left there for all workers together.
    pub fn see(&mut self, reading: &Reading) -> Vec<(u64, u64)> {
        if self.0.len() != reading.levels.len() {
            self.0.clear();
            self.0.resize_with(reading.levels.len(), Known::default);
        }
        let known = self.0.iter_mut().zip(&reading.levels);
        known
            .map(|(known, level)| {
                let others = reading.have + reading.service;
                let bytes = level.used.saturating_sub(others);
                known.in_doubt = margin(level.size) / 4;
                if !known.is_sure {
                    known.bytes = bytes;
                    known.is_sure = reading.is_steady;
                } else if reading.is_steady {
                    known.add(bytes);
                }
                let taken = reading.service + reading.open + known.bytes;
                (level.size, level.size.saturating_sub(taken))
            })
            .collect()
    }

    /// The last reading says something else than what is believed. If the service gives back what it had before the workers and takes as
    /// much again, that would count twice until enough readings agree.
    pub fn is_in_doubt(&self) -> bool {
        let differs = |known: &Known| {
            let last = known.last.back();
            last.is_some_and(|last| last.abs_diff(known.bytes) > known.in_doubt)
        };
        self.0.iter().any(differs)
    }
}

impl Known {
    fn add(&mut self, bytes: u64) {
        // A single reading can be wrong by all that a worker took or gave back just then, though it looks steady. That it is so all the
        // time, and always in the same direction, no worker can bring about.
        self.last.push_back(bytes);
        if self.last.len() > TO_BE_SURE {
            self.last.pop_front();
        }
        if self.last.len() == TO_BE_SURE
            && let (Some(least), Some(most)) = (self.last.iter().min(), self.last.iter().max())
        {
            self.bytes = self.bytes.clamp(*least, *most);
        }
    }
}

/// What the workers may have. `u64::MAX` is no limit.
pub struct Limits {
    /// All together: what is left for them but for a small part, so that they meet their own limit before the service meets that of the
    /// machine or container.
    pub for_all: u64,
    /// Half of all there is.
    pub most: u64,
    /// The workers have some of what is kept for the service.
    pub is_too_much: bool,
    /// One may have more than half of all as long as an eighth of all stays free: so much, together with what the others have.
    with_an_eighth: u64,
    /// But never so much that all together would be at their limit: one that takes all it can meets its own limit first, and costs no
    /// other. Else the kernel would look for the largest process in the group of all, and it does not find memory that no number of a
    /// process shows.
    before_all: u64,
    /// What one may have and still count as one that has little.
    pub little: u64,
}

impl Limits {
    /// `all`: from [`Rest::see`]. `size`: the smallest of all, also of those that do not count.
    pub fn new(all: &[(u64, u64)], size: u64, have: u64) -> Self {
        let little = all.iter().map(|(size, _)| margin(*size)).min();
        let little = little.unwrap_or(margin(size));
        let smallest = |of: &dyn Fn(u64, u64) -> u64| {
            let each = all.iter().map(|(size, left)| of(*size, *left));
            each.min().unwrap_or(u64::MAX)
        };
        let for_all = smallest(&|size, left| left.saturating_sub(margin(size)));
        Self {
            for_all,
            most: size / 2,
            is_too_much: for_all < have,
            with_an_eighth: smallest(&|size, left| left.saturating_sub(size / SHORT_PART)),
            before_all: smallest(&|size, left| left.saturating_sub(2 * margin(size))),
            little,
        }
    }

    /// Whether there is so much more for all that it does not matter what of what they have is files. On each level: the smallest margin and
    /// the least that is left may be those of two.
    pub fn is_room(&self, have: u64) -> bool {
        have + self.little < self.before_all
    }

    /// One that has so much, while the others have `others`. Never less than it has: one that takes nothing more goes on.
    pub fn for_one(&self, has: u64, others: u64) -> u64 {
        if self.for_all == u64::MAX {
            return u64::MAX;
        }
        let limit = self.most.max(self.with_an_eighth.saturating_sub(others));
        // What an honest one has goes down and up again all the time. So near the limit of all each may still take half of what is left
        // until there.
        let half_way = has + self.for_all.saturating_sub(has + others) / 2;
        let limit = limit.min(self.before_all.saturating_sub(others).max(half_way));
        // What is left is never quite the same, and each new limit is a call.
        let step = if has <= self.little {
            self.little / 16
        } else {
            1
        };
        has.max(limit - limit % step.max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A group of 500 MiB, in which 40 were there before the workers.
    fn reading(service: u64, workers: u64, used: u64, is_steady: bool) -> Reading {
        Reading {
            have: workers * MIB,
            service: service * MIB,
            levels: vec![Level {
                size: 500 * MIB,
                used: used * MIB,
            }],
            open: 0,
            is_steady,
        }
    }

    fn left(rest: &mut Rest, reading: &Reading) -> u64 {
        rest.see(reading)[0].1 / MIB
    }

    /// A program can take memory and give it back just as the starter reads. Neither may it get more for that, nor its neighbours less.
    #[test]
    fn who_takes_and_gives_back_all_the_time_changes_no_limit() {
        let mut rest = Rest::default();
        assert_eq!(left(&mut rest, &reading(60, 0, 100, true)), 400);
        for _ in 0..3 {
            // The workers had 150 before and after, and 50 when the group was read. And the other way round.
            assert_eq!(left(&mut rest, &reading(60, 150, 150, true)), 400);
            assert_eq!(left(&mut rest, &reading(60, 50, 250, true)), 400);
            // It was seen that they changed.
            assert_eq!(left(&mut rest, &reading(60, 200, 150, false)), 400);
        }
        // What the service takes counts at once, whatever they do.
        assert_eq!(left(&mut rest, &reading(90, 200, 150, false)), 370);
        assert_eq!(left(&mut rest, &reading(90, 200, 150, true)), 370);
    }

    /// A reading that says something else is not believed, but it is a reason to read again.
    #[test]
    fn what_differs_from_before_is_in_doubt_until_it_is_believed() {
        let mut rest = Rest::default();
        left(&mut rest, &reading(60, 0, 100, true));
        assert!(!rest.is_in_doubt());
        // The service had 30 of the 40 that were there before, and has them in its own group now.
        for _ in 1..TO_BE_SURE {
            assert_eq!(left(&mut rest, &reading(90, 0, 100, true)), 370);
            assert!(rest.is_in_doubt());
        }
        assert_eq!(left(&mut rest, &reading(90, 0, 100, true)), 400);
        assert!(!rest.is_in_doubt());
        left(&mut rest, &reading(90, 0, 104, true));
        assert!(!rest.is_in_doubt(), "it is hardly another one");
    }

    /// Such as when a second starter comes while a worker takes and gives back memory all the time.
    #[test]
    fn a_first_reading_that_is_not_steady_counts_until_the_next_one() {
        let mut rest = Rest::default();
        assert_eq!(left(&mut rest, &reading(60, 200, 150, false)), 440);
        assert_eq!(left(&mut rest, &reading(60, 200, 300, true)), 400);
        assert_eq!(left(&mut rest, &reading(60, 200, 150, false)), 400);
    }

    #[test]
    fn what_was_there_before_can_go_and_come() {
        let mut rest = Rest::default();
        assert_eq!(left(&mut rest, &reading(60, 0, 100, true)), 400);
        for _ in 1..TO_BE_SURE {
            assert_eq!(left(&mut rest, &reading(60, 20, 90, true)), 400);
        }
        assert_eq!(left(&mut rest, &reading(60, 20, 90, true)), 430);
        for _ in 1..TO_BE_SURE {
            assert_eq!(left(&mut rest, &reading(60, 20, 95, true)), 430);
        }
        assert_eq!(left(&mut rest, &reading(60, 20, 95, true)), 425);
    }

    /// Else the kernel looks for the largest among all, and may take a neighbour.
    #[test]
    fn one_that_takes_all_it_can_meets_its_own_limit_first() {
        let mut cases = 0;
        for size in [400, 1000, 6000, 64_000].map(|mib| mib * MIB) {
            let part = |parts: u64| size / 40 * parts;
            for service in 0..=40 {
                for others in 0..=40 - service {
                    for has in 0..=40 - service - others {
                        let (has, others) = (part(has), part(others));
                        let limits =
                            Limits::new(&[(size, size - part(service))], size, has + others);
                        let limit = limits.for_one(has, others);
                        assert!(limit >= has);
                        assert!(limits.is_too_much || limits.for_all >= has + others);
                        assert!(limits.for_all == 0 || limits.for_all + part(service) < size);
                        // Where nothing more can be given it has as much as before.
                        assert!(limit == has || limit + others < limits.for_all);
                        cases += usize::from(limit > has);
                    }
                }
            }
        }
        assert!(cases > 10_000);
    }

    /// What it has itself is not read at the same moment as the rest.
    #[test]
    fn one_gets_no_more_for_what_it_has_itself() {
        let limits = Limits::new(&[(500 * MIB, 420 * MIB)], 500 * MIB, 300 * MIB);
        let others = 200 * MIB;
        let limit = |has: u64| limits.for_one(has * MIB, others) / MIB;
        assert_eq!([limit(0), limit(50), limit(100), limit(150)], [188; 4]);
        assert_eq!(
            limit(195),
            199,
            "it may keep it, and half of what is left for all"
        );
    }

    /// An honest worker gives memory back and takes it again.
    #[test]
    fn near_the_limit_of_all_each_may_take_half_of_what_is_left() {
        // For all it is 384.
        let limits = Limits::new(&[(500 * MIB, 400 * MIB)], 500 * MIB, 370 * MIB);
        assert_eq!(limits.for_one(170 * MIB, 200 * MIB), 177 * MIB);
        assert_eq!(limits.for_one(184 * MIB, 200 * MIB), 184 * MIB);
        // More than half of all it gets only as long as an eighth stays free.
        assert_eq!(limits.for_one(300 * MIB, 70 * MIB), 300 * MIB);
    }

    /// The container has the smaller margin, and the machine hardly anything left.
    #[test]
    fn there_is_no_room_where_one_level_has_none() {
        let machine = (64 * 1024 * MIB, 500 * MIB);
        let container = (500 * MIB, 450 * MIB);
        let is_room = |all: &[_]| Limits::new(all, 500 * MIB, 200 * MIB).is_room(200 * MIB);
        assert!(is_room(&[container]));
        assert!(!is_room(&[machine, container]));
    }

    /// Half of the smallest is still what one may have while memory is short, as without groups.
    #[test]
    fn where_no_level_counts_there_is_no_limit() {
        let limits = Limits::new(&[], 500 * MIB, 700 * MIB);
        assert!(!limits.is_too_much && limits.is_room(700 * MIB));
        assert_eq!(
            [limits.for_all, limits.for_one(400 * MIB, 300 * MIB)],
            [u64::MAX; 2]
        );
        assert_eq!(limits.most, 250 * MIB);
    }
}
