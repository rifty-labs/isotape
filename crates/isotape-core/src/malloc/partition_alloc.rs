//! For V8 with pointer compression. Its archive brings PartitionAlloc and puts it in place of
//! `malloc` and `operator new` for the whole process, with a table of functions that we can put ours
//! in front of. See `third_party/partition_alloc/src/partition_alloc/shim/` in the `v8` crate:
//! `allocator_dispatch.h` for the table, `allocator_shim_functions.h` for who calls it.

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};

use super::{admit, allocated, freed};

type Context = *const c_void;
type Token = usize;
type Function = *const c_void;

/// `AllocatorDispatch` in `allocator_dispatch.h`. A null means the next table's function.
#[repr(C)]
struct Dispatch {
    alloc: Option<unsafe extern "C" fn(usize, Token, Context) -> *mut c_void>,
    alloc_unchecked: Function,
    alloc_zeroed: Option<unsafe extern "C" fn(usize, usize, Token, Context) -> *mut c_void>,
    alloc_zeroed_unchecked: Function,
    alloc_aligned: Option<unsafe extern "C" fn(usize, usize, Token, Context) -> *mut c_void>,
    alloc_aligned_unchecked: Function,
    realloc: Option<unsafe extern "C" fn(*mut c_void, usize, Token, Context) -> *mut c_void>,
    realloc_unchecked: Function,
    free: Option<unsafe extern "C" fn(*mut c_void, Context)>,
    free_with_size: Option<unsafe extern "C" fn(*mut c_void, usize, Context)>,
    free_with_alignment: Option<unsafe extern "C" fn(*mut c_void, usize, Context)>,
    free_with_size_and_alignment: Option<unsafe extern "C" fn(*mut c_void, usize, usize, Context)>,
    size_estimate: Option<unsafe extern "C" fn(*mut c_void, Context) -> usize>,
    /// Functions that only Windows and Apple's systems call.
    others: [Function; 11],
    next: *const Dispatch,
}

struct Ours(UnsafeCell<Dispatch>);
// SAFETY: written once, by `install` before other threads can reach it, and only read after.
unsafe impl Sync for Ours {}

static OURS: Ours = Ours(UnsafeCell::new(Dispatch {
    alloc: Some(alloc),
    alloc_unchecked: ptr::null(),
    alloc_zeroed: Some(alloc_zeroed),
    alloc_zeroed_unchecked: ptr::null(),
    alloc_aligned: Some(alloc_aligned),
    alloc_aligned_unchecked: ptr::null(),
    realloc: Some(realloc),
    realloc_unchecked: ptr::null(),
    free: Some(free),
    free_with_size: Some(free_with_size),
    free_with_alignment: Some(free_with_alignment),
    free_with_size_and_alignment: Some(free_with_size_and_alignment),
    size_estimate: None,
    others: [ptr::null(); 11],
    next: ptr::null(),
}));

/// The table behind ours. Set by `install` before ours is called.
static NEXT: AtomicPtr<Dispatch> = AtomicPtr::new(ptr::null_mut());

fn next() -> &'static Dispatch {
    // SAFETY: `install` has stored the table that was first until then. Tables are never freed.
    unsafe { &*NEXT.load(Ordering::Acquire) }
}

/// How much room the block has: what was asked for, rounded up. The same until it is freed.
pub(super) fn size(block: *mut c_void) -> usize {
    match next().size_estimate {
        // SAFETY: the callers pass blocks that `malloc` has returned and that are not freed yet.
        Some(estimate) => unsafe { estimate(block, ptr::null()) },
        None => 0,
    }
}

/// The next table has a function where ours has one, or `install` would have refused.
macro_rules! forward {
    ($function:ident($($argument:expr),*)) => {
        match next().$function {
            // SAFETY: the same arguments that our function of that name got from the caller.
            Some(function) => unsafe { function($($argument),*) },
            None => std::process::abort(),
        }
    };
}

unsafe extern "C" fn alloc(size: usize, token: Token, context: Context) -> *mut c_void {
    admit(size);
    let block = forward!(alloc(size, token, context));
    allocated(block);
    block
}

unsafe extern "C" fn alloc_zeroed(
    count: usize,
    size: usize,
    token: Token,
    context: Context,
) -> *mut c_void {
    admit(count.saturating_mul(size));
    let block = forward!(alloc_zeroed(count, size, token, context));
    allocated(block);
    block
}

unsafe extern "C" fn alloc_aligned(
    alignment: usize,
    size: usize,
    token: Token,
    context: Context,
) -> *mut c_void {
    admit(size);
    let block = forward!(alloc_aligned(alignment, size, token, context));
    allocated(block);
    block
}

unsafe extern "C" fn realloc(
    block: *mut c_void,
    len: usize,
    token: Token,
    context: Context,
) -> *mut c_void {
    // The old block and the new one may be there at the same time.
    admit(len);
    // Out of the table before another thread can get the address.
    freed(block);
    let moved = forward!(realloc(block, len, token, context));
    if !moved.is_null() {
        allocated(moved);
    } else if len > 0 {
        // Nothing has changed. If it was another program's it is ours now, on our account.
        allocated(block);
    }
    moved
}

unsafe extern "C" fn free(block: *mut c_void, context: Context) {
    freed(block);
    forward!(free(block, context));
}

unsafe extern "C" fn free_with_size(block: *mut c_void, size: usize, context: Context) {
    freed(block);
    forward!(free_with_size(block, size, context));
}

unsafe extern "C" fn free_with_alignment(block: *mut c_void, alignment: usize, context: Context) {
    freed(block);
    forward!(free_with_alignment(block, alignment, context));
}

unsafe extern "C" fn free_with_size_and_alignment(
    block: *mut c_void,
    size: usize,
    alignment: usize,
    context: Context,
) {
    freed(block);
    forward!(free_with_size_and_alignment(
        block, size, alignment, context
    ));
}

unsafe extern "C" {
    /// `allocator_shim::GetAllocatorDispatchChainHeadForTesting()`
    #[link_name = "_ZN14allocator_shim39GetAllocatorDispatchChainHeadForTestingEv"]
    fn first_dispatch() -> *const Dispatch;
    /// `allocator_shim::InsertAllocatorDispatch(allocator_shim::AllocatorDispatch*)`
    #[link_name = "_ZN14allocator_shim23InsertAllocatorDispatchEPNS_17AllocatorDispatchE"]
    fn insert_dispatch(dispatch: *mut Dispatch);
}

/// Called once.
pub(super) fn install() -> bool {
    // SAFETY: returns the first table, which is never null and never freed.
    let first = unsafe { first_dispatch() };
    // SAFETY: as above. The layout is that of the header named at the top.
    let table = unsafe { &*first };
    let complete = table.alloc.is_some()
        && table.alloc_zeroed.is_some()
        && table.alloc_aligned.is_some()
        && table.realloc.is_some()
        && table.free.is_some()
        && table.free_with_size.is_some()
        && table.free_with_alignment.is_some()
        && table.free_with_size_and_alignment.is_some()
        && table.size_estimate.is_some();
    if complete {
        NEXT.store(first.cast_mut(), Ordering::Release);
        // SAFETY: the table is ours, lives for ever, and is written by nobody else, as this runs
        // once. The function fills the empty places and puts it first.
        unsafe { insert_dispatch(OURS.0.get()) };
    }
    complete
}
