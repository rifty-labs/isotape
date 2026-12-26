//! How much of V8's table of WebAssembly functions is open.
//!
//! V8 has one such table for the whole process, with a place for each function that a module defines and for each kind of function
//! that an instance imports. It opens the table in segments and cannot make it longer, and when all are open it ends the process.
//! So nobody may get there. One line holds, see [`fits`]:
//!
//! **what is open + the most that all calls can still open that have begun <= what there is, less something to spare.**
//!
//! A call is a constructor of a module or an instance. Once it has begun nobody can stop it. So it promises first how much it can open at the
//! most, and takes that back when it has returned: what it has opened shows in the number that is read from V8, see [`table`].
//!
//! V8 can have more places open than programs have. If there are far more, the process is replaced, see [`Mine::wears_out`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use crate::malloc;

pub(crate) use table::is_known;

/// The functions that all modules of one program can define together. Twice as many as the module with the most we know has, a pandoc
/// with 649,730. That one has 270 MiB, and is refused for its size today. The next one after it has 134,405.
pub(crate) const MAX_FUNCTIONS: usize = 20 * 64 * 1024;

/// The imports that one instance can have. The largest module we know has 834, and two like that have room at a time.
pub(crate) const MAX_IMPORTS_AT_ONCE: usize = 1500;

/// What stays closed in any case. A module can open a few segments more than it promises: see [`Call::module`].
const TO_SPARE: usize = 64;

/// A call that opens no more than that finds room also when larger ones find none: a module of up to half a million functions, which is enough
/// for all but one of the 76 npm packages we looked at, or an instance with so many imports.
const SMALL: usize = 64;
/// For those.
const FOR_SMALL: usize = 3 * SMALL;

/// With so many segments open beyond what the places need that programs have, the process takes no new programs. V8 goes through all free
/// places in each full collection of any program.
const MOST_BEYOND: usize = 64;

const _: () = assert!(
    MAX_IMPORTS_AT_ONCE + MOST_BEYOND <= room(MAX_IMPORTS_AT_ONCE)
        && segments(MAX_FUNCTIONS) + MOST_BEYOND <= room(segments(MAX_FUNCTIONS)),
    "all that one call can ask for fits into a process that is not worn out"
);
const _: () = assert!(
    segments(500_000) < SMALL && SMALL <= FOR_SMALL,
    "a small call has room where larger ones have none"
);

/// How many segments have to be open for so many places that are taken one right after the other.
const fn segments(places: usize) -> usize {
    places.div_ceil(table::PLACES_IN_A_SEGMENT)
}

/// How much can be open and promised together when a call begins that can open so many.
const fn room(opens: usize) -> usize {
    let all = table::SEGMENTS - TO_SPARE;
    if opens <= SMALL { all } else { all - FOR_SMALL }
}

/// What all calls that have begun can still open.
static PROMISED: AtomicUsize = AtomicUsize::new(0);
/// The places of all programs whose isolate is there.
static PLACES: AtomicUsize = AtomicUsize::new(0);
/// Whether the service has been told that the process is worn out for this.
static IS_WORN_OUT: AtomicBool = AtomicBool::new(false);

/// What a call takes.
#[derive(Clone, Copy)]
pub(crate) struct Call {
    places: usize,
    /// Segments, at the most.
    opens: usize,
}

impl Call {
    /// V8 takes the places of a module one right after the other, so it fills a segment before it opens the next. It opens one more only
    /// when a full collection of another program has just taken all free places away to look through them. That takes far longer than to
    /// fill a segment, so it happens a few times at the most, and [`TO_SPARE`] is there for it.
    pub(crate) fn module(functions: usize) -> Self {
        Self {
            places: functions,
            opens: if functions == 0 {
                0
            } else {
                segments(functions) + 1
            },
        }
    }

    /// V8 can compile something for each import before it takes the place, and that takes long enough for the free places to be away
    /// each time. One with 1,500 imports was seen to open 215 segments.
    pub(crate) fn instance(imports: usize) -> Self {
        Self {
            places: imports,
            opens: imports,
        }
    }
}

/// What one program has here. Only its thread uses it.
#[derive(Default)]
pub(crate) struct Mine {
    places: AtomicUsize,
    /// By the calls that have not returned.
    promised: AtomicUsize,
    /// The places of those calls.
    taking: AtomicUsize,
    /// How many segments were open when the first of them began.
    before: AtomicUsize,
}

/// There is no room, and the program has got none.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Refused {
    /// See [`wear_out`].
    pub(crate) worn_out_by: Option<u32>,
}

impl Mine {
    /// Waits for the calls of others for up to a fifth of a second. Most need far less. But V8 asks a program for its imports in the middle of
    /// one, and it can take as long as it likes for that.
    pub(crate) fn begin(&self, tenant: u32, call: Call) -> Result<(), Refused> {
        const LOOKS: usize = 200;
        /// So many if there is nobody to wait for. V8's number can be too high for a moment.
        const LOOKS_ALONE: usize = 10;
        const PAUSE: Duration = Duration::from_millis(1);

        if call.opens == 0 {
            return Ok(());
        }
        let own = self.promised.load(Ordering::Relaxed);
        // Also while it waits: maybe it is the one that asks for too much.
        count(tenant, call.opens, 0);
        let mut looks = 0;
        // In a row.
        let mut looks_alone = 0;
        let open = loop {
            if let Some(open) = fits(call.opens) {
                break open;
            }
            looks += 1;
            if PROMISED.load(Ordering::Relaxed) > own {
                looks_alone = 0;
            } else {
                // Maybe the last of the others has just returned, and there is room now.
                looks_alone += 1;
            }
            if looks_alone >= LOOKS_ALONE || looks_alone == 0 && looks >= LOOKS {
                let worn_out_by = wear_out();
                count(tenant, 0, call.opens);
                return Err(Refused { worn_out_by });
            }
            thread::sleep(PAUSE);
        };
        if own == 0 {
            self.before.store(open, Ordering::Relaxed);
        }
        self.promised.store(own + call.opens, Ordering::Relaxed);
        self.taking.fetch_add(call.places, Ordering::Relaxed);
        // Before V8 takes them. Else somebody could see more open than there are places for.
        PLACES.fetch_add(call.places, Ordering::Relaxed);
        let before = self.places.fetch_add(call.places, Ordering::Relaxed);
        count(tenant, whole(before + call.places) - whole(before), 0);
        Ok(())
    }

    /// No call of the program goes on any more. Whether far more is open than there are places for: if it still is after a full collection,
    /// that is for [`wears_out`](Self::wears_out).
    pub(crate) fn have_returned(&self, tenant: u32) -> bool {
        let promised = self.promised.swap(0, Ordering::Relaxed);
        if promised == 0 {
            return false;
        }
        let needed = segments(self.taking.swap(0, Ordering::Relaxed));
        let before = self.before.load(Ordering::Relaxed);
        let is_worn_out = IS_WORN_OUT.load(Ordering::Relaxed);
        let expected = before + needed;
        let open = look(if is_worn_out {
            expected
        } else {
            expected.min(most_open())
        });
        // V8 has written on this thread what the calls have opened, so whoever sees that they promise no more sees that too.
        PROMISED.fetch_sub(promised, Ordering::Release);
        // Others can have opened some of it meanwhile. But no more than these calls could.
        let opened = open.saturating_sub(before).min(promised);
        count(tenant, opened.saturating_sub(needed), promised);
        !is_worn_out && open > most_open()
    }

    /// After a full collection, which closes the segments in which no place is taken. Whom to name if the process is worn out now, see [`wear_out`].
    pub(crate) fn wears_out() -> Option<u32> {
        let most = most_open();
        (look(most) > most).then(wear_out)?
    }

    /// The isolate is gone, and with it what V8 had of the program. If it was stopped in the middle of a call, that has not returned.
    pub(crate) fn go(&self, tenant: u32) {
        // Most programs have no WebAssembly. Each call takes a place, so without places nothing is promised.
        if self.places.load(Ordering::Relaxed) == 0 {
            return;
        }
        let places = self.places.swap(0, Ordering::Relaxed);
        let promised = self.promised.swap(0, Ordering::Relaxed);
        PROMISED.fetch_sub(promised, Ordering::Release);
        PLACES.fetch_sub(places, Ordering::Relaxed);
        count(tenant, 0, promised + whole(places));
    }
}

/// Promises that a call opens no more than `opens`, and says how many are open. `None` if there is no room: then nothing is promised.
fn fits(opens: usize) -> Option<usize> {
    let promised = PROMISED.fetch_add(opens, Ordering::AcqRel) + opens;
    // After that. So what a call has opened that promises no more is in it.
    let open = table::open();
    if open + promised <= room(opens) {
        return Some(open);
    }
    PROMISED.fetch_sub(opens, Ordering::Release);
    None
}

/// How many segments are open. V8's number can be too high for a moment, so this looks a few times if it is more than `expected`.
fn look(expected: usize) -> usize {
    const LOOKS: usize = 10;
    const PAUSE: Duration = Duration::from_micros(100);
    let mut open = table::open();
    for _ in 1..LOOKS {
        if open <= expected {
            break;
        }
        thread::sleep(PAUSE);
        open = table::open();
    }
    open
}

/// With more open than that the process is worn out.
fn most_open() -> usize {
    segments(PLACES.load(Ordering::Relaxed)) + MOST_BEYOND
}

/// How many segments so many places fill.
fn whole(places: usize) -> usize {
    places / table::PLACES_IN_A_SEGMENT
}

/// How many segments each tenant has to answer for: those that its programs fill and those that its calls can still open, both as long as they
/// are there, and for as long as the process lives those that its calls have opened beyond what their places need.
static AMOUNTS: Mutex<Option<HashMap<u32, usize>>> = Mutex::new(None);

fn count(tenant: u32, more: usize, less: usize) {
    if more == less {
        return;
    }
    with(|amounts| {
        let amount = amounts.entry(tenant).or_default();
        *amount = *amount + more - less;
        if *amount == 0 {
            amounts.remove(&tenant);
        }
    });
}

/// The process is to be replaced. Whom to name for it: who has to answer for more than all others together, or 0 for nobody. `None` if that has
/// been said.
fn wear_out() -> Option<u32> {
    if IS_WORN_OUT.swap(true, Ordering::Relaxed) {
        return None;
    }
    with(|amounts| {
        let all: usize = amounts.values().sum();
        let most = amounts.iter().find(|&(_, &amount)| amount > all / 2);
        Some(most.map_or(0, |(&tenant, _)| tenant))
    })
}

fn with<T>(act: impl FnOnce(&mut HashMap<u32, usize>) -> T) -> T {
    // Others wait for the lock, and a program must not be lost with it.
    malloc::uncounted(|| {
        let mut amounts = AMOUNTS.lock().unwrap_or_else(PoisonError::into_inner);
        act(amounts.get_or_insert_default())
    })
}

/// How much of its table V8 has open.
mod table {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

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
    /// One less than there are, so that it does not matter whether V8 can use the last one too.
    pub(super) const SEGMENTS: usize = TABLE_BYTES / SEGMENT_BYTES - 1;

    /// How many bytes of the table are not open. V8 changes it under a lock of its own. Set once, by [`is_known`].
    static FREE_BYTES: OnceLock<&AtomicUsize> = OnceLock::new();

    unsafe extern "C" {
        /// `v8::internal::wasm::GetProcessWideWasmCodePointerTable()`. The table begins with the address of its first place and that of its
        /// `VirtualAddressSubspace`.
        #[link_name = "_ZN2v88internal4wasm34GetProcessWideWasmCodePointerTableEv"]
        fn table() -> *const [*const usize; 2];
    }

    /// How many segments V8 has open. No lock, and no call. Far too many for a moment when V8 divides a free part of the table or puts two together:
    /// it takes it off the number first and adds it again after that. Never fewer than there are but for those that calls of others are opening
    /// just now, and these have promised them.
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
        // and it is aligned for words. In the version above it has `SPACE` words, two, that of the mutex, seven of the allocator that are
        // compared here, and at least 14 more in it: two sets and two functions. That is as much as is read here even if nothing is found.
        //
        // Nobody has a module yet, so V8 writes nothing of it now. Of the seven it writes only the one we look for later. It does that as a
        // plain number, under a lock of its own that we do not have, while we read it as an atomic. The languages promise nothing for that.
        // The processors do: on x64 and arm64 a word that is aligned is written and read as a whole, and nobody writes it twice at a time.
        // So we read a number that V8 has written, if not always the last. What that means is said at `open`.
        unsafe {
            let [first, space] = *table();
            if first.is_null() || space.is_null() {
                return None;
            }
            let word = |i: usize| AtomicUsize::from_ptr(space.add(i).cast_mut());
            let read = |i: usize| word(i).load(Ordering::Relaxed);
            // Half a word, and nothing is in the other half.
            let state = |i: usize| {
                AtomicU32::from_ptr(space.add(i).cast_mut().cast()).load(Ordering::Relaxed)
            };
            let (page, begin) = (read(2), read(3));
            if begin != first.addr() || read(4) != TABLE_BYTES || !page.is_power_of_two() {
                return None;
            }
            // The whole region and that it is free, its number of pages, a number for chance, the one we look for, and the size of a page.
            (SPACE..SPACE + MOST_BEFORE)
                .find(|&i| {
                    read(i) == begin
                        && read(i + 1) == TABLE_BYTES
                        && state(i + 2) == 0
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
    use std::cell::{Cell, RefCell};
    use std::sync::mpsc;

    use isotape_protocol::Violation;

    use super::*;
    use crate::run::tests::is_alone;
    #[cfg(feature = "ptrcomp")]
    use crate::run::tests::{evaluate, running, with_webassembly, with_webassembly_in};
    use crate::{Lost, Outlet, Program, start};

    type OnLook = Box<dyn FnMut(usize)>;

    thread_local! {
        /// What [`table::open`] says on this thread, and how many times it still does.
        static PRETENDED: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
        /// How often this thread has looked, and what happens in the middle of a look.
        static ON_LOOK: RefCell<(usize, Option<OnLook>)> = const { RefCell::new((0, None)) };
    }

    /// Calls `act` with 1 at the next look of this thread, and so on.
    fn on_look(act: impl FnMut(usize) + 'static) {
        ON_LOOK.set((0, Some(Box::new(act))));
    }

    pub(super) fn pretended() -> Option<usize> {
        // It may look itself.
        let act = ON_LOOK.with_borrow_mut(|(_, act)| act.take());
        if let Some(mut act) = act {
            let look = ON_LOOK.with_borrow_mut(|(looks, _)| {
                *looks += 1;
                *looks
            });
            act(look);
            ON_LOOK.with_borrow_mut(|(_, then)| *then = Some(act));
        }
        let (open, times) = PRETENDED.get();
        PRETENDED.set((open, times.saturating_sub(1)));
        (times > 0).then_some(open)
    }

    /// V8 has so many segments open from now on.
    fn has_open(open: usize) {
        PRETENDED.set((open, usize::MAX));
    }

    const NOTHING: Refused = Refused { worn_out_by: None };

    fn refused(worn_out_by: u32) -> Result<(), Refused> {
        Err(Refused {
            worn_out_by: Some(worn_out_by),
        })
    }

    fn amounts() -> Vec<(u32, usize)> {
        let mut amounts: Vec<_> = with(|amounts| amounts.clone()).into_iter().collect();
        amounts.sort_unstable();
        amounts
    }

    #[test]
    fn what_a_call_can_still_open_is_kept_for_it_until_it_has_returned() {
        if !is_alone(
            "wasm_places::tests::what_a_call_can_still_open_is_kept_for_it_until_it_has_returned",
        ) {
            return;
        }
        let [one, other] = [Mine::default(), Mine::default()];
        let large = Call::instance(MAX_IMPORTS_AT_ONCE);
        assert_eq!(one.begin(1, large), Ok(()));
        assert_eq!(other.begin(2, Call::instance(834)), refused(1));
        // It has not begun, so nothing is kept for it.
        assert_eq!(PROMISED.load(Ordering::Relaxed), MAX_IMPORTS_AT_ONCE);
        assert_eq!(other.begin(2, Call::instance(SMALL)), Ok(()));
        assert_eq!(other.begin(2, Call::module(16 * 1024)), Ok(()));
        one.have_returned(1);
        assert_eq!(other.begin(2, large), Ok(()));
        // This one is stopped in the middle.
        other.go(2);
        assert_eq!(one.begin(1, large), Ok(()));
        one.go(1);
        assert_eq!(PROMISED.load(Ordering::Relaxed), 0);
        assert_eq!(PLACES.load(Ordering::Relaxed), 0);
        assert_eq!(amounts(), []);
    }

    #[test]
    fn two_of_the_largest_instances_we_know_begin_at_a_time() {
        if !is_alone("wasm_places::tests::two_of_the_largest_instances_we_know_begin_at_a_time") {
            return;
        }
        has_open(MOST_BEYOND);
        for tenant in [1, 2] {
            assert_eq!(Mine::default().begin(tenant, Call::instance(834)), Ok(()));
        }
    }

    #[test]
    fn what_is_open_and_what_was_promised_leave_something_to_spare() {
        if !is_alone(
            "wasm_places::tests::what_is_open_and_what_was_promised_leave_something_to_spare",
        ) {
            return;
        }
        let all = table::SEGMENTS - TO_SPARE;
        for (opens, room) in [(SMALL, all), (SMALL + 1, all - FOR_SMALL)] {
            let mine = Mine::default();
            has_open(room - opens);
            assert_eq!(mine.begin(7, Call::instance(opens)), Ok(()));
            has_open(room - opens - 1);
            // What it has promised counts for its next one too.
            assert!(mine.begin(7, Call::instance(opens)).is_err());
            mine.go(7);
            has_open(room - opens + 1);
            assert!(mine.begin(7, Call::instance(opens)).is_err());
        }
        // Nothing is opened for these.
        has_open(table::SEGMENTS);
        assert_eq!(Mine::default().begin(7, Call::module(0)), Ok(()));
        assert_eq!(Mine::default().begin(7, Call::instance(0)), Ok(()));
    }

    /// While V8 divides its free addresses or puts them together, it says for a moment that it has none.
    #[test]
    fn what_v8_says_for_a_moment_is_not_believed() {
        if !is_alone("wasm_places::tests::what_v8_says_for_a_moment_is_not_believed") {
            return;
        }
        let mine = Mine::default();
        PRETENDED.set((table::SEGMENTS, 3));
        assert_eq!(mine.begin(7, Call::module(1)), Ok(()));
        PRETENDED.set((table::SEGMENTS, 3));
        assert!(!mine.have_returned(7));
        PRETENDED.set((table::SEGMENTS, 3));
        assert_eq!(Mine::wears_out(), None);
        assert!(!IS_WORN_OUT.load(Ordering::Relaxed));
    }

    /// If nobody has begun, nobody will give anything back.
    #[test]
    fn a_program_waits_for_others_that_have_begun() {
        if !is_alone("wasm_places::tests::a_program_waits_for_others_that_have_begun") {
            return;
        }
        let [one, other] = [Mine::default(), Mine::default()];
        assert_eq!(one.begin(1, Call::instance(1)), Ok(()));
        PRETENDED.set((table::SEGMENTS, 100));
        assert_eq!(other.begin(2, Call::instance(1)), Ok(()));
        assert_eq!(PRETENDED.get().1, 0);
        one.go(1);
        PRETENDED.set((table::SEGMENTS, 100));
        assert!(other.begin(2, Call::instance(1)).is_err());
    }

    /// The other one can return at any moment, also between the sum and the look at who is there.
    #[test]
    fn a_program_that_has_waited_begins_when_the_other_one_has_returned() {
        if !is_alone(
            "wasm_places::tests::a_program_that_has_waited_begins_when_the_other_one_has_returned",
        ) {
            return;
        }
        let large = Call::instance(MAX_IMPORTS_AT_ONCE);
        for leaves_at in [1, 5, 20, 199, 200] {
            let other = Mine::default();
            assert_eq!(other.begin(1, large), Ok(()));
            on_look(move |look| {
                if look == leaves_at {
                    other.go(1);
                }
            });
            let mine = Mine::default();
            assert_eq!(mine.begin(2, large), Ok(()), "{leaves_at}");
            mine.go(2);
        }
        // One leaves and the next one comes. That is no reason to wait less for it.
        assert_eq!(Mine::default().begin(1, Call::instance(1)), Ok(()));
        has_open(table::SEGMENTS);
        on_look(|look| match look {
            5 | 30 => _ = PROMISED.fetch_sub(1, Ordering::Relaxed),
            12 => _ = PROMISED.fetch_add(1, Ordering::Relaxed),
            35 => has_open(0),
            _ => (),
        });
        assert_eq!(Mine::default().begin(2, large), Ok(()));
    }

    #[test]
    fn a_module_can_open_one_segment_more_than_it_fills() {
        for (functions, opens) in [(0, 0), (1, 2), (8192, 2), (8193, 3)] {
            assert_eq!(Call::module(functions).opens, opens, "{functions}");
        }
    }

    /// `claiming(n)`: a module that says it has `n` functions, and has no code for them. V8 refuses it, but only once it has begun.
    /// `why(make)`: how that fails.
    #[cfg(feature = "ptrcomp")]
    const CLAIMING: &str = "
        const claiming = n => {
            const count = number(n), length = number(count.length + n);
            const bytes = new Uint8Array(15 + length.length + count.length + n);
            bytes.set([0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0, 3, ...length, ...count]);
            return bytes;
        };
        const why = make => { try { make(); } catch (error) { return String(error); } return 'made'; };
        const claim = n => why(() => new WebAssembly.Module(claiming(n)));
        const importing = n => {
            const module = new WebAssembly.Module(withImports(1, n, 1));
            return why(() => new WebAssembly.Instance(module, {}));
        };
        const says = (what, text) => check(text + ' ' + what, what.includes(text)); 0";

    #[test]
    #[cfg(feature = "ptrcomp")]
    fn the_next_program_that_makes_a_module_has_the_empty_segments_closed() {
        if !is_alone(
            "wasm_places::tests::the_next_program_that_makes_a_module_has_the_empty_segments_closed",
        ) {
            return;
        }
        thread_local! {
            static COLLECTIONS: Cell<u32> = const { Cell::new(0) };
            static OPEN_AFTER: Cell<usize> = const { Cell::new(0) };
        }
        unsafe extern "C" fn collected(
            _: v8::UnsafeRawIsolatePtr,
            _: v8::GCType,
            _: v8::GCCallbackFlags,
            _: *mut std::ffi::c_void,
        ) {
            COLLECTIONS.set(COLLECTIONS.get() + 1);
            has_open(OPEN_AFTER.get());
        }
        let (running, hears) = running(7);
        with_webassembly_in(&running, |scope, _| {
            evaluate(scope, CLAIMING);
            let all = v8::GCType::kGCTypeMarkSweepCompact;
            scope.add_gc_epilogue_callback(collected, std::ptr::null_mut(), all);
            let mut make = |after: usize, open_after: usize| {
                COLLECTIONS.set(0);
                OPEN_AFTER.set(open_after);
                has_open(0);
                on_look(move |look| {
                    if look == 2 {
                        has_open(after);
                    }
                });
                evaluate(scope, "says(claim(1), 'CompileError'); 0");
                (COLLECTIONS.get() > 0, hears.try_iter().collect::<Vec<_>>())
            };
            let most = 1 + MOST_BEYOND;
            assert_eq!(make(most, 0), (false, vec![]));
            assert_eq!(make(most + 1, most), (true, vec![]));
            assert_eq!(make(most + 1, most + 1), (true, vec!["worn out by 7"]));
            assert_eq!(make(most + 1, most + 1), (false, vec![]));
        });
    }

    #[test]
    #[cfg(feature = "ptrcomp")]
    fn what_found_no_room_does_not_count_for_the_bounds_of_the_program() {
        if !is_alone(
            "wasm_places::tests::what_found_no_room_does_not_count_for_the_bounds_of_the_program",
        ) {
            return;
        }
        with_webassembly(|scope, _| {
            evaluate(scope, CLAIMING);
            has_open(table::SEGMENTS);
            evaluate(
                scope,
                "says(claim(1000), 'no room'); says(importing(1500), 'no room'); 0",
            );
            has_open(0);
            evaluate(
                scope,
                &format!(
                    "for (let i = 0; i < 2; i++) says(claim({MAX_FUNCTIONS} / 2), 'CompileError');
                     says(claim(1), 'all modules of a program together');
                     for (let i = 0; i < 43; i++) says(importing(1500), 'TypeError');
                     says(importing({}), 'TypeError');
                     says(importing(1), 'all instances of a program together'); 0",
                    crate::wasm::MAX_IMPORTS - 43 * 1500
                ),
            );
        });
    }

    /// V8 could not be stopped any more.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_program_that_was_told_to_stop_while_it_waited_does_not_begin() {
        if !is_alone(
            "wasm_places::tests::a_program_that_was_told_to_stop_while_it_waited_does_not_begin",
        ) {
            return;
        }
        for make in [
            "new WebAssembly.Module(claiming(1))",
            "new WebAssembly.Instance(module, {})",
        ] {
            let (running, _hears) = running(1);
            with_webassembly_in(&running.clone(), |scope, _| {
                evaluate(scope, CLAIMING);
                evaluate(
                    scope,
                    "const module = new WebAssembly.Module(withImports(1, 1, 1)); 0",
                );
                has_open(table::SEGMENTS);
                on_look(move |look| {
                    if look == 5 {
                        running.control.memory.mark();
                        has_open(0);
                    }
                });
                evaluate(
                    scope,
                    &format!("says(why(() => {make}), 'the program has to stop'); 0"),
                );
                ON_LOOK.set((0, None));
            });
        }
    }

    #[test]
    fn who_has_opened_far_more_than_it_needs_is_named_once() {
        if !is_alone("wasm_places::tests::who_has_opened_far_more_than_it_needs_is_named_once") {
            return;
        }
        let [one, other] = [Mine::default(), Mine::default()];
        has_open(3);
        assert_eq!(one.begin(1, Call::instance(1000)), Ok(()));
        has_open(1 + MOST_BEYOND);
        assert!(!one.have_returned(1));
        assert_eq!(one.begin(1, Call::instance(1000)), Ok(()));
        has_open(300);
        // It is gone before anybody looks. Still it has opened them.
        assert!(one.have_returned(1));
        one.go(1);
        assert_eq!(amounts(), [(1, 61 + 234)]);
        // The next one needs all that it opens, and it is the one that finds the process like that.
        assert_eq!(other.begin(2, Call::module(100 * 8192)), Ok(()));
        has_open(400);
        assert!(other.have_returned(2));
        assert_eq!(amounts(), [(1, 295), (2, 100)]);
        assert_eq!(Mine::wears_out(), Some(1));
        // Nobody makes a full collection for it again, and nobody is named again.
        assert_eq!(other.begin(2, Call::instance(1000)), Ok(()));
        assert!(!other.have_returned(2));
        assert_eq!(Mine::wears_out(), None);
        has_open(table::SEGMENTS);
        assert_eq!(other.begin(2, Call::instance(1)), Err(NOTHING));
    }

    /// Room is kept for it all that time, however little each of its calls can open.
    #[test]
    fn who_stays_in_many_small_calls_is_named() {
        if !is_alone("wasm_places::tests::who_stays_in_many_small_calls_is_named") {
            return;
        }
        let small = Call::instance(SMALL);
        for _ in 0..room(SMALL) / SMALL {
            assert_eq!(Mine::default().begin(1, small), Ok(()));
        }
        assert_eq!(Mine::default().begin(2, small), refused(1));
    }

    #[test]
    fn nobody_is_named_if_nobody_has_more_than_all_others() {
        if !is_alone("wasm_places::tests::nobody_is_named_if_nobody_has_more_than_all_others") {
            return;
        }
        let programs = [Mine::default(), Mine::default()];
        for (tenant, mine) in [1, 2].into_iter().zip(&programs) {
            has_open(tenant as usize * 100);
            assert_eq!(mine.begin(tenant, Call::instance(500)), Ok(()));
            has_open(tenant as usize * 100 + 100);
            assert!(mine.have_returned(tenant));
        }
        assert_eq!(amounts(), [(1, 99), (2, 99)]);
        assert_eq!(Mine::wears_out(), Some(0));
    }

    /// Others can open segments while it is in a call.
    #[test]
    fn nobody_answers_for_more_than_its_calls_can_open() {
        if !is_alone("wasm_places::tests::nobody_answers_for_more_than_its_calls_can_open") {
            return;
        }
        let mine = Mine::default();
        has_open(0);
        assert_eq!(mine.begin(1, Call::instance(10)), Ok(()));
        has_open(900);
        assert!(mine.have_returned(1));
        assert_eq!(amounts(), [(1, 9)]);
    }

    /// The places of all programs when the service hears something, and what is promised.
    struct Hears(
        mpsc::Sender<(&'static str, usize, usize)>,
        Mutex<mpsc::Receiver<()>>,
    );

    impl Hears {
        fn say(&self, what: &'static str) {
            let [places, promised] = [&PLACES, &PROMISED].map(|all| all.load(Ordering::Relaxed));
            self.0.send((what, places, promised)).unwrap();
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

    /// In the middle of an instance with five imports, and with its thread away. The end is said before the thread is back.
    #[test]
    fn a_program_that_is_gone_keeps_no_room() {
        if !is_alone("wasm_places::tests::a_program_that_is_gone_keeps_no_room") {
            return;
        }
        let (says, hears) = mpsc::channel();
        let (go_on, waits) = mpsc::channel();
        let program = Program::new(
            "export default (_, host) => {
                 // Imports five functions as `m.f`.
                 const module = new WebAssembly.Module(new Uint8Array([
                     0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0,
                     2, 31, 5, ...Array(5).fill([1, 109, 1, 102, 0, 0]).flat(),
                 ]));
                 new WebAssembly.Instance(module, { m: { get f() { host.call(); return () => {}; } } });
             }",
        )
        .host_function("call");
        let run = start(program, Hears(says, Mutex::new(waits))).unwrap();
        assert_eq!(hears.recv(), Ok(("call", 5, 5)));
        run.cancel();
        assert_eq!(hears.recv(), Ok(("ended", 5, 5)));
        go_on.send(()).unwrap();
        assert_eq!(hears.recv(), Ok(("back", 0, 0)));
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
