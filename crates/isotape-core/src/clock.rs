//! What a program can learn about the time.
//!
//! In a process that several tenants share, a fine clock helps one to spy on another by how long
//! things take. There every clock goes in steps of [`STEP`], and a timer comes on such a step too:
//! otherwise which of two timers comes first would tell how far apart they were started. `Date`
//! needs nothing, its steps are longer.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const STEP: Duration = Duration::from_micros(100);

pub(crate) struct Clock {
    /// When the program started, on both clocks of the system.
    start: Instant,
    since_1970: Duration,
    coarse: bool,
}

impl Clock {
    pub(crate) fn new(start: Instant, coarse: bool) -> Self {
        Self {
            start,
            // Of the same moment as `start`. Otherwise our steps begin elsewhere than those of
            // `Temporal`, and two clocks with steps apart make a finer one.
            since_1970: since_1970().saturating_sub(start.elapsed()),
            coarse,
        }
    }

    /// Milliseconds since the program started. Never goes back.
    pub(crate) fn now(&self) -> f64 {
        let time = self.since_1970 + self.start.elapsed();
        if self.coarse {
            // Steps of the time since 1970, not since the start: where a step begins would tell
            // the start finely, together with a clock that steps elsewhere.
            as_ms(steps(time) - steps(self.since_1970))
        } else {
            (time - self.since_1970).as_secs_f64() * 1000.0
        }
    }

    /// When the program started, in milliseconds since 1970.
    pub(crate) fn origin(&self) -> f64 {
        if self.coarse {
            as_ms(steps(self.since_1970))
        } else {
            self.since_1970.as_secs_f64() * 1000.0
        }
    }

    /// When a timer that is started at `now` has to come. Never before `delay` is over.
    pub(crate) fn due(&self, now: Instant, delay: Duration) -> Instant {
        if !self.coarse {
            return now + delay;
        }
        let begun = steps(self.since_1970 + (now - self.start));
        let due = if delay.is_zero() {
            begun
        } else {
            // `now` may be anywhere in its step.
            begun + steps(delay + STEP - Duration::from_nanos(1)) + 1
        };
        self.start + time_of(due).saturating_sub(self.since_1970)
    }
}

/// For `Temporal`, which V8 gives nanoseconds otherwise.
pub(crate) extern "C" fn coarse_nanoseconds(_: v8::Local<v8::Context>) -> i64 {
    // Until the year 2262.
    time_of(steps(since_1970())).as_nanos() as i64
}

/// Whole steps in `time`.
fn steps(time: Duration) -> u64 {
    (time.as_nanos() / STEP.as_nanos()) as u64
}

fn time_of(steps: u64) -> Duration {
    Duration::from_micros(steps * STEP.as_micros() as u64)
}

/// The number nearest to so many steps, such as 0.3.
fn as_ms(count: u64) -> f64 {
    count as f64 / 10.0
}

fn since_1970() -> Duration {
    // A clock before 1970 is set wrong; the program gets the least there is.
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(since_1970: Duration, coarse: bool) -> Clock {
        Clock {
            start: Instant::now(),
            since_1970,
            coarse,
        }
    }

    #[test]
    fn a_coarse_clock_shows_whole_steps_only() {
        let clock = at(Duration::from_nanos(1_700_000_000_123_456_789), true);
        assert_eq!(clock.origin(), 1_700_000_000_123.4);
        for _ in 0..1000 {
            let now = clock.now();
            assert_eq!((now * 10.0).round() / 10.0, now);
        }
    }

    #[test]
    fn both_clocks_of_the_system_count_from_the_same_start() {
        let hour = Duration::from_secs(3600);
        let clock = Clock::new(Instant::now() - hour, false);
        let ago = since_1970() - clock.since_1970;
        assert!(ago >= hour && ago < hour + hour / 2, "{ago:?}");
    }

    /// Two moments in one step must not be told apart by the order of their timers.
    #[test]
    fn a_coarse_timer_does_not_tell_when_in_a_step_it_was_started() {
        let us = Duration::from_micros;
        let clock = at(us(1_000_000), true);
        for delay in [us(0), us(1), us(50), us(100), us(101), us(4000)] {
            let first = clock.due(clock.start + us(200), delay);
            let last = clock.due(clock.start + us(299), delay);
            assert_eq!(first, last, "{delay:?}");
            assert!(delay.is_zero() || last >= clock.start + us(299) + delay);
        }
        let shorter = clock.due(clock.start + us(299), us(1));
        assert_eq!(shorter, clock.due(clock.start + us(200), us(100)));
    }

    #[test]
    fn a_fine_timer_comes_after_exactly_its_delay() {
        let clock = at(Duration::from_secs(1), false);
        let delay = Duration::from_nanos(1234);
        assert_eq!(clock.due(clock.start, delay), clock.start + delay);
    }
}
