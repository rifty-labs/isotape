//! How many mappings V8's table of functions can have in an isolate.
//!
//! V8 has such a table for each isolate, with a place for the machine code of each function. It opens it in segments of 64 KiB, each right behind
//! one that is open, and the system joins the two: what V8 opens never makes a mapping more. But only a full collection gives places back.
//! It closes each segment with nothing left in it, and then each that stays can have closed ones on both sides.
//!
//! So a full collection can leave two mappings for each segment that is open when it begins. We [look](FunctionTable::looks) before each collection, also
//! the small ones: a program could open many between two full ones. What it has opened since the last look is covered by the steps
//! of its heap, see [`mappings`]: its new functions are still there.
//!
//! V8 does not begin a full collection because the table grows. So one program could come to have thousands of segments for functions that are
//! long gone, and all others would pay for that. We ask for one, see [`FunctionTable::is_worth_a_collection`].

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::isolate::FULL_COLLECTION;
use crate::mappings;
use crate::wasm_places::table::{SEGMENT_BYTES, find};

/// `kJSDispatchTableEntrySize` in V8's `src/common/globals.h`: what the table has for each function.
const PLACE_BYTES: usize = if cfg!(target_arch = "x86_64") { 32 } else { 16 };
/// `kJSDispatchTableReservationSize` there.
const TABLE_BYTES: usize = PLACE_BYTES * (16 << 20);

unsafe extern "C" {
    /// `v8::internal::ExternalReference::js_dispatch_table_address(Isolate*)`, an object of one address: where the table of this isolate begins.
    #[link_name = "_ZN2v88internal17ExternalReference25js_dispatch_table_addressEPNS0_7IsolateE"]
    fn first_place(isolate: v8::UnsafeRawIsolatePtr) -> usize;
}

/// One million functions on x64 and two on arm64. A program needs about half a second to make one million.
const WORTH: usize = 512;

/// Goes after its isolate: only then the mappings are gone.
pub(crate) struct FunctionTable {
    /// How many bytes of the table are not open. In an object of V8's that is there as long as the isolate.
    free_bytes: NonNull<AtomicUsize>,
    /// How many mappings it counts for: two for each segment that was open at the last look.
    counted: Cell<usize>,
    /// What it counted for after the last full collection.
    left: Cell<usize>,
}

impl FunctionTable {
    /// Counts for `isolate` from now on. Once, when it is made.
    pub(crate) fn watch(isolate: &mut v8::OwnedIsolate) {
        // SAFETY: the isolate is there, and nothing has run in it yet.
        let Some(free_bytes) = (unsafe { free_bytes(isolate.as_raw_isolate_ptr()) }) else {
            crate::engine::die(
                "this build of V8 does not say how much of its table of functions is open, so programs could take all mappings \
                 that the system allows, and that would end the process; build isotape with the V8 that `.cargo/config.toml` in its \
                 repository names",
            )
        };
        let table = Rc::new(Self {
            free_bytes: free_bytes.into(),
            counted: Cell::new(0),
            left: Cell::new(0),
        });
        table.looks();
        table.left.set(table.counted.get());
        let data = Rc::as_ptr(&table).cast_mut().cast();
        isolate.add_gc_prologue_callback(looks, data, v8::GCType::kGCTypeAll);
        isolate.add_gc_epilogue_callback(looks_at_what_is_left, data, FULL_COLLECTION);
        isolate.set_slot(table);
    }

    /// Whoever has the isolate drops this after it.
    pub(crate) fn of(isolate: &v8::Isolate) -> Rc<Self> {
        let table = isolate.get_slot::<Rc<Self>>();
        table.expect("every isolate of ours has it").clone()
    }

    /// Whether most of it can be for functions that are gone. What a collection costs stays in proportion to what the program has made.
    pub(crate) fn is_worth_a_collection(&self) -> bool {
        let left = self.left.get();
        self.counted.get() - left.min(self.counted.get()) >= left.max(2 * worth())
    }

    fn open(&self) -> usize {
        // SAFETY: the isolate is there, see `looks`. V8 writes this number as a whole word, see `find`.
        let free = unsafe { self.free_bytes.as_ref() }.load(Ordering::Relaxed);
        (TABLE_BYTES - free.min(TABLE_BYTES)) / SEGMENT_BYTES
    }

    /// Only while the isolate is there, and on its thread.
    fn looks(&self) {
        // Each that is open, and what is closed behind it.
        let is = 2 * self.open();
        mappings::changes(self.counted.replace(is), is);
    }
}

fn worth() -> usize {
    #[cfg(all(test, feature = "ptrcomp"))]
    return tests::WORTH_HERE.load(Ordering::Relaxed);
    #[cfg(not(all(test, feature = "ptrcomp")))]
    WORTH
}

impl Drop for FunctionTable {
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
    // SAFETY: that of `watch`. The isolate has it in a slot, and V8 calls this on the isolate's own thread.
    unsafe { &*table.cast::<FunctionTable>() }.looks();
}

/// V8 calls this after each full one.
unsafe extern "C" fn looks_at_what_is_left(
    _: v8::UnsafeRawIsolatePtr,
    _: v8::GCType,
    _: v8::GCCallbackFlags,
    table: *mut c_void,
) {
    // SAFETY: as in `looks`.
    let table = unsafe { &*table.cast::<FunctionTable>() };
    table.looks();
    table.left.set(table.counted.get());
    #[cfg(all(test, feature = "ptrcomp"))]
    tests::FULL_ONES.fetch_add(1, Ordering::Relaxed);
}

/// # Safety
///
/// `isolate` is there for as long as `'a`, and no program has run in it.
unsafe fn free_bytes<'a>(isolate: v8::UnsafeRawIsolatePtr) -> Option<&'a AtomicUsize> {
    /// The table is a field of `IsolateData` in `src/execution/isolate-data.h`, and that is what an isolate begins with. Before it are the
    /// `ThreadLocalTop` and the tables for other things. In words.
    const MOST_BEFORE: usize = 1024;
    /// Where it is, once somebody has looked: at the same place in each isolate.
    static PLACE: OnceLock<Option<usize>> = OnceLock::new();

    // SAFETY: only asks where the table begins.
    let first = unsafe { first_place(isolate) };
    // SAFETY: an isolate has the same size as its address.
    let start: *const *const usize = unsafe { std::mem::transmute(isolate) };
    let word = |i: usize| start.wrapping_add(i);
    // SAFETY: `IsolateData` is far larger than `MOST_BEFORE` words: `RootsTable` and the tables of builtins come after this one. Nobody else
    // writes there while the isolate is made.
    let is_there = |i: &usize| unsafe { word(*i).read() }.addr() == first;
    let place = (*PLACE.get_or_init(|| (0..MOST_BEFORE).find(is_there))).filter(is_there)?;
    // SAFETY: the table begins with this address and that of its `VirtualAddressSubspace`, see `src/sandbox/segmented-table.h`. It is there as
    // long as the isolate, and nobody makes a function now.
    unsafe { find(word(place).cast(), TABLE_BYTES) }
}

#[cfg(all(test, feature = "ptrcomp"))]
mod tests {
    use super::*;
    use crate::run::tests::{evaluate, is_alone, with_webassembly};

    pub(super) static WORTH_HERE: AtomicUsize = AtomicUsize::new(WORTH);
    /// How many full collections there were, in all isolates.
    pub(super) static FULL_ONES: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn a_collection_is_worth_it_when_most_can_be_garbage() {
        let is_worth_it = |left: usize, open: usize| {
            let table = FunctionTable {
                free_bytes: NonNull::dangling(),
                counted: Cell::new(0),
                left: Cell::new(2 * left),
            };
            table.counted.set(2 * open);
            let is = table.is_worth_a_collection();
            table.counted.set(0);
            is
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
            "function_table::tests::each_open_segment_counts_for_as_many_mappings_as_it_can_leave",
        ) {
            return;
        }
        with_webassembly(|scope, _| {
            let table = FunctionTable::of(scope);
            evaluate(scope, MANY);
            scope.low_memory_notification();
            let before = table.open();
            assert!((1..=6).contains(&before), "{before}");
            assert_eq!(table.counted.get(), 2 * before);

            evaluate(scope, "many(20, all); 0");
            scope.low_memory_notification();
            let theirs = 20 * 4096 * PLACE_BYTES / SEGMENT_BYTES;
            let full = table.open();
            assert!(
                (before + theirs..=before + theirs + 1).contains(&full),
                "{full}"
            );
            assert_eq!(table.counted.get(), 2 * full);
            assert_eq!(table.left.get(), 2 * full);

            // One function of every second round stays, each in a segment of its own.
            evaluate(
                scope,
                "all.forEach((some, i) => { all[i] = i % 2 && some[1000]; }); 0",
            );
            scope.low_memory_notification();
            let holes = table.open();
            assert!((10..10 + before + 2).contains(&holes), "{holes} of {full}");
            assert_eq!(table.counted.get(), 2 * holes);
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

    /// V8 would not, as long as there is room on the heap.
    #[test]
    fn a_program_with_many_functions_that_are_gone_is_made_to_collect() {
        if !is_alone(
            "function_table::tests::a_program_with_many_functions_that_are_gone_is_made_to_collect",
        ) {
            return;
        }
        let full_ones = |worth: usize| {
            WORTH_HERE.store(worth, Ordering::Relaxed);
            let before = FULL_ONES.load(Ordering::Relaxed);
            with_webassembly(|scope, _| {
                evaluate(scope, MANY);
                evaluate(scope, "many(60); 0");
            });
            FULL_ONES.load(Ordering::Relaxed) - before
        };
        assert_eq!(full_ones(WORTH), 0);
        let asked = full_ones(8);
        assert!((1..50).contains(&asked), "{asked}");
    }
}
