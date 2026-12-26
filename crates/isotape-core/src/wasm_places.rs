//! The places that programs have in V8's table of WebAssembly functions.
//!
//! V8 has one such table for the whole process, with a place for each function that a module defines and for each kind of function
//! that an instance imports. It cannot grow, and when it is full V8 ends the process. So nobody may get there:
//!
//! - Each place is counted here before V8 takes it, so that no program has too many and each finds some. A module that is gone gives its
//!   places back, but V8 does not say when. So a program has what it took until its end.
//! - V8 can have more places open than programs have. How much of the table it has open is read from V8, see [`table`]. Past a first mark
//!   the process takes no new programs, past a second one nobody gets any more places.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use crate::malloc;
use crate::wasm::{MAX_IMPORTS, MAX_PROGRAMS};

pub(crate) use table::is_known;

/// The functions that all modules of one program can define together. Twice as many as the module with the most we know has, a pandoc
/// with 649,730. That one has 270 MiB, and is refused for its size today. The next one after it has 134,405.
pub(crate) const MAX_FUNCTIONS: usize = 20 * 64 * 1024;

/// So many places each program finds, whatever the others have, unless V8 has more open than [`CLOSED_AT`]. That is enough for three of
/// five of the 76 npm packages we looked at.
const OWN: usize = 16 * 1024;

/// What programs have beyond that, all together.
const SHARED: usize = 47 * 64 * 1024;

/// How many segments V8 has to open for so many places of all programs together. And each
/// thread can open one more while another one has taken all free places away to look for segments that it can close.
const fn segments_for(places: usize) -> usize {
    places.div_ceil(table::PLACES_IN_A_SEGMENT) + MAX_PROGRAMS
}

/// So many are open when all programs have all that they can.
const OPEN_FOR_ALL: usize = segments_for(MAX_PROGRAMS * OWN + SHARED);

/// The first mark. With more open than that the process takes no new programs.
const WORN_OUT_AT: usize = OPEN_FOR_ALL + 8;

/// The second one, a bit more than half of the table. With more open than that nobody gets any more places, not even its own. Those who
/// are there at the first mark do not get here by what they can still have.
const CLOSED_AT: usize = WORN_OUT_AT + OPEN_FOR_ALL;

/// What stays empty in any case.
const TO_SPARE: usize = 256;

const _: () = assert!(
    MAX_FUNCTIONS + MAX_IMPORTS <= OWN + SHARED,
    "a program that runs alone finds places for all that it can have"
);
const _: () = assert!(
    CLOSED_AT + OPEN_FOR_ALL + TO_SPARE <= table::SEGMENTS,
    "those who were let in just before the second mark, and have not taken their places yet, find them"
);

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
        let taken = if shared > 0 || table::open() > WORN_OUT_AT {
            Self::take_shared(tenant, shared)
        } else {
            Taken::default()
        };
        if !taken.is_refused {
            self.0.store(after, Ordering::Relaxed);
        }
        taken
    }

    fn take_shared(tenant: u32, more: usize) -> Taken {
        /// How often to look again, and how long after the last time. V8 needs far less, unless its thread has to wait for a processor.
        const LOOKS: usize = 10;
        const PAUSE: Duration = Duration::from_micros(100);

        let mut least = usize::MAX;
        for _ in 0..LOOKS {
            // Under the lock: V8 has open by now what those had who have given back the places that this one may get. Only if this is not the
            // first look can `least` be from before that, by about as long as all looks take. `TO_SPARE` is there for it.
            let taken = with(|all| {
                least = least.min(table::open());
                (least <= all.next_mark()).then(|| all.take(tenant, more, least))
            });
            if let Some(taken) = taken {
                return taken;
            }
            thread::sleep(PAUSE);
        }
        with(|all| all.take(tenant, more, least.min(table::open())))
    }

    /// The program has come to its end, and takes no more. On its thread. V8 has its modules for a while yet, but what V8 has open counts
    /// besides.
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

    /// Nothing changes for anybody before V8 has more open than that.
    fn next_mark(&self) -> usize {
        if self.is_worn_out {
            CLOSED_AT
        } else {
            WORN_OUT_AT
        }
    }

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

/// How much of its table V8 has open.
mod table {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // This reads a number in the middle of an object of V8's.
    const _: () = assert!(
        crate::engine::is_v8([15, 8, 62, 113]),
        "another V8. If you did not want one, docs/v8-bump.md says under `A build has another V8` where it can come from. Else look whether `TABLE_BYTES`, `SEGMENT_BYTES`, `PLACE_BYTES` and what `find` reads here are still those of its sources, see docs/v8-bump.md, then change the numbers"
    );

    /// `kWasmCodePointerTableReservationSize` in V8's `include/v8-internal.h`.
    const TABLE_BYTES: usize = 128 << 20;
    /// V8 opens and closes the table in pieces of this size: `kSegmentSize` in `src/sandbox/segmented-table.h`.
    const SEGMENT_BYTES: usize = 64 << 10;
    /// `WasmCodePointerTableEntry` in `src/wasm/wasm-code-pointer-table.h`, in a V8 without its sandbox.
    const PLACE_BYTES: usize = 8;

    pub(super) const PLACES_IN_A_SEGMENT: usize = SEGMENT_BYTES / PLACE_BYTES;
    pub(super) const SEGMENTS: usize = TABLE_BYTES / SEGMENT_BYTES;

    /// How many bytes of the table are not open. V8 changes it under a lock of its own. Set once, by [`is_known`].
    static FREE_BYTES: OnceLock<&AtomicUsize> = OnceLock::new();

    unsafe extern "C" {
        /// `v8::internal::wasm::GetProcessWideWasmCodePointerTable()`. The table begins with the address of its first place and that of its
        /// `VirtualAddressSubspace`.
        #[link_name = "_ZN2v88internal4wasm34GetProcessWideWasmCodePointerTableEv"]
        fn table() -> *const [*const usize; 2];
    }

    /// How many segments V8 has open. No lock, and no call. Never too few, but far too many for a moment: when V8 divides a free part of the
    /// table or puts two together, it takes it off the number first and adds it again after that.
    pub(super) fn open() -> usize {
        let free = FREE_BYTES
            .get()
            .expect("the process ends at its start if it is not known");
        let open = (TABLE_BYTES - free.load(Ordering::Relaxed).min(TABLE_BYTES)) / SEGMENT_BYTES;
        #[cfg(test)]
        let open = super::tests::pretended().unwrap_or(open);
        open
    }

    /// Whether the number is where we look for it. Once, when V8 has started.
    pub(crate) fn is_known() -> bool {
        find().is_some_and(|free| FREE_BYTES.set(free).is_ok())
    }

    /// `free_size_` of the `RegionAllocator` in the `VirtualAddressSubspace` of the table: `src/base/region-allocator.h` and
    /// `src/base/virtual-address-space.h`. All is counted in words.
    fn find() -> Option<&'static AtomicUsize> {
        /// Where the `VirtualAddressSpace` of `include/v8-platform.h` ends: the functions of C++, the sizes of a page and of what can be asked
        /// for, where the space begins, its size, and what it may be used for.
        const SPACE: usize = 6;
        /// The allocator comes no later than so many words after that: before it are only two for the reservation, and
        /// a mutex.
        const MOST_BEFORE: usize = 16;

        // SAFETY: V8 has started, and with it the table, which goes only with V8, and isotape never ends that. So the subspace is there for good,
        // and it is aligned for words. In the version above it has `SPACE` words, two, that of the mutex, seven of the allocator that are compared here, and at
        // least 14 more in it: two sets and two functions. That is as much as is read here even if nothing is found. V8 writes none of the
        // seven later but the one we look for, and that one is read as an atomic from then on. Nobody has a module yet that would make V8
        // write now.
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
            // The whole region and that it is free, its number of pages, a number for chance, the one we look for, and the size of a page.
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
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::mpsc;

    use isotape_protocol::Violation;

    use super::*;
    use crate::run::tests::is_alone;
    #[cfg(feature = "ptrcomp")]
    use crate::run::tests::{evaluate, with_webassembly};
    use crate::{Lost, Outlet, Program, start};

    thread_local! {
        /// What [`table::open`] says on this thread, and how many times it still does.
        static PRETENDED: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    }

    pub(super) fn pretended() -> Option<usize> {
        let (open, times) = PRETENDED.get();
        PRETENDED.set((open, times.saturating_sub(1)));
        (times > 0).then_some(open)
    }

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
        for (tenant, places) in [(1, 3), (2, 7), (3, 4)] {
            assert_eq!(all.take(tenant, places, WORN_OUT_AT), Taken::default());
        }
        // Whoever comes then still gets its places, also those that are its own.
        let worn_out = Taken {
            is_refused: false,
            worn_out_by: Some(2),
        };
        assert_eq!(all.take(3, 0, WORN_OUT_AT + 1), worn_out);
        assert_eq!(all.take(1, 5, CLOSED_AT), Taken::default());
        assert_eq!(all.take(1, 0, CLOSED_AT + 1), refused(None));
        assert_eq!(all.places, 19);
    }

    #[test]
    fn a_program_has_its_own_places_whatever_others_have() {
        assert_eq!([0, OWN, OWN + 1].map(shared), [0, 0, 1]);
        assert_eq!(shared(usize::MAX), usize::MAX - OWN);
    }

    /// The bound of a program is not what refuses it here, so it may ask again for less.
    #[test]
    fn what_is_refused_takes_nothing_and_what_was_taken_comes_back() {
        if !is_alone(
            "wasm_places::tests::what_is_refused_takes_nothing_and_what_was_taken_comes_back",
        ) {
            return;
        }
        let [one, other] = [Places::default(), Places::default()];
        assert_eq!(one.take(1, OWN + SHARED - 1), Taken::default());
        assert_eq!(other.take(2, OWN + 2), refused(Some(1)));
        assert_eq!(other.take(2, OWN + 1), Taken::default());
        assert_eq!(other.take(2, 1), refused(None));
        one.give_back(1);
        assert_eq!(other.take(2, SHARED - 1), Taken::default());
        other.give_back(2);
        assert_eq!(with(|all| all.places), 0);
    }

    /// Also those who need no more than their own.
    #[test]
    fn everyone_looks_at_what_v8_has_open() {
        if !is_alone("wasm_places::tests::everyone_looks_at_what_v8_has_open") {
            return;
        }
        let places = Places::default();
        PRETENDED.set((WORN_OUT_AT, usize::MAX));
        assert_eq!(places.take(7, 1), Taken::default());
        PRETENDED.set((WORN_OUT_AT + 1, usize::MAX));
        let worn_out = Taken {
            is_refused: false,
            worn_out_by: Some(7),
        };
        assert_eq!(places.take(7, 1), worn_out);
        PRETENDED.set((CLOSED_AT, usize::MAX));
        assert_eq!(places.take(7, 1), Taken::default());
        PRETENDED.set((CLOSED_AT + 1, usize::MAX));
        assert_eq!(places.take(7, 1), refused(None));
    }

    /// While V8 divides its free addresses or puts them together, it says for a moment that it has none.
    #[test]
    fn what_v8_says_for_a_moment_is_not_believed() {
        if !is_alone("wasm_places::tests::what_v8_says_for_a_moment_is_not_believed") {
            return;
        }
        for more in [1, OWN + 1] {
            PRETENDED.set((table::SEGMENTS, 3));
            assert_eq!(Places::default().take(7, more), Taken::default());
        }
        // Nor when the process is worn out already.
        PRETENDED.set((WORN_OUT_AT + 1, usize::MAX));
        assert_eq!(Places::default().take(7, 1).worn_out_by, Some(7));
        PRETENDED.set((table::SEGMENTS, 3));
        assert_eq!(Places::default().take(7, 1), Taken::default());
    }

    /// How many shared places are taken when the service hears something.
    struct Hears(
        mpsc::Sender<(&'static str, usize)>,
        Mutex<mpsc::Receiver<()>>,
    );

    impl Hears {
        fn say(&self, what: &'static str) {
            self.0.send((what, with(|all| all.places))).unwrap();
        }
    }

    impl Outlet for Hears {
        /// Keeps the thread of the program, and V8 cannot stop it there.
        fn call(&self, _: u32, _: &mut Vec<u8>) {
            self.say("call");
            self.1.lock().unwrap().recv().unwrap();
        }
        fn leaving(&self, _: Lost) {
            self.say("leaving");
        }
        fn worn_out(&self, _: u32) {
            self.say("worn out");
        }
        fn ended(&self, _: Vec<u8>) {
            self.say("ended");
        }
        fn back(&self) {
            self.say("back");
        }
        fn broken(&self, violation: Violation) -> ! {
            panic!("{violation}")
        }
    }

    #[test]
    fn the_places_are_back_when_the_service_may_send_the_next_run() {
        if !is_alone(
            "wasm_places::tests::the_places_are_back_when_the_service_may_send_the_next_run",
        ) {
            return;
        }
        // 100,000 functions without code.
        let takes = "const module = new Uint8Array(100021);
             module.set([0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0, 3, 0xa3, 0x8d, 6, 0xa0, 0x8d, 6]);
             try { new WebAssembly.Module(module) } catch {}";
        let taken = 100_000 - OWN;
        let begin = |end: &str| {
            let (says, hears) = mpsc::channel();
            let (go_on, waits) = mpsc::channel();
            let program = Program::new(format!("{takes} export default (_, host) => {{ {end} }}"))
                .host_function("call");
            let run = start(program, Hears(says, Mutex::new(waits))).unwrap();
            (run, hears, go_on)
        };
        for end in ["", "throw 1"] {
            let (_run, hears, _go_on) = begin(end);
            assert_eq!(hears.iter().next(), Some(("ended", 0)), "{end}");
        }
        // The end of this one is said before its thread is back.
        let (run, hears, go_on) = begin("host.call()");
        assert_eq!(hears.recv(), Ok(("call", taken)));
        run.cancel();
        assert_eq!(hears.recv(), Ok(("ended", taken)));
        go_on.send(()).unwrap();
        assert_eq!(hears.recv(), Ok(("back", 0)));
    }

    /// If V8 keeps the number elsewhere, nobody would be refused.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn we_read_what_v8_has_open() {
        if !is_alone("wasm_places::tests::we_read_what_v8_has_open") {
            return;
        }
        with_webassembly(|scope, _| {
            let before = table::open();
            assert!(before <= 1, "{before}");
            // One type, 20,000 functions of it, and as many empty bodies: a bit more than two segments.
            evaluate(
                scope,
                "const section = (id, entry) => {
                     const all = [...number(20000), ...Array(20000).fill(entry).flat()];
                     return [id, ...number(all.length), ...all];
                 };
                 const module = new WebAssembly.Module(Uint8Array.from([
                     0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0, ...section(3, [0]), ...section(10, [2, 0, 11]),
                 ]));",
            );
            assert_eq!(table::open(), 3);
        });
    }
}
