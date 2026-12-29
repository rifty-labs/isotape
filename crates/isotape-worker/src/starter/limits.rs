//! The service sets one reserve for all workers. Only the limits of individual workers depend on what they use.

const MIB: u64 = 1 << 20;
/// The next worker waits here even between starts.
pub const FLOOR: u64 = 8 * MIB;

/// What the workers may have. `u64::MAX` is no limit.
pub struct Limits {
    /// The smallest visible size less the agreed reserve, with room for the waiting process.
    pub for_all: u64,
    /// Even the minimum would cut into the reserve.
    pub at_floor: bool,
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
    /// `size` includes all enclosing caps, even where other programs can use swap.
    /// No reserve applies while the workers themselves could use swap or no limit counts.
    pub fn new(size: u64, reserve_mib: Option<u32>, have: u64) -> Self {
        let available =
            reserve_mib.map_or(u64::MAX, |mib| size.saturating_sub(u64::from(mib) * MIB));
        let for_all = available.max(FLOOR);
        let little = (size / 32).clamp(16 * MIB, 256 * MIB);
        Self {
            for_all,
            at_floor: available < FLOOR,
            most: size / 2,
            is_too_much: for_all < have,
            with_an_eighth: for_all.saturating_sub(size / super::SHORT_PART),
            before_all: for_all.saturating_sub(little),
            little,
        }
    }

    /// Far enough from the limit to count a small worker's files with the rest of its memory.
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

    #[test]
    fn only_the_outer_size_and_reserve_set_the_workers_limit() {
        for have in [0, 64, 512, 700] {
            let limits = Limits::new(1024 * MIB, Some(512), have * MIB);
            assert_eq!(limits.for_all, 512 * MIB);
            assert_eq!(limits.is_too_much, have > 512);
            assert!(!limits.at_floor);
        }
        for reserve in [492, 493, 500, u32::MAX] {
            let limits = Limits::new(500 * MIB, Some(reserve), 0);
            assert_eq!(limits.for_all, 8 * MIB);
            assert_eq!(limits.at_floor, reserve > 492);
        }
    }

    /// Else the kernel looks for the largest among all, and may take a neighbour.
    #[test]
    fn one_that_takes_all_it_can_meets_its_own_limit_first() {
        let mut cases = 0;
        for size in [400, 1000, 6000, 64_000].map(|mib| mib * MIB) {
            let part = |parts: u64| size / 40 * parts;
            for service in 1..=40 {
                for others in 0..=40 - service {
                    for has in 0..=40 - service - others {
                        let (has, others) = (part(has), part(others));
                        let limits =
                            Limits::new(size, Some((part(service) / MIB) as u32), has + others);
                        let limit = limits.for_one(has, others);
                        assert!(limit >= has);
                        assert!(limits.is_too_much || limits.for_all >= has + others);
                        assert_eq!(limits.for_all, (size - part(service)).max(8 * MIB));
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
        let limits = Limits::new(500 * MIB, Some(96), 300 * MIB);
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
        let limits = Limits::new(500 * MIB, Some(116), 370 * MIB);
        assert_eq!(limits.for_one(170 * MIB, 200 * MIB), 177 * MIB);
        assert_eq!(limits.for_one(184 * MIB, 200 * MIB), 184 * MIB);
        // More than half of all it gets only as long as an eighth stays free.
        assert_eq!(limits.for_one(300 * MIB, 70 * MIB), 300 * MIB);
    }

    /// Half of the smallest is still what one may have while memory is short, as without groups.
    #[test]
    fn where_no_level_counts_there_is_no_limit() {
        let limits = Limits::new(500 * MIB, None, 700 * MIB);
        assert!(!limits.is_too_much && limits.is_room(700 * MIB));
        assert_eq!(
            [limits.for_all, limits.for_one(400 * MIB, 300 * MIB)],
            [u64::MAX; 2]
        );
        assert_eq!(limits.most, 250 * MIB);
    }
}
