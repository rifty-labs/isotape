//! The `ArrayBuffer` allocator: counts what a program holds and refuses what goes over. After
//! a refusal V8 collects garbage and asks again; if that does not help, the program gets a
//! `RangeError`.

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::addresses::{self, OfAState, Taken};
use crate::malloc;
use crate::pages::{MAX_BUFFERS, MAX_RESERVED};

// V8 can be built to keep small typed arrays on its heap and to move them out when a program
// asks for `.buffer`. If the allocator refuses then, V8 gives up on the isolate instead of
// throwing. This build of V8 does not do that; with one that does, small requests must always
// be granted.
const _: () = assert!(v8::TYPED_ARRAY_MAX_SIZE_IN_HEAP == 0);

/// The most one buffer can hold. V8's own `malloc` did not go further when all buffers came from it, and docs/api.md promises no more.
const LARGEST_BUFFER: usize = 2032 * 1024 * 1024;

pub(crate) struct Budget {
    limit: usize,
    used: AtomicUsize,
    /// All that was given back so far. Beside `used`, which is written then anyway.
    let_go: AtomicUsize,
    refusal: Refusal,
    taken: Taken,
    /// Buffers in pages of their own, and the addresses reserved for them. See `pages`.
    paged_buffers: AtomicUsize,
    addresses: AtomicUsize,
    /// Whether there ever was one, also if it is gone.
    had_paged_buffer: AtomicBool,
    /// Addresses for machine code of WebAssembly that were reserved while the program ran and not given back
    /// yet. See `pages`, which changes these two under a lock.
    pub(crate) code: AtomicUsize,
    pub(crate) is_gone: AtomicBool,
    /// Whether V8 gets zeros also where it does not ask for them. Only the isolate's own thread changes it.
    gives_zeros: AtomicBool,
}

/// How far V8 is with a request for memory that was refused, one of the values below. Only the
/// isolate's own thread asks, so it is atomic only for `Sync`.
#[derive(Default)]
pub(crate) struct Refusal(AtomicU8);

/// The last request was granted, or refused for good, or V8 has collected garbage since.
const NONE: u8 = 0;
/// V8 collects garbage and asks again, perhaps several times.
const RETRYING: u8 = 1;
/// V8 has said that it will collect garbage for the last time. The next request is the last.
const LAST_TRY: u8 = 2;

impl Refusal {
    /// V8 announces its last collection of garbage. Whether that is for a request that was
    /// refused, rather than for the heap. True once per refusal: what V8 announces while it
    /// is at it is about the heap again.
    pub(crate) fn is_last_try(&self) -> bool {
        self.0
            .compare_exchange(RETRYING, LAST_TRY, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }

    /// V8 collects garbage. What it announces next is about a refused request only if that is refused once
    /// more: V8 asks after each collection, and announces the last one right after a refusal. When the heap
    /// is full, a collection comes in between. So a request V8 has given up can not be taken for one it is at.
    /// Returns whether that is for a request that was refused.
    pub(crate) fn collecting(&self) -> bool {
        self.0
            .compare_exchange(RETRYING, NONE, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }

    /// V8 announces its last collection of garbage, and that is for a request that was not refused here.
    pub(crate) fn last_try(&self) {
        self.0.store(LAST_TRY, Ordering::Relaxed);
    }

    /// The request that V8 announced its last collection for is over, whether it came here or not.
    pub(crate) fn last_try_is_over(&self) {
        let _ = self
            .0
            .compare_exchange(LAST_TRY, NONE, Ordering::Relaxed, Ordering::Relaxed);
    }

    /// The request that comes now is the last.
    pub(crate) fn is_last(&self) -> bool {
        self.0.load(Ordering::Relaxed) == LAST_TRY
    }

    pub(crate) fn granted(&self) {
        self.0.store(NONE, Ordering::Relaxed);
    }

    /// V8 will collect garbage and ask again unless this was the last try.
    pub(crate) fn refused(&self) {
        let next = if self.is_last() { NONE } else { RETRYING };
        self.0.store(next, Ordering::Relaxed);
    }
}

impl Budget {
    pub(crate) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            used: AtomicUsize::new(0),
            let_go: AtomicUsize::new(0),
            refusal: Refusal::default(),
            taken: Taken::default(),
            paged_buffers: AtomicUsize::new(0),
            addresses: AtomicUsize::new(0),
            had_paged_buffer: AtomicBool::new(false),
            code: AtomicUsize::new(0),
            is_gone: AtomicBool::new(false),
            gives_zeros: AtomicBool::new(true),
        })
    }

    /// For a program that is not [among strangers](crate::Program::among_strangers): all that was in this process before
    /// is of its own tenant, or of the worker itself. So V8 may get memory as it is where it asks for some that it fills.
    pub(crate) fn leave_out_zeros(&self) {
        self.gives_zeros.store(false, Ordering::Relaxed);
    }

    /// For memory that `body` asks V8 for and that we fill, or give back unread. No code of the program may run in
    /// `body`: what V8 asks for there has no zeros either.
    pub(crate) fn without_zeros<R>(&self, body: impl FnOnce() -> R) -> R {
        let before = self.gives_zeros.load(Ordering::Relaxed);
        self.gives_zeros.store(false, Ordering::Relaxed);
        let result = body();
        self.gives_zeros.store(before, Ordering::Relaxed);
        result
    }

    /// See [`Refusal::is_last_try`].
    pub(crate) fn is_last_try(&self) -> bool {
        self.refusal.is_last_try()
    }

    pub(crate) fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }

    /// How many bytes of buffers the program has given back since it began.
    pub(crate) fn let_go(&self) -> usize {
        self.let_go.load(Ordering::Relaxed)
    }

    /// For a buffer that does not come from the allocator. `None` if it goes over the limit. V8 has not asked,
    /// so it will not ask again: whoever needs that asks V8 for a buffer first.
    pub(crate) fn hold(self: &Arc<Self>, len: usize) -> Option<Held> {
        add_up_to(&self.used, len, self.limit).then(|| Held {
            budget: self.clone(),
            len,
            has_a_mapping: false,
        })
    }

    /// [`hold`](Self::hold), for bytes that a program has in place of a buffer that `give_back` frees. If that was a large one, the bytes
    /// keep its place among the large buffers of the program until they go, so that they count as if they had been copied into it.
    pub(crate) fn hold_in_place_of(
        self: &Arc<Self>,
        len: usize,
        give_back: impl FnOnce(),
    ) -> Option<Held> {
        let has_a_mapping = addresses::keeping_a_mapping(give_back);
        let Some(mut held) = self.hold(len) else {
            if has_a_mapping {
                addresses::is_unmapped(&self.taken);
            }
            return None;
        };
        held.has_a_mapping = has_a_mapping;
        Some(held)
    }

    fn reserve(&self, len: usize) -> bool {
        if len > LARGEST_BUFFER {
            self.refused();
            return false;
        }
        self.charge(len)
    }

    /// Counts `len` bytes more, or refuses them.
    pub(crate) fn charge(&self, len: usize) -> bool {
        // Buffers are freed on V8's own threads, so the count is atomic. It guards no other
        // memory, so relaxed ordering is enough.
        let granted = add_up_to(&self.used, len, self.limit);
        if granted {
            self.refusal.granted();
        } else {
            self.refused();
        }
        granted
    }

    /// A request was refused. V8 may collect garbage and ask again, unless this was the last try.
    pub(crate) fn refused(&self) {
        self.refusal.refused();
    }

    /// See [`Refusal::collecting`].
    pub(crate) fn collecting(&self) -> bool {
        self.refusal.collecting()
    }

    pub(crate) fn release(&self, len: usize) {
        self.used.fetch_sub(len, Ordering::Relaxed);
        self.let_go.fetch_add(len, Ordering::Relaxed);
    }

    /// Counts one more buffer in pages of its own, with `len` addresses.
    pub(crate) fn reserve_addresses(&self, len: usize) -> bool {
        if !add_up_to(&self.paged_buffers, 1, MAX_BUFFERS) {
            return false;
        }
        let granted = add_up_to(&self.addresses, len, MAX_RESERVED);
        if granted {
            self.had_paged_buffer.store(true, Ordering::Relaxed);
        } else {
            self.paged_buffers.fetch_sub(1, Ordering::Relaxed);
        }
        granted
    }

    pub(crate) fn had_paged_buffer(&self) -> bool {
        self.had_paged_buffer.load(Ordering::Relaxed)
    }

    pub(crate) fn release_addresses(&self, len: usize) {
        self.paged_buffers.fetch_sub(1, Ordering::Relaxed);
        self.addresses.fetch_sub(len, Ordering::Relaxed);
    }

    /// Memory for a buffer, or null.
    fn allocate(&self, len: usize, is_zeroed: bool) -> *mut c_void {
        let is_last = self.refusal.is_last();
        if !self.reserve(len) {
            return ptr::null_mut();
        }
        // The budget counts it.
        let data = malloc::uncounted(|| addresses::allocate(&self.taken, len.max(1), is_zeroed));
        if data.is_null() {
            self.used.fetch_sub(len, Ordering::Relaxed);
            // V8 does the same as if it was over the limit.
            if !is_last {
                self.refused();
            }
        }
        data
    }
}

/// Bytes of a [`Budget`] that a program has until this goes, on any thread.
pub(crate) struct Held {
    budget: Arc<Budget>,
    len: usize,
    /// See [`Budget::hold_in_place_of`].
    has_a_mapping: bool,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.budget.release(self.len);
        if self.has_a_mapping {
            addresses::is_unmapped(&self.budget.taken);
        }
    }
}

/// Adds `more` to `count` unless that would pass `limit`. Whether it did.
fn add_up_to(count: &AtomicUsize, more: usize, limit: usize) -> bool {
    count
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
            count.checked_add(more).filter(|total| *total <= limit)
        })
        .is_ok()
}

/// An allocator for one isolate that writes down what buffers there are, freed ones too.
pub(crate) fn measuring(measured: Arc<Measured>) -> v8::UniqueRef<v8::Allocator> {
    unsafe extern "C" fn allocate(measured: &Measured, len: usize) -> *mut c_void {
        let data = measured.budget.allocate(len, true);
        if !data.is_null() {
            let mut buffers = (measured.buffers.lock()).unwrap_or_else(PoisonError::into_inner);
            buffers.add(len);
        }
        data
    }
    unsafe extern "C" fn free(measured: &Measured, data: *mut c_void, len: usize) {
        // SAFETY: as in `bounded`.
        unsafe { free_of(&measured.budget, data, len) };
    }
    unsafe extern "C" fn drop_handle(measured: *const Measured) {
        // SAFETY: as in `bounded`.
        unsafe { drop(Arc::from_raw(measured)) };
    }

    static VTABLE: v8::RustAllocatorVtable<Measured> = v8::RustAllocatorVtable {
        allocate,
        allocate_uninitialized: allocate,
        free,
        drop: drop_handle,
        max_allocation_size: None,
    };

    // SAFETY: as in `bounded`, with a `Measured`.
    unsafe { v8::new_rust_allocator(Arc::into_raw(measured), &VTABLE) }
}

pub(crate) struct Measured {
    pub(crate) budget: Arc<Budget>,
    pub(crate) buffers: Mutex<OfAState>,
}

/// # Safety
///
/// `data` came from [`Budget::allocate`] of the same one for `len`, is not null, and nobody uses it any more.
unsafe fn free_of(budget: &Budget, data: *mut c_void, len: usize) {
    // SAFETY: the caller's word.
    unsafe { addresses::free(&budget.taken, data, len.max(1)) };
    budget.release(len);
}

/// An allocator for one isolate, bounded by `budget`.
pub(crate) fn bounded(budget: Arc<Budget>) -> v8::UniqueRef<v8::Allocator> {
    unsafe extern "C" fn allocate(budget: &Budget, len: usize) -> *mut c_void {
        budget.allocate(len, true)
    }
    unsafe extern "C" fn allocate_uninitialized(budget: &Budget, len: usize) -> *mut c_void {
        // V8 fills these itself before the program can read them, and we have found no place where it leaves a gap. If a
        // later one does, a program would read there what the process had in this memory before. That is its own
        // tenant's, unless tenants share the process: then the zeros are worth their time.
        // Whoever else asked fills it before anybody reads it, or gives it back unread.
        budget.allocate(len, budget.gives_zeros.load(Ordering::Relaxed))
    }
    unsafe extern "C" fn free(budget: &Budget, data: *mut c_void, len: usize) {
        // SAFETY: V8 passes back exactly what `allocate*` returned, once, with its length.
        unsafe { free_of(budget, data, len) };
    }
    unsafe extern "C" fn drop_handle(budget: *const Budget) {
        // SAFETY: the pointer came from `Arc::into_raw` below; V8 drops its handle once,
        // after the last buffer that came from this allocator is freed.
        unsafe { drop(Arc::from_raw(budget)) };
    }

    static VTABLE: v8::RustAllocatorVtable<Budget> = v8::RustAllocatorVtable {
        allocate,
        allocate_uninitialized,
        free,
        drop: drop_handle,
        max_allocation_size: None,
    };

    // SAFETY: the handle is a live `Budget` whose reference count V8's allocator now holds,
    // and every function in the table takes a `Budget`.
    unsafe { v8::new_rust_allocator(Arc::into_raw(budget), &VTABLE) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::counts;
    use crate::isolate::{Blank, RunIsolate, watched};
    use crate::program::Program;
    use crate::run::tests::{is_alone, on_a_thread, running};
    use std::sync::mpsc;

    /// Whether V8 gets bytes that were in a buffer before, where it asks for one that it means to fill: a small one, and
    /// one of many pages. For far larger ones the system is asked each time, so there is nothing to find.
    ///
    /// It finds none either if others in this process take the blocks that were freed here, or free many of their own:
    /// of the empty ones V8's `malloc` keeps 16 for all threads, and gives the others back to the system.
    fn has_old_bytes(scope: &mut v8::PinScope<'_, '_>) -> [bool; 2] {
        [64, 100_000].map(|len| {
            let fill = |_| {
                let store = v8::ArrayBuffer::new_backing_store(scope, len);
                store.iter().for_each(|byte| byte.set(0xaa));
                store
            };
            let mut filled: Vec<_> = (0..9).map(fill).collect();
            // It stays, else the memory of the others could go back to the system.
            let _last = filled.pop();
            drop(filled);
            let or_none = v8::BackingStoreOnFailureMode::ReturnNull;
            // SAFETY: only `memcmp` below reads them. For C a byte that nobody has written has some value.
            let again = |_| unsafe {
                v8::ArrayBuffer::new_backing_store_uninitialized(scope, len, or_none).unwrap()
            };
            let stores: Vec<_> = (0..8).map(again).collect();
            let zeros = vec![0_u8; len];
            stores.iter().any(|store| {
                let data = store.data().unwrap().as_ptr();
                // SAFETY: both have `len` bytes.
                unsafe { libc::memcmp(data, zeros.as_ptr().cast(), len) != 0 }
            })
        })
    }

    /// If V8 ever left a gap in a buffer it means to fill, its program would read there what a neighbour had.
    #[test]
    fn v8_gets_old_bytes_only_for_a_program_alone_in_its_process() {
        if !is_alone("allocator::tests::v8_gets_old_bytes_only_for_a_program_alone_in_its_process")
        {
            return;
        }
        let cases = [(false, false), (false, true), (true, false), (true, true)];
        let (says, said) = mpsc::channel();
        // One after another on the same thread. An isolate that goes on another one frees so many blocks that nothing old may
        // be left between two steps of `has_old_bytes`.
        on_a_thread(move |_| {
            for (is_ahead, is_shared) in cases {
                let (running, _hears) = running(0);
                let mut program = Program::new("");
                if is_shared {
                    program = program.among_strangers();
                }
                let share = running.share().unwrap();
                let mut isolate = if is_ahead {
                    let limits = &program.limits;
                    let blank = Blank::ahead(limits.heap_bytes, limits.array_buffer_bytes, None);
                    RunIsolate::from_blank(blank, &program, running.clone(), share)
                } else {
                    RunIsolate::new(&program, running.clone(), share)
                };
                v8::scope!(let scope, &mut isolate.isolate);
                let context = counts::context(scope);
                let scope = &mut v8::ContextScope::new(scope, context);
                let budget = watched(scope).array_buffers.clone();
                let before = has_old_bytes(scope);
                let ours = budget.without_zeros(|| has_old_bytes(scope));
                says.send([before, ours, has_old_bytes(scope)]).unwrap();
            }
        });
        for (is_ahead, is_shared) in cases {
            let [before, ours, after] = said.recv().unwrap();
            // The system's `malloc` on macOS may clear what it gets back, so there one of the two is enough.
            let is_old = |found: [bool; 2]| {
                found == [true; 2] || cfg!(target_os = "macos") && found[0] | found[1]
            };
            let run = format!(
                "[before, ours, after] = {:?}, ahead: {is_ahead}, shared: {is_shared}",
                [before, ours, after]
            );
            // If this fails, `malloc` had nothing old to give, and the test says nothing about what V8 gets.
            assert!(
                is_old(ours),
                "the test sees no old bytes where there must be some: {run}"
            );
            for found in [before, after] {
                if is_shared {
                    assert!(
                        found == [false; 2],
                        "V8 got old bytes for a program among strangers: {run}"
                    );
                } else {
                    assert!(
                        is_old(found),
                        "V8 got zeros for a program alone in its process: {run}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_request_over_the_limit_is_refused_and_not_counted() {
        let budget = Budget::new(1000);
        assert!(budget.reserve(900));
        assert!(!budget.reserve(101));
        budget.release(900);
        assert!(budget.reserve(1000));
        assert!(!budget.reserve(1));
    }

    #[test]
    fn a_last_try_belongs_to_one_refused_request() {
        let budget = Budget::new(10);
        assert!(!budget.is_last_try());
        for _ in 0..2 {
            assert!(!budget.reserve(11));
            assert!(!budget.reserve(11));
            assert!(budget.is_last_try());
            assert!(!budget.is_last_try());
            // Refused for good: what comes next is not about it.
            assert!(!budget.reserve(11));
            assert!(!budget.is_last_try());
        }
        assert!(!budget.reserve(11));
        assert!(budget.reserve(10));
        assert!(!budget.is_last_try());
    }

    #[test]
    fn a_request_v8_has_given_up_is_forgotten() {
        let budget = Budget::new(10);
        assert!(!budget.reserve(11));
        budget.collecting();
        assert!(!budget.is_last_try());
        // V8 is still at it.
        assert!(!budget.reserve(11));
        assert!(budget.is_last_try());
        budget.collecting();
        assert!(!budget.reserve(11));
        assert!(!budget.is_last_try());
    }

    /// Also if the limit has room for it.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_buffer_there_is_no_place_for_is_refused_like_one_over_the_limit() {
        if !is_alone(
            "allocator::tests::a_buffer_there_is_no_place_for_is_refused_like_one_over_the_limit",
        ) {
            return;
        }
        addresses::tests::pretend(malloc::POOL);
        let budget = Budget::new(1000);
        let is_refused = || budget.allocate(100, true).is_null() && budget.used() == 0;
        assert!(is_refused());
        assert!(budget.is_last_try());
        // The last time: what comes next is not about it.
        assert!(is_refused());
        assert!(!budget.is_last_try());
    }

    #[test]
    fn a_huge_request_does_not_wrap_the_count() {
        let budget = Budget::new(usize::MAX);
        assert!(budget.reserve(1000));
        assert!(!budget.reserve(usize::MAX));
    }
}
