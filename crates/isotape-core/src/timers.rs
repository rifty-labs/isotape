//! The timers of one run, in the order they are due.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

/// What a timer calls.
#[derive(Clone)]
pub(crate) struct Callback {
    pub(crate) function: v8::Global<v8::Function>,
    /// A list on the program's heap that it cannot reach.
    pub(crate) arguments: Option<v8::Global<v8::Array>>,
}

/// `T` is what to call: a [`Callback`] in a run, a plain value in the tests.
pub(crate) struct Timers<T> {
    max: usize,
    last: u64,
    due: BTreeMap<Key, Timer<T>>,
    keys: HashMap<u32, Key>,
    last_id: u32,
}

/// Timers due at the same moment fire in the order they were started or repeated.
type Key = (Instant, u64);

struct Timer<T> {
    id: u32,
    callback: T,
    every: Option<Duration>,
}

/// The program already has as many timers as its limit allows.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TooManyTimers;

impl<T: Clone> Timers<T> {
    pub(crate) fn new(max: usize) -> Self {
        Self {
            max,
            last: 0,
            due: BTreeMap::new(),
            keys: HashMap::new(),
            last_id: 0,
        }
    }

    /// The next timers get ids above `id`.
    pub(crate) fn count_from(&mut self, id: u32) {
        self.last_id = id;
    }

    pub(crate) fn start(
        &mut self,
        due: Instant,
        every: Option<Duration>,
        callback: T,
    ) -> Result<u32, TooManyTimers> {
        if self.keys.len() >= self.max {
            return Err(TooManyTimers);
        }
        // Ids wrap after 2^32 starts; one that is still in use is skipped.
        loop {
            self.last_id = self.last_id.wrapping_add(1);
            if self.last_id != 0 && !self.keys.contains_key(&self.last_id) {
                break;
            }
        }
        let id = self.last_id;
        self.insert(
            due,
            Timer {
                id,
                callback,
                every,
            },
        );
        Ok(id)
    }

    pub(crate) fn clear(&mut self, id: u32) {
        if let Some(key) = self.keys.remove(&id) {
            self.due.remove(&key);
        }
    }

    /// How many are waiting.
    pub(crate) fn len(&self) -> usize {
        self.keys.len()
    }

    pub(crate) fn next_due(&self) -> Option<Instant> {
        self.due.keys().next().map(|(due, _)| *due)
    }

    /// The callback of the earliest timer due at `now`. A repeating timer is set again first,
    /// so its callback can clear it; `due` says when it comes again.
    pub(crate) fn take_due(
        &mut self,
        now: Instant,
        due: impl FnOnce(Duration) -> Instant,
    ) -> Option<T> {
        let entry = self.due.first_entry()?;
        if entry.key().0 > now {
            return None;
        }
        let timer = entry.remove();
        self.keys.remove(&timer.id);
        let callback = timer.callback.clone();
        if let Some(every) = timer.every {
            self.insert(due(every), timer);
        }
        Some(callback)
    }

    fn insert(&mut self, due: Instant, timer: Timer<T>) {
        self.last += 1;
        let key = (due, self.last);
        self.keys.insert(timer.id, key);
        self.due.insert(key, timer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn fires_by_due_time_then_by_start_order() {
        let now = Instant::now();
        let mut timers = Timers::new(10);
        timers.start(now + 2 * MS, None, "late").unwrap();
        timers.start(now + MS, None, "first").unwrap();
        timers.start(now + MS, None, "second").unwrap();

        assert_eq!(timers.take_due(now, |every| now + every), None);
        let later = now + 5 * MS;
        assert_eq!(timers.take_due(later, |every| later + every), Some("first"));
        assert_eq!(
            timers.take_due(later, |every| later + every),
            Some("second")
        );
        assert_eq!(timers.take_due(later, |every| later + every), Some("late"));
        assert_eq!(timers.next_due(), None);
    }

    #[test]
    fn a_repeating_timer_can_be_cleared_from_its_callback() {
        let now = Instant::now();
        let mut timers = Timers::new(10);
        let id = timers.start(now, Some(Duration::ZERO), ()).unwrap();
        for _ in 0..3 {
            assert_eq!(timers.take_due(now, |every| now + every), Some(()));
            assert_eq!(timers.next_due(), Some(now));
        }
        timers.clear(id);
        assert_eq!(timers.next_due(), None);
    }

    #[test]
    fn cleared_timers_do_not_count() {
        let now = Instant::now();
        let mut timers = Timers::new(1);
        for _ in 0..100 {
            let id = timers.start(now + MS, None, ()).unwrap();
            assert_eq!(timers.start(now + MS, None, ()), Err(TooManyTimers));
            timers.clear(id);
        }
        assert!(timers.due.is_empty() && timers.keys.is_empty());
    }
}
