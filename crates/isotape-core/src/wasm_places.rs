//! The places that programs have in V8's table of WebAssembly functions.
//!
//! V8 has one such table for the whole process, with a place for each function that a module defines and for each kind of function
//! that an instance imports. It cannot grow, and when it is full V8 ends the process. So each place is counted here before V8 takes it,
//! and there are fewer to have than V8 has.
//!
//! A module that is gone gives its places back, but not at once, and V8 does not say when. So a program has what it took until its
//! isolate is gone. That includes modules that V8 refused: with some it had begun.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use crate::malloc;
use crate::wasm::MAX_PROGRAMS;

/// `kWasmCodePointerTableReservationSize` in V8's `include/v8-internal.h`, 8 bytes for each. See `docs/v8-bump.md`.
const V8S_PLACES: usize = (128 << 20) / 8;

/// The functions that all modules of one program can define together. Twice as many as the module with the most we know has, a pandoc
/// with 649,730. The next one after it has 134,405.
pub(crate) const MAX_FUNCTIONS: usize = 20 * 64 * 1024;

/// So many places each program finds, whatever the others have. That is enough for three of five of the 76 npm packages we looked at.
const OWN: usize = 16 * 1024;

/// What programs have beyond that, all together.
const SHARED: usize = 47 * 64 * 1024;

/// V8 never comes near the end of its table with that. Whoever collects garbage takes all free places out of the table for a moment, to
/// see which memory can go. Whoever needs some meanwhile gets new ones, so for that moment it can be twice as many as programs have.
/// And as long as half of the table was never used, V8 fills gaps before it goes on to the rest. The last places it must not
/// reach, however many are free before them.
///
/// That is for one collection at a time. To come further, all programs of a full process would have to end, and others to take as many
/// places again, while a single collection goes through the table.
const _: () = assert!(2 * 2 * (MAX_PROGRAMS * OWN + SHARED) < V8S_PLACES);
const _: () = assert!(MAX_FUNCTIONS <= OWN + SHARED);

/// Those of one program.
#[derive(Default)]
pub(crate) struct Places(AtomicUsize);

/// There is no room for more.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Full {
    /// Whose programs have the most, if this is the first time.
    pub(crate) by: Option<u32>,
}

impl Places {
    /// `more` places for a program of `tenant`, or none.
    pub(crate) fn take(&self, tenant: u32, more: usize) -> Result<(), Full> {
        // Only the thread of the program takes any, and gives them back.
        let before = self.0.load(Ordering::Relaxed);
        let after = before.saturating_add(more);
        let shared = shared(after) - shared(before);
        if shared > 0 {
            with(|taken| taken.take(tenant, shared))?;
        }
        self.0.store(after, Ordering::Relaxed);
        Ok(())
    }

    /// The isolate is gone, and all its modules with it.
    pub(crate) fn give_back(&self, tenant: u32) {
        let shared = shared(self.0.swap(0, Ordering::Relaxed));
        if shared > 0 {
            with(|taken| taken.give_back(tenant, shared));
        }
    }
}

/// How many of a program's places are not its own.
fn shared(places: usize) -> usize {
    places.saturating_sub(OWN)
}

/// What programs have of [`SHARED`].
#[derive(Default)]
struct Taken {
    all: usize,
    by_tenant: Option<HashMap<u32, usize>>,
    was_full: bool,
}

impl Taken {
    const NOTHING: Self = Self {
        all: 0,
        by_tenant: None,
        was_full: false,
    };

    fn take(&mut self, tenant: u32, more: usize) -> Result<(), Full> {
        let by_tenant = self.by_tenant.get_or_insert_default();
        let all = self.all.saturating_add(more);
        if all > SHARED {
            let is_first = !std::mem::replace(&mut self.was_full, true);
            let most = || malloc::most(by_tenant.iter().map(|(&tenant, &places)| (tenant, places)));
            // Nobody has more than a program can have, so somebody else has some.
            let by = is_first.then(|| most().unwrap_or(tenant));
            return Err(Full { by });
        }
        self.all = all;
        *by_tenant.entry(tenant).or_default() += more;
        Ok(())
    }

    fn give_back(&mut self, tenant: u32, places: usize) {
        self.all -= places;
        let by_tenant = self.by_tenant.get_or_insert_default();
        if let Some(of_tenant) = by_tenant.get_mut(&tenant) {
            *of_tenant -= places;
            if *of_tenant == 0 {
                by_tenant.remove(&tenant);
            }
        }
    }
}

fn with<T>(act: impl FnOnce(&mut Taken) -> T) -> T {
    static TAKEN: Mutex<Taken> = Mutex::new(Taken::NOTHING);
    // Others wait for the lock, and a program must not be lost with it.
    malloc::uncounted(|| act(&mut TAKEN.lock().unwrap_or_else(PoisonError::into_inner)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_has_the_most_is_named_once() {
        let mut taken = Taken::default();
        taken.take(1, SHARED / 2).unwrap();
        taken.take(2, SHARED / 4).unwrap();
        taken.take(3, SHARED / 4).unwrap();
        assert_eq!(taken.take(3, 1), Err(Full { by: Some(1) }));
        assert_eq!(taken.take(2, 1), Err(Full { by: None }));
        // What was refused does not count.
        taken.give_back(2, SHARED / 4);
        taken.take(3, SHARED / 4).unwrap();
        assert_eq!(taken.take(3, 1), Err(Full { by: None }));
    }

    #[test]
    fn nothing_stays_of_programs_that_are_gone() {
        let mut taken = Taken::default();
        for tenant in 0..100 {
            taken.take(tenant, SHARED - 1).unwrap();
            taken.take(tenant, 1).unwrap();
            taken.give_back(tenant, SHARED);
        }
        assert_eq!(taken.all, 0);
        assert!(taken.by_tenant.unwrap().is_empty());
    }

    #[test]
    fn a_program_has_its_own_places_whatever_others_have() {
        assert_eq!([0, OWN, OWN + 1].map(shared), [0, 0, 1]);
        assert_eq!(shared(usize::MAX), usize::MAX - OWN);
    }
}
