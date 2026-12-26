//! The places that programs have in V8's table of WebAssembly functions.
//!
//! V8 has one such table for the whole process, with a place for each function that a module defines and for each kind of function
//! that an instance imports. It cannot grow, and when it is full V8 ends the process. So nobody may get there:
//!
//! - Each place is counted here before V8 takes it, so that no program has too many and each finds some. A module that is gone gives its
//!   places back, but V8 does not say when. So a program has what it took until its end.
//! - V8 can have more of the table open than programs have places. How much it has open is read from V8, see [`open`]. When that is
//!   too much, nobody gets any more.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use crate::malloc;
use crate::wasm::MAX_PROGRAMS;

/// The functions that all modules of one program can define together. Twice as many as the module with the most we know has, a pandoc
/// with 649,730. The next one after it has 134,405.
pub(crate) const MAX_FUNCTIONS: usize = 20 * 64 * 1024;

/// So many places each program finds, whatever the others have. That is enough for three of five of the 76 npm packages we looked at.
const OWN: usize = 16 * 1024;

/// What programs have beyond that, all together.
const SHARED: usize = 47 * 64 * 1024;
const _: () = assert!(MAX_FUNCTIONS <= OWN + SHARED);

/// `kWasmCodePointerTableReservationSize` in V8's `include/v8-internal.h`.
const TABLE_BYTES: usize = 128 << 20;
/// V8 opens the table in pieces of this size: `kSegmentSize` in its `src/sandbox/segmented-table.h`.
const SEGMENT_BYTES: usize = 64 << 10;
/// Without V8's sandbox a place has 8 bytes.
const PLACES_IN_A_SEGMENT: usize = SEGMENT_BYTES / 8;
/// V8 ends the process instead of using the last one.
const SEGMENTS: usize = TABLE_BYTES / SEGMENT_BYTES - 1;

/// So many are open when all programs have all that they can.
const OPEN_FOR_ALL: usize =
    (MAX_PROGRAMS * OWN + SHARED).div_ceil(PLACES_IN_A_SEGMENT) + MAX_PROGRAMS;

/// With more than that the process takes no new programs.
const WORN_OUT_AT: usize = OPEN_FOR_ALL + 8;

/// With more than that nobody gets any more places, not even its own.
const CLOSED_AT: usize = 1024;

/// Those who were let in just before have not taken theirs yet. That is no more than all programs can have, and there is as much room again.
const _: () = assert!(WORN_OUT_AT < CLOSED_AT && CLOSED_AT + OPEN_FOR_ALL + 256 < SEGMENTS);

/// Those of one program.
#[derive(Default)]
pub(crate) struct Places(AtomicUsize);

/// What becomes of the process when a program asks for places.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Taken {
    /// There is no room, and the program has got none.
    pub(crate) is_refused: bool,
    /// The process is to be replaced, and this tenant has the most. Only once.
    pub(crate) worn_out_by: Option<u32>,
}

impl Places {
    /// `more` places for a program of `tenant`, all or none.
    pub(crate) fn take(&self, tenant: u32, more: usize) -> Taken {
        if more == 0 {
            return Taken::default();
        }
        // Only the thread of the program takes any, and gives them back.
        let before = self.0.load(Ordering::Relaxed);
        let after = before.saturating_add(more);
        let shared = shared(after) - shared(before);
        let open = open();
        let taken = if shared > 0 || open > WORN_OUT_AT {
            with(|all| all.take(tenant, shared, open))
        } else {
            Taken::default()
        };
        if !taken.is_refused {
            self.0.store(after, Ordering::Relaxed);
        }
        taken
    }

    /// The program has come to its end, and takes no more. On its thread. V8 has its modules for a while yet. That is no matter: what V8 has
    /// open counts besides.
    pub(crate) fn give_back(&self, tenant: u32) {
        let shared = shared(self.0.swap(0, Ordering::Relaxed));
        if shared > 0 {
            with(|all| all.give_back(tenant, shared));
        }
    }
}

/// How many of a program's places are not its own.
fn shared(places: usize) -> usize {
    places.saturating_sub(OWN)
}

/// What programs have of [`SHARED`].
struct All {
    places: usize,
    by_tenant: Option<HashMap<u32, usize>>,
    is_worn_out: bool,
}

impl All {
    const NOTHING: Self = Self {
        places: 0,
        by_tenant: None,
        is_worn_out: false,
    };

    fn take(&mut self, tenant: u32, more: usize, open: usize) -> Taken {
        let by_tenant = self.by_tenant.get_or_insert_default();
        let places = self.places.saturating_add(more);
        let is_refused = places > SHARED || open > CLOSED_AT;
        let mut worn_out_by = None;
        if (is_refused || open > WORN_OUT_AT) && !self.is_worn_out {
            self.is_worn_out = true;
            // With what this one asks for. Else somebody who asks for very much could have another one named who has less.
            let asks = by_tenant.get(&tenant).copied().unwrap_or(0) + more;
            let others = by_tenant.iter().map(|(&tenant, &places)| (tenant, places));
            worn_out_by = malloc::most(others.chain([(tenant, asks)]));
        }
        if !is_refused && more > 0 {
            self.places = places;
            *by_tenant.entry(tenant).or_default() += more;
        }
        Taken {
            is_refused,
            worn_out_by,
        }
    }

    fn give_back(&mut self, tenant: u32, places: usize) {
        self.places -= places;
        let by_tenant = self.by_tenant.get_or_insert_default();
        if let Some(of_tenant) = by_tenant.get_mut(&tenant) {
            *of_tenant -= places;
            if *of_tenant == 0 {
                by_tenant.remove(&tenant);
            }
        }
    }
}

fn with<T>(act: impl FnOnce(&mut All) -> T) -> T {
    static ALL: Mutex<All> = Mutex::new(All::NOTHING);
    // Others wait for the lock, and a program must not be lost with it.
    malloc::uncounted(|| act(&mut ALL.lock().unwrap_or_else(PoisonError::into_inner)))
}

const _: () = assert!(
    crate::engine::is_v8([15, 8, 62, 113]),
    "another V8. If you did not want one, docs/v8-bump.md says under `A build has another V8` where it can come from. Else look whether what `free_bytes` reads, `TABLE_BYTES`, `SEGMENT_BYTES` and the size of a place here are still those of its sources, see docs/v8-bump.md, then change the numbers"
);

/// How many bytes of the table V8 has not opened. V8 changes it under a lock of its own.
static FREE_BYTES: OnceLock<&AtomicUsize> = OnceLock::new();

/// Whether we can read how much V8 has open. V8 has started.
pub(crate) fn is_known() -> bool {
    free_bytes().is_some_and(|free| FREE_BYTES.set(free).is_ok())
}

/// How many segments V8 has open.
fn open() -> usize {
    let free = FREE_BYTES.get().expect("`is_known` comes first");
    (TABLE_BYTES - free.load(Ordering::Relaxed).min(TABLE_BYTES)) / SEGMENT_BYTES
}

/// Where V8 keeps that number: `free_size_` of the `RegionAllocator` in the `VirtualAddressSubspace` of the table, see
/// `src/base/region-allocator.h`, `src/base/virtual-address-space.h` and `src/sandbox/segmented-table.h`.
fn free_bytes() -> Option<&'static AtomicUsize> {
    unsafe extern "C" {
        /// Declared in V8's `src/wasm/wasm-code-pointer-table.h`. Begins with the address of the first place and that of the subspace.
        #[link_name = "_ZN2v88internal4wasm34GetProcessWideWasmCodePointerTableEv"]
        fn table() -> *const [*const usize; 2];
    }
    /// The function table of C++, sizes of pages, where the space begins, its size, and what it may be used for.
    const SPACE: usize = 6;
    /// Before the allocator come the reservation and a mutex, whose size depends on the system.
    const MOST_BEFORE: usize = 16;
    // SAFETY: V8 has started, and with it the table, which it never takes down. The size of `VirtualAddressSubspace` is that of all we read
    // at least: the allocator has two sets and two functions behind these numbers, 112 bytes. All of it but the mutex is set when it is made
    // and does not change, except for the number we look for: that one is read as an atomic.
    unsafe {
        let [first, space] = *table();
        if first.is_null() || space.is_null() {
            return None;
        }
        let word = |i: usize| AtomicUsize::from_ptr(space.add(i).cast_mut());
        let read = |i: usize| word(i).load(Ordering::Relaxed);
        let (page, begin) = (read(2), read(3));
        if begin != first.addr() || read(4) != TABLE_BYTES || !page.is_power_of_two() {
            return None;
        }
        // The whole region, which is free, its number of pages, a number for chance, the one we look for, and the size of a page.
        (SPACE..SPACE + MOST_BEFORE)
            .find(|&i| {
                read(i) == begin
                    && read(i + 1) == TABLE_BYTES
                    && read(i + 2) as u32 == 0
                    && read(i + 3) == TABLE_BYTES / page
                    && read(i + 5) <= TABLE_BYTES
                    && read(i + 5) % SEGMENT_BYTES == 0
                    && read(i + 6) == page
            })
            .map(|i| word(i + 5))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::counts;
    use crate::run::tests::is_alone;

    fn refused(worn_out_by: Option<u32>) -> Taken {
        Taken {
            is_refused: true,
            worn_out_by,
        }
    }

    #[test]
    fn who_has_the_most_is_named_once() {
        let mut all = All::NOTHING;
        for (tenant, part) in [(1, 2), (2, 4), (3, 4)] {
            assert_eq!(all.take(tenant, SHARED / part, 0), Taken::default());
        }
        assert_eq!(all.take(3, 1, 0), refused(Some(1)));
        assert_eq!(all.take(2, 1, 0), refused(None));
        // What was refused does not count.
        all.give_back(2, SHARED / 4);
        assert_eq!(all.take(3, SHARED / 4, 0), Taken::default());
        assert_eq!(all.take(3, 1, 0), refused(None));
    }

    /// Also if it has got less than another one so far.
    #[test]
    fn who_asks_for_the_most_is_named() {
        let mut all = All::NOTHING;
        all.take(1, SHARED * 3 / 10, 0);
        all.take(2, SHARED * 3 / 10 - 1, 0);
        assert_eq!(all.take(2, SHARED / 2, 0), refused(Some(2)));
    }

    #[test]
    fn nothing_stays_of_programs_that_are_gone() {
        let mut all = All::NOTHING;
        for tenant in 0..100 {
            assert_eq!(all.take(tenant, SHARED - 1, 0), Taken::default());
            assert_eq!(all.take(tenant, 1, 0), Taken::default());
            all.give_back(tenant, SHARED);
        }
        assert_eq!(all.places, 0);
        assert!(all.by_tenant.unwrap().is_empty());
    }

    #[test]
    fn what_v8_has_open_counts_whoever_has_it() {
        let mut all = All::NOTHING;
        assert_eq!(all.take(1, 1, WORN_OUT_AT), Taken::default());
        // The first who comes then still gets its places, also those that are its own.
        let worn_out = Taken {
            is_refused: false,
            worn_out_by: Some(1),
        };
        assert_eq!(all.take(2, 0, WORN_OUT_AT + 1), worn_out);
        assert_eq!(all.take(2, 5, CLOSED_AT), Taken::default());
        assert_eq!(all.take(2, 0, CLOSED_AT + 1), refused(None));
        assert_eq!(all.places, 6);
    }

    #[test]
    fn a_program_has_its_own_places_whatever_others_have() {
        assert_eq!([0, OWN, OWN + 1].map(shared), [0, 0, 1]);
        assert_eq!(shared(usize::MAX), usize::MAX - OWN);
    }

    /// If V8 keeps the number elsewhere, nobody would be refused.
    #[test]
    fn we_read_what_v8_has_open() {
        if !is_alone("wasm_places::tests::we_read_what_v8_has_open") {
            return;
        }
        let isolate = &mut counts::isolate(v8::CreateParams::default());
        v8::scope!(let scope, isolate);
        let context = counts::context(scope);
        let scope = &mut v8::ContextScope::new(scope, context);
        let before = open();
        assert!(before <= 1, "{before}");
        // One type, 20,000 functions of it, and as many empty bodies: a bit more than two segments.
        let mut module = b"\0asm\x01\0\0\0\x01\x04\x01\x60\0\0".to_vec();
        let count = [0xa0, 0x9c, 0x01];
        for (id, entry) in [(3, &b"\0"[..]), (10, b"\x02\0\x0b")] {
            let bytes = 3 + 20_000 * entry.len();
            module.push(id);
            module.extend([
                bytes as u8 | 0x80,
                (bytes >> 7) as u8 | 0x80,
                (bytes >> 14) as u8,
            ]);
            module.extend(count);
            module.extend(entry.repeat(20_000));
        }
        let module = v8::WasmModuleObject::compile(scope, &module).unwrap();
        assert_eq!(open(), 3);
        drop(module);
    }
}
