//! Whom to stop when the programs of a process have too much of something together.

use std::collections::HashMap;

/// A program of the process.
#[derive(Clone, Copy)]
pub(crate) struct Holds {
    pub(crate) tenant: u32,
    /// What it is chosen by: what it has beyond its own part. A program with 0 is never chosen.
    pub(crate) counts: usize,
    /// What there is less when it is gone.
    pub(crate) gains: usize,
    /// Whether it can still be told to stop. If not it is never chosen, but what it has counts for its tenant.
    pub(crate) is_in_reach: bool,
}

impl Holds {
    pub(crate) fn out_of_reach(tenant: u32, counts: usize) -> Self {
        Self {
            tenant,
            counts,
            gains: 0,
            is_in_reach: false,
        }
    }
}

/// Whom to stop so that there is less by `too_much`, by their places in `running`, the first to go first. Fewer if there are not enough that
/// have more than their part.
///
/// It takes the tenant that has the most, all its programs together, and of those the largest. So a
/// tenant who fills the process with many programs that each stay within bounds pays for that, and
/// not a neighbour with one program that holds a little more than each of them.
pub(crate) fn largest(running: &[Holds], too_much: usize) -> Vec<usize> {
    let mut tenants: HashMap<u32, usize> = HashMap::new();
    for holds in running {
        *tenants.entry(holds.tenant).or_default() += holds.counts;
    }
    let mut rest: Vec<usize> = (0..running.len())
        .filter(|&at| running[at].is_in_reach && running[at].counts > 0)
        .collect();
    let mut chosen = Vec::new();
    let mut gained = 0;
    while gained < too_much
        && let Some(at) = (0..rest.len()).max_by_key(|&at| {
            let holds = running[rest[at]];
            (tenants[&holds.tenant], holds.counts)
        })
    {
        let next = rest.swap_remove(at);
        let holds = running[next];
        gained += holds.gains;
        *tenants.entry(holds.tenant).or_default() -= holds.counts;
        chosen.push(next);
    }
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;

    fn holds(tenant: u32, counts: usize, gains: usize) -> Holds {
        Holds {
            tenant,
            counts,
            gains,
            is_in_reach: true,
        }
    }

    #[test]
    fn a_program_that_cannot_be_stopped_counts_for_its_tenant_and_is_not_chosen() {
        let running = [holds(7, 2, 24), holds(8, 5, 27), Holds::out_of_reach(7, 4)];
        assert_eq!(largest(&running, 1000), [0, 1]);
        assert_eq!(largest(&running[..2], 1000), [1, 0]);
    }

    #[test]
    fn the_tenant_with_the_most_goes_first_and_no_more_than_have_to() {
        let running = [
            holds(8, 25, 47),
            holds(7, 10, 32),
            holds(7, 12, 34),
            holds(7, 11, 33),
        ];
        assert_eq!(largest(&running, 1), [2]);
        assert_eq!(largest(&running, 34), [2]);
        // Now the other tenant has more.
        assert_eq!(largest(&running, 35), [2, 0]);
        assert_eq!(largest(&running, 0), []);
    }

    #[test]
    fn whoever_has_no_more_than_its_part_stays() {
        let running = [holds(7, 0, 22), holds(8, 1, 23), holds(7, 0, 22)];
        assert_eq!(largest(&running, 1000), [1]);
    }
}
