//! From samples to a statement about a difference.

/// One side against the baseline, over all launches.
#[derive(Debug, PartialEq)]
pub struct Comparison {
    /// The side less the baseline: the median over the launches, in nanoseconds.
    pub overhead: f64,
    /// The side divided by the baseline: the median over the launches.
    pub ratio: f64,
    /// How far the launch furthest from `overhead` is away from it.
    pub spread: f64,
    /// The largest difference any launch saw, whatever its sign.
    pub furthest: f64,
}

impl Comparison {
    /// Both slices hold one value per launch, in the same order.
    pub fn new(baseline: &[f64], side: &[f64]) -> Self {
        assert_eq!(
            baseline.len(),
            side.len(),
            "every launch measures all sides"
        );
        let pairs = || baseline.iter().zip(side);
        let differences: Vec<f64> = pairs().map(|(base, side)| side - base).collect();
        let ratios: Vec<f64> = pairs().map(|(base, side)| side / base).collect();
        let overhead = median(&differences);
        let largest = |from: f64| {
            let distances = differences.iter().map(|one| (one - from).abs());
            distances.fold(0.0, f64::max)
        };
        Self {
            overhead,
            ratio: median(&ratios),
            spread: largest(overhead),
            furthest: largest(0.0),
        }
    }

    /// Whether there is a difference to speak of. If so, every single launch saw it with the
    /// same sign.
    pub fn is_larger_than_spread(&self) -> bool {
        self.overhead.abs() > self.spread
    }
}

pub fn median(values: &[f64]) -> f64 {
    assert!(!values.is_empty(), "there is no median of nothing");
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let middle = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) {
        (sorted[middle - 1] + sorted[middle]) / 2.0
    } else {
        sorted[middle]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_median_does_not_follow_an_outlier() {
        assert_eq!(median(&[3.0, 1.0, 900.0]), 3.0);
        assert_eq!(median(&[4.0, 1.0, 2.0, 900.0]), 3.0);
    }

    #[test]
    fn a_difference_all_launches_agree_on_is_larger_than_the_spread() {
        let found = Comparison::new(&[100.0, 110.0, 90.0], &[150.0, 162.0, 139.0]);
        assert_eq!(found.overhead, 50.0);
        assert_eq!(found.spread, 2.0);
        assert_eq!(found.ratio, 1.5);
        assert!(found.is_larger_than_spread());
    }

    #[test]
    fn one_launch_that_disagrees_is_enough_for_no_difference() {
        let found = Comparison::new(&[100.0; 5], &[110.0, 111.0, 109.0, 110.0, 99.0]);
        assert_eq!(found.overhead, 10.0);
        assert!(!found.is_larger_than_spread());
    }

    #[test]
    fn equal_sides_have_no_difference() {
        assert!(!Comparison::new(&[5.0; 3], &[5.0; 3]).is_larger_than_spread());
    }
}
