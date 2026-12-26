//! How many mappings the tables can have that V8 keeps for each isolate.
//!
//! There are three: for the machine code of functions, for what buffers have outside the heap, and for the C++ halves of objects such as those of
//! `Temporal`. V8 opens each in segments of 64 KiB, each right behind one that is open, and the system joins the two: what V8 opens never makes
//! a mapping more. But collections give places back. They close each segment with nothing left in it, and then each that stays can have closed
//! ones on both sides.
//!
//! So a collection can leave two mappings for each segment that is open when it begins. We [look](Tables::looks) before each, also the small
//! ones: a program could open many between two full ones. What it has opened since the last look is covered by the steps
//! of its heap, see [`mappings`]: what is new is still there.
//!
//! Only full collections give the places of functions back, and V8 does not begin one because that table grows. So one program could come to have
//! thousands of segments for functions that are long gone, and all others would pay for that. We ask for one, see
//! [`Tables::is_worth_a_collection`].

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::isolate::FULL_COLLECTION;
use crate::wasm_places::table::{SEGMENT_BYTES, find};
use crate::{heap, mappings};

/// `kJSDispatchTableEntrySize` in V8's `src/common/globals.h`: what the table has for each function.
const PLACE_BYTES: usize = if cfg!(target_arch = "x86_64") { 32 } else { 16 };
/// `kJSDispatchTableReservationSize` there.
const TABLE_BYTES: usize = PLACE_BYTES * (16 << 20);
/// `kExternalPointerTableReservationSize` and `kCppHeapPointerTableReservationSize` in V8's `include/v8-internal.h`.
#[cfg(feature = "ptrcomp")]
const OTHER_TABLE_BYTES: usize = 512 << 20;
/// Without the feature `ptrcomp` V8 has only the one for functions.
const TABLES: usize = if cfg!(feature = "ptrcomp") { 3 } else { 1 };

unsafe extern "C" {
    /// `v8::internal::ExternalReference::js_dispatch_table_address(Isolate*)`, an object of one address: where the table of this isolate begins.
    #[link_name = "_ZN2v88internal17ExternalReference25js_dispatch_table_addressEPNS0_7IsolateE"]
    fn first_place(isolate: v8::UnsafeRawIsolatePtr) -> usize;
}

/// A quarter of a million functions on x64 and half a million on arm64. A program needs more than 0.1 s to make as many. So 64 programs that each
/// stay just below it have 16,384 mappings in our count.
const WORTH: usize = 128;

/// What V8 calls back for has to be there for as long. This is in a slot of the isolate, and those go before the isolate does.
struct CallsBack(Rc<Tables>);

impl CallsBack {
    fn data(&self) -> *mut c_void {
        Rc::as_ptr(&self.0).cast_mut().cast()
    }
}

impl Drop for CallsBack {
    fn drop(&mut self) {
        // V8 closes the heap before the tables, and what came since the last look counts with the heap.
        self.0.looks();
        // SAFETY: the isolate drops its slots on its own thread, while it is still there.
        let mut isolate = unsafe { v8::Isolate::from_raw_isolate_ptr(self.0.isolate) };
        isolate.remove_gc_prologue_callback(looks, self.data());
        isolate.remove_gc_epilogue_callback(looks_at_what_is_left, self.data());
    }
}

/// Whoever lets programs run in an isolate keeps this for longer than that: only when the isolate is gone the mappings are, too.
pub(crate) struct Tables {
    /// Only for [`CallsBack`], which is there for as long as the isolate at the most.
    isolate: v8::UnsafeRawIsolatePtr,
    /// How many bytes of each table are not open, and how many it has. In objects of V8's that are there as long as the isolate. The first is that
    /// of functions.
    free_bytes: [(NonNull<AtomicUsize>, usize); TABLES],
    /// How many mappings they count for: two for each segment that was open at the last look.
    counted: Cell<usize>,
    /// How many segments the one for functions had open then.
    functions: Cell<usize>,
    /// And after the last full collection.
    left: Cell<usize>,
}

impl Tables {
    /// Counts for `isolate` from now on. Once, when it is made.
    pub(crate) fn watch(isolate: &mut v8::OwnedIsolate) {
        // SAFETY: the isolate is there, and nothing has run in it yet.
        let Some(free_bytes) = (unsafe { free_bytes(isolate.as_raw_isolate_ptr()) }) else {
            crate::engine::die(
                "this build of V8 does not say how much of its tables is open, so programs could take all mappings \
                 that the system allows, and that would end the process; build isotape with the V8 that `.cargo/config.toml` in its \
                 repository names",
            )
        };
        let table = Rc::new(Self {
            // SAFETY: only `CallsBack::drop` uses it, and the isolate is there then.
            isolate: unsafe { isolate.as_raw_isolate_ptr() },
            free_bytes,
            counted: Cell::new(0),
            functions: Cell::new(0),
            left: Cell::new(0),
        });
        table.looks_at_what_is_left(isolate);
        let calls_back = CallsBack(table);
        let data = calls_back.data();
        isolate.add_gc_prologue_callback(looks, data, v8::GCType::kGCTypeAll);
        isolate.add_gc_epilogue_callback(looks_at_what_is_left, data, FULL_COLLECTION);
        isolate.set_slot(calls_back);
    }

    pub(crate) fn of(isolate: &v8::Isolate) -> Rc<Self> {
        let calls_back = isolate.get_slot::<CallsBack>();
        let calls_back = calls_back.expect("every isolate of ours has it");
        calls_back.0.clone()
    }

    /// The isolate was made before the program came that has this slot.
    pub(crate) fn are_of(&self, slot: usize) {
        mappings::are_of(slot, self.counted.get());
    }

    /// Whether most of that for functions can be for some that are gone. What a collection costs stays in proportion to what the program has made.
    pub(crate) fn is_worth_a_collection(&self) -> bool {
        let left = self.left.get();
        self.functions.get().saturating_sub(left) >= left.max(worth())
    }

    /// How many segments each has open.
    fn open(&self) -> [usize; TABLES] {
        self.free_bytes.map(|(free, bytes)| {
            // SAFETY: the isolate is there, see `looks`. V8 writes this number as a whole word, see `find`.
            let free = unsafe { free.as_ref() }.load(Ordering::Relaxed);
            (bytes - free.min(bytes)) / SEGMENT_BYTES
        })
    }

    /// Only while the isolate is there, and on its thread.
    fn looks(&self) {
        let open = self.open();
        self.functions.set(open[0]);
        // Each that is open, and what is closed behind it.
        let is = 2 * open.iter().sum::<usize>();
        mappings::changes_for(heap::slot(), self.counted.replace(is), is);
    }

    /// The same after a full collection of `isolate`, the one these are of.
    pub(crate) fn looks_at_what_is_left(&self, _isolate: &v8::Isolate) {
        self.looks();
        self.left.set(self.functions.get());
    }
}

fn worth() -> usize {
    #[cfg(all(test, feature = "ptrcomp"))]
    return tests::WORTH_HERE.load(Ordering::Relaxed);
    #[cfg(not(all(test, feature = "ptrcomp")))]
    WORTH
}

impl Drop for Tables {
    fn drop(&mut self) {
        mappings::go(self.counted.get());
    }
}

/// V8 calls this before each collection, but for one that we begin inside of such a callback. The look before the outer one covers that.
unsafe extern "C" fn looks(
    _: v8::UnsafeRawIsolatePtr,
    _: v8::GCType,
    _: v8::GCCallbackFlags,
    table: *mut c_void,
) {
    // SAFETY: that of `watch`. `CallsBack` has it, and takes this callback away before it lets go. V8 calls this on the isolate's own thread.
    unsafe { &*table.cast::<Tables>() }.looks();
}

/// V8 calls this after each full one.
unsafe extern "C" fn looks_at_what_is_left(
    isolate: v8::UnsafeRawIsolatePtr,
    _: v8::GCType,
    _: v8::GCCallbackFlags,
    table: *mut c_void,
) {
    // SAFETY: V8 calls this for an isolate that is there, on its own thread.
    let isolate = unsafe { v8::Isolate::from_raw_isolate_ptr(isolate) };
    // SAFETY: as in `looks`.
    unsafe { &*table.cast::<Tables>() }.looks_at_what_is_left(&isolate);
    #[cfg(all(test, feature = "ptrcomp"))]
    tests::FULL_ONES.fetch_add(1, Ordering::Relaxed);
}

/// # Safety
///
/// `isolate` is there, and no program has run in it. What comes back is good for as long as it is there.
unsafe fn free_bytes(
    isolate: v8::UnsafeRawIsolatePtr,
) -> Option<[(NonNull<AtomicUsize>, usize); TABLES]> {
    /// The tables are fields of `IsolateData` in `src/execution/isolate-data.h`, and that is what an isolate begins with. Before them are the
    /// `ThreadLocalTop` and more. In words.
    const MOST_BEFORE: usize = 1024;
    /// How many words before the one for functions the others begin. A table has four: `SegmentedTableBase` in `src/sandbox/segmented-table.h`. Right
    /// before it is the one for C++ halves, and before that the address of one that isolates share, and the one for buffers.
    #[cfg(feature = "ptrcomp")]
    const OTHERS_ARE_BEFORE: [usize; 2] = [9, 4];
    /// Where the one for functions is, once somebody has looked: at the same place in each isolate.
    static PLACE: OnceLock<Option<usize>> = OnceLock::new();

    // SAFETY: only asks where the table begins.
    let first = unsafe { first_place(isolate) };
    // SAFETY: an isolate has the same size as its address.
    let start: *const *const usize = unsafe { std::mem::transmute(isolate) };
    let word = |i: usize| start.wrapping_add(i);
    // SAFETY: `IsolateData` is far larger than `MOST_BEFORE` words: `RootsTable` and the tables of builtins come after these. Nobody else
    // writes there while the isolate is made.
    let is_there = |i: &usize| unsafe { word(*i).read() }.addr() == first;
    let place = (*PLACE.get_or_init(|| (0..MOST_BEFORE).find(is_there))).filter(is_there)?;
    let table = |place: usize, bytes: usize| {
        // SAFETY: a table begins with the address of its first place and that of its `VirtualAddressSubspace`. It is there as
        // long as the isolate, and nobody makes a function or a buffer now. That the others are where we look rests on the version of V8, which
        // `find` compares when this is built.
        let free = unsafe { find(word(place).cast(), bytes) };
        free.map(|free| (NonNull::from(free), bytes))
    };
    Some([
        table(place, TABLE_BYTES)?,
        #[cfg(feature = "ptrcomp")]
        table(place.checked_sub(OTHERS_ARE_BEFORE[0])?, OTHER_TABLE_BYTES)?,
        #[cfg(feature = "ptrcomp")]
        table(place.checked_sub(OTHERS_ARE_BEFORE[1])?, OTHER_TABLE_BYTES)?,
    ])
}

#[cfg(all(test, feature = "ptrcomp"))]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::run::tests::{evaluate, is_alone, running, with_webassembly, with_webassembly_in};

    pub(super) static WORTH_HERE: AtomicUsize = AtomicUsize::new(WORTH);
    /// How many full collections there were, in all isolates.
    pub(super) static FULL_ONES: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn a_collection_is_worth_it_when_most_can_be_garbage() {
        let is_worth_it = |left: usize, open: usize| {
            let table = Tables {
                isolate: v8::UnsafeRawIsolatePtr::null(),
                free_bytes: [(NonNull::dangling(), 0); TABLES],
                counted: Cell::new(0),
                functions: Cell::new(open),
                left: Cell::new(left),
            };
            table.is_worth_a_collection()
        };
        assert!(!is_worth_it(3, WORTH + 2));
        assert!(is_worth_it(3, WORTH + 3));
        // A program that needs many is not asked again for a few more.
        assert!(!is_worth_it(2000, 3999));
        assert!(is_worth_it(2000, 4000));
        assert!(!is_worth_it(2000, 10));
    }

    /// Each function has a place of its own. They stay in `kept`, if it is there.
    const MANY: &str = "
        const many = (rounds, kept) => {
            for (let i = 0; i < rounds; i++) {
                // With `i` it is another source each time. Else V8 gives the functions the places of the last round.
                const all = (0, eval)(`() => [${'() => 1,'.repeat(4096)}${i}]`)();
                kept?.push(all);
            }
        };
        const all = [];
        0";

    /// If V8 keeps the number elsewhere, nobody would be told.
    #[test]
    fn each_open_segment_counts_for_as_many_mappings_as_it_can_leave() {
        if !is_alone(
            "isolate_tables::tests::each_open_segment_counts_for_as_many_mappings_as_it_can_leave",
        ) {
            return;
        }
        with_webassembly(|scope, _| {
            let table = Tables::of(scope);
            evaluate(scope, MANY);
            scope.low_memory_notification();
            let before = table.open()[0];
            assert!((1..=6).contains(&before), "{before}");
            assert_eq!(table.functions.get(), before);

            evaluate(scope, "many(20, all); 0");
            scope.low_memory_notification();
            let theirs = 20 * 4096 * PLACE_BYTES / SEGMENT_BYTES;
            let full = table.open()[0];
            assert!(
                (before + theirs..=before + theirs + 1).contains(&full),
                "{full}"
            );
            assert!(table.counted.get() > 2 * full);
            assert_eq!(table.left.get(), full);

            // One function of every second round stays, each in a segment of its own.
            evaluate(
                scope,
                "all.forEach((some, i) => { all[i] = i % 2 && some[1000]; }); 0",
            );
            scope.low_memory_notification();
            let holes = table.open()[0];
            assert!((10..10 + before + 2).contains(&holes), "{holes} of {full}");
            assert!((2 * holes + 1..2 * full).contains(&table.counted.get()));
            #[cfg(target_os = "linux")]
            {
                // SAFETY: only asks where the table begins, and the isolate is there.
                let start = unsafe { first_place(scope.as_raw_isolate_ptr()) };
                let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
                let inside = maps.lines().filter(|line| {
                    let from = usize::from_str_radix(line.split_once('-').unwrap().0, 16).unwrap();
                    // Not the first segment, which can only be read and is always there, and not what is behind it.
                    (start + SEGMENT_BYTES + 1..start + TABLE_BYTES).contains(&from)
                });
                let there = inside.count();
                assert!((10..=2 * holes).contains(&there), "{there} for {holes}");
            }
        });
    }

    #[test]
    fn the_places_of_buffers_and_of_objects_with_a_c_plus_plus_half_count_too() {
        if !is_alone(
            "isolate_tables::tests::the_places_of_buffers_and_of_objects_with_a_c_plus_plus_half_count_too",
        ) {
            return;
        }
        with_webassembly(|scope, _| {
            let table = Tables::of(scope);
            // Each has a place of 8 bytes.
            const N: usize = 100_000;
            const SEGMENTS: usize = N * 8 / SEGMENT_BYTES;
            evaluate(scope, "const kept = []; 0");
            scope.low_memory_notification();
            for (i, make) in [(1, "new ArrayBuffer(0)"), (2, "new Temporal.Duration(1)")] {
                let (before, counted) = (table.open()[i], table.counted.get());
                evaluate(
                    scope,
                    &format!("for (let i = 0; i < {N}; i++) kept.push({make}); 0"),
                );
                scope.low_memory_notification();
                let more = table.open()[i] - before;
                assert!(
                    (SEGMENTS - 1..=SEGMENTS + 3).contains(&more),
                    "{make}: {more}"
                );
                assert!(table.counted.get() >= counted + 2 * more, "{make}");
            }
        });
    }

    /// Between two collections only the heap says how many can be new, see `for_steps` in `mappings`.
    #[test]
    fn a_new_function_takes_some_of_the_heap() {
        if !is_alone("isolate_tables::tests::a_new_function_takes_some_of_the_heap") {
            return;
        }
        // The first is the smallest we know: nobody calls it, and it has no object of its own yet.
        for (before, one, after) in [
            ("if (globalThis.no) return {", "a(){},", "}"),
            ("if (globalThis.no) return [", "()=>1,", "]"),
            ("return [", "()=>1,", "]"),
        ] {
            with_webassembly(|scope, _| {
                evaluate(scope, "const kept = []; 0");
                scope.low_memory_notification();
                let table = Tables::of(scope);
                let used = |scope: &mut v8::Isolate| scope.get_heap_statistics().used_heap_size();
                let (open, was) = (table.open()[0], used(scope));
                const SEGMENTS: usize = 40;
                let each = SEGMENT_BYTES / PLACE_BYTES;
                // A text of its own for each, or they share theirs.
                evaluate(
                    scope,
                    &format!(
                        "for (let i = 0; i < {SEGMENTS}; i++) {{
                           const f = (0, eval)(`() => {{ /*${{i}}*/ {before}${{'{one}'.repeat({each})}}{after} }}`);
                           f(); kept.push(f)
                         }} 0"
                    ),
                );
                let more = table.open()[0] - open;
                assert!(
                    (SEGMENTS - 1..=SEGMENTS + 2).contains(&more),
                    "{one}: {more}"
                );
                let bytes = (used(scope) - was) / (SEGMENTS * each);
                assert!(bytes >= mappings::SMALLEST_FUNCTION, "{one}: {bytes}");
            });
        }
    }

    /// Those of an isolate that nobody else keeps go before it does, and V8 calls for them no more.
    #[test]
    fn an_isolate_that_goes_does_not_ask_for_its_tables() {
        if !is_alone("isolate_tables::tests::an_isolate_that_goes_does_not_ask_for_its_tables") {
            return;
        }
        let mut isolate = crate::counts::isolate(v8::CreateParams::default());
        let before = FULL_ONES.load(Ordering::Relaxed);
        isolate.low_memory_notification();
        let asked = FULL_ONES.load(Ordering::Relaxed);
        assert!(asked > before);
        let left = Rc::downgrade(&Tables::of(&isolate));
        assert!(isolate.remove_slot::<CallsBack>().is_some());
        assert!(left.upgrade().is_none());
        isolate.low_memory_notification();
        assert_eq!(FULL_ONES.load(Ordering::Relaxed), asked);
    }

    /// The steps of its heap count for less as soon as V8 closes them.
    #[test]
    fn an_isolate_that_goes_counts_what_came_since_the_last_look() {
        if !is_alone(
            "isolate_tables::tests::an_isolate_that_goes_counts_what_came_since_the_last_look",
        ) {
            return;
        }
        let mut its = None;
        with_webassembly(|scope, _| {
            evaluate(scope, MANY);
            evaluate(scope, "globalThis.all = []; many(10, all); 0");
            let tables = Tables::of(scope);
            // Nobody has looked meanwhile.
            tables.counted.set(0);
            let open = tables.open().iter().sum::<usize>();
            its = Some((tables, open));
        });
        let (tables, open) = its.unwrap();
        assert!(open > 10, "{open}");
        assert_eq!(tables.counted.get(), 2 * open);
    }

    /// V8 would not, as long as there is room on the heap.
    #[test]
    fn a_program_with_many_functions_that_are_gone_is_made_to_collect() {
        if !is_alone(
            "isolate_tables::tests::a_program_with_many_functions_that_are_gone_is_made_to_collect",
        ) {
            return;
        }
        let full_ones = |worth: usize, longest: u64| {
            WORTH_HERE.store(worth, Ordering::Relaxed);
            let before = FULL_ONES.load(Ordering::Relaxed);
            let (running, _hears) = running(1);
            running.control.garbage.took(Duration::from_millis(longest));
            with_webassembly_in(&running, |scope, _| {
                evaluate(scope, MANY);
                evaluate(scope, "many(60); 0");
            });
            FULL_ONES.load(Ordering::Relaxed) - before
        };
        // The system allows enough.
        assert_eq!(full_ones(8, 0), 0);
        mappings::no_more_fit();
        assert_eq!(full_ones(WORTH, 0), 0);
        let asked = full_ones(8, 0);
        assert!((1..50).contains(&asked), "{asked}");
        // A program whose collections take long is asked for none.
        assert_eq!(full_ones(8, 1000), 0);
    }
}
