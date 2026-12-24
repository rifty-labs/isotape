//! For V8 with pointer compression. Its archive brings PartitionAlloc and puts it in place of
//! `malloc` and `operator new` for the whole process, with a table of functions that we can put ours
//! in front of. See `third_party/partition_alloc/src/partition_alloc/shim/` in the `v8` crate:
//! `allocator_dispatch.h` for the table, `allocator_shim_functions.h` for who calls it.

use std::cell::UnsafeCell;
use std::ffi::{c_uint, c_void};
use std::hint::black_box;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, Ordering};

use super::{Account, MIB, Owner, SIZES, ZEROED_SIZES, admit, allocated, freed};

// What PartitionAlloc calls on macOS.
#[cfg(all(target_os = "macos", feature = "without-apple-frameworks"))]
#[path = "apple.rs"]
mod apple;
#[cfg(all(target_os = "macos", not(feature = "without-apple-frameworks")))]
mod apple {
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {}
    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {}
}

type Context = *const c_void;
type Token = usize;
type Function = *const c_void;

/// `AllocatorDispatch` in `allocator_dispatch.h`. A null means the next table's function.
#[repr(C)]
struct Dispatch {
    alloc: Option<unsafe extern "C" fn(usize, Token, Context) -> *mut c_void>,
    alloc_unchecked: Option<unsafe extern "C" fn(usize, Token, Context) -> *mut c_void>,
    alloc_zeroed: Option<unsafe extern "C" fn(usize, usize, Token, Context) -> *mut c_void>,
    alloc_zeroed_unchecked:
        Option<unsafe extern "C" fn(usize, usize, Token, Context) -> *mut c_void>,
    alloc_aligned: Option<unsafe extern "C" fn(usize, usize, Token, Context) -> *mut c_void>,
    alloc_aligned_unchecked:
        Option<unsafe extern "C" fn(usize, usize, Token, Context) -> *mut c_void>,
    realloc: Option<unsafe extern "C" fn(*mut c_void, usize, Token, Context) -> *mut c_void>,
    realloc_unchecked:
        Option<unsafe extern "C" fn(*mut c_void, usize, Token, Context) -> *mut c_void>,
    free: Option<unsafe extern "C" fn(*mut c_void, Context)>,
    free_with_size: Option<unsafe extern "C" fn(*mut c_void, usize, Context)>,
    free_with_alignment: Option<unsafe extern "C" fn(*mut c_void, usize, Context)>,
    free_with_size_and_alignment: Option<unsafe extern "C" fn(*mut c_void, usize, usize, Context)>,
    size_estimate: Option<unsafe extern "C" fn(*mut c_void, Context) -> usize>,
    good_size: Function,
    // Only Apple's systems call the next four.
    claimed_address: Function,
    batch_malloc: Option<unsafe extern "C" fn(usize, *mut *mut c_void, c_uint, Context) -> c_uint>,
    batch_free: Option<unsafe extern "C" fn(*mut *mut c_void, c_uint, Context)>,
    try_free_default: Option<unsafe extern "C" fn(*mut c_void, Context)>,
    windows: [Function; 6],
    next: *const Dispatch,
}

struct Ours(UnsafeCell<Dispatch>);
// SAFETY: written once, by `install` before other threads can reach it, and only read after.
unsafe impl Sync for Ours {}

static OURS: Ours = Ours(UnsafeCell::new(Dispatch {
    alloc: Some(alloc),
    alloc_unchecked: Some(alloc_unchecked),
    alloc_zeroed: Some(alloc_zeroed),
    alloc_zeroed_unchecked: Some(alloc_zeroed_unchecked),
    alloc_aligned: Some(alloc_aligned),
    alloc_aligned_unchecked: Some(alloc_aligned_unchecked),
    realloc: Some(realloc),
    realloc_unchecked: Some(realloc_unchecked),
    free: Some(free),
    free_with_size: Some(free_with_size),
    free_with_alignment: Some(free_with_alignment),
    free_with_size_and_alignment: Some(free_with_size_and_alignment),
    size_estimate: None,
    good_size: ptr::null(),
    claimed_address: ptr::null(),
    batch_malloc: Some(batch_malloc),
    batch_free: Some(batch_free),
    try_free_default: Some(try_free_default),
    windows: [ptr::null(); 6],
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

/// Ours for one that hands out a block. Those called "unchecked" may return null; `new (nothrow)`
/// goes there, and with it much of V8.
macro_rules! allocates {
    ($($name:ident($($argument:ident),*) asks $asked:expr, known $known:expr;)*) => {$(
        unsafe extern "C" fn $name(
            $($argument: usize,)*
            token: Token,
            context: Context,
        ) -> *mut c_void {
            let owner = admit($asked);
            let block = forward!($name($($argument,)* token, context));
            allocated(owner, block, || $known);
            block
        }
    )*};
}

allocates! {
    alloc(size) asks size, known SIZES.of(size);
    alloc_unchecked(size) asks size, known SIZES.of(size);
    alloc_zeroed(count, size) asks count.saturating_mul(size), known ZEROED_SIZES.of(count.checked_mul(size)?);
    alloc_zeroed_unchecked(count, size) asks count.saturating_mul(size), known ZEROED_SIZES.of(count.checked_mul(size)?);
    // A block may be larger to begin where it should.
    alloc_aligned(alignment, size) asks size, known None;
    alloc_aligned_unchecked(alignment, size) asks size, known None;
}

macro_rules! reallocates {
    ($($name:ident)*) => {$(
        unsafe extern "C" fn $name(
            block: *mut c_void,
            len: usize,
            token: Token,
            context: Context,
        ) -> *mut c_void {
            // The old block and the new one may be there at the same time.
            let owner = admit(len);
            // Out of the table before another thread can get the address.
            freed(block);
            let moved = forward!($name(block, len, token, context));
            if !moved.is_null() {
                allocated(owner, moved, || None);
            } else if len > 0 {
                // Nothing has changed. If it was another program's it is ours now, on our account.
                allocated(owner, block, || None);
            }
            moved
        }
    )*};
}

reallocates!(realloc realloc_unchecked);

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

/// How `free` arrives on macOS.
unsafe extern "C" fn try_free_default(block: *mut c_void, context: Context) {
    freed(block);
    forward!(try_free_default(block, context));
}

unsafe extern "C" fn batch_malloc(
    size: usize,
    blocks: *mut *mut c_void,
    count: c_uint,
    context: Context,
) -> c_uint {
    let owner = admit(size.saturating_mul(count as usize));
    let got = forward!(batch_malloc(size, blocks, count, context));
    for at in 0..got as usize {
        // SAFETY: the first `got` places of the caller's list hold blocks now.
        allocated(owner, unsafe { *blocks.add(at) }, || None);
    }
    got
}

unsafe extern "C" fn batch_free(blocks: *mut *mut c_void, count: c_uint, context: Context) {
    for at in 0..count as usize {
        // SAFETY: the caller's list has `count` places.
        freed(unsafe { *blocks.add(at) });
    }
    forward!(batch_free(blocks, count, context));
}

unsafe extern "C" {
    /// `allocator_shim::GetAllocatorDispatchChainHeadForTesting()`
    #[link_name = "_ZN14allocator_shim39GetAllocatorDispatchChainHeadForTestingEv"]
    fn first_dispatch() -> *const Dispatch;
    /// `allocator_shim::InsertAllocatorDispatch(allocator_shim::AllocatorDispatch*)`
    #[link_name = "_ZN14allocator_shim23InsertAllocatorDispatchEPNS_17AllocatorDispatchE"]
    fn insert_dispatch(dispatch: *mut Dispatch);
}

/// Called once. Whether every way to get memory is seen from now on.
pub(super) fn install() -> bool {
    // SAFETY: returns the first table, which is never null and never freed.
    let first = unsafe { first_dispatch() };
    // SAFETY: as above. The layout is that of the header named at the top.
    let table = unsafe { &*first };
    let complete = table.alloc.is_some()
        && table.alloc_unchecked.is_some()
        && table.alloc_zeroed.is_some()
        && table.alloc_zeroed_unchecked.is_some()
        && table.alloc_aligned.is_some()
        && table.alloc_aligned_unchecked.is_some()
        && table.realloc.is_some()
        && table.realloc_unchecked.is_some()
        && table.free.is_some()
        && table.free_with_size.is_some()
        && table.free_with_alignment.is_some()
        && table.free_with_size_and_alignment.is_some()
        && table.size_estimate.is_some()
        && (!cfg!(target_os = "macos")
            || table.batch_malloc.is_some()
                && table.batch_free.is_some()
                && table.try_free_default.is_some());
    if complete {
        NEXT.store(first.cast_mut(), Ordering::Release);
        // SAFETY: the table is ours, lives for ever, and is written by nobody else, as this runs
        // once. The function fills the empty places and puts it first.
        unsafe { insert_dispatch(OURS.0.get()) };
    }
    complete && proves_itself()
}

/// What V8 and the C library use, one after the other.
fn proves_itself() -> bool {
    unsafe extern "C" {
        #[link_name = "_Znwm"]
        fn new(size: usize) -> *mut c_void;
        #[link_name = "_Znam"]
        fn new_array(size: usize) -> *mut c_void;
        #[link_name = "_ZnwmRKSt9nothrow_t"]
        fn new_or_null(size: usize, nothrow: &u8) -> *mut c_void;
        #[link_name = "_ZnamRKSt9nothrow_t"]
        fn new_array_or_null(size: usize, nothrow: &u8) -> *mut c_void;
        #[link_name = "_ZnamSt11align_val_t"]
        fn new_array_aligned(size: usize, alignment: usize) -> *mut c_void;
        #[link_name = "_ZdlPv"]
        fn delete(block: *mut c_void);
        #[link_name = "_ZdaPv"]
        fn delete_array(block: *mut c_void);
        #[link_name = "_ZdaPvSt11align_val_t"]
        fn delete_array_aligned(block: *mut c_void, alignment: usize);
    }
    const LEN: usize = 3 * MIB;
    let account = Arc::new(Account::default());
    let is_counted = |len: usize| (len..len + MIB).contains(&account.held());
    let mut seen = true;
    let mut look = |block: *mut c_void, len, free: &dyn Fn(*mut c_void)| {
        // Compilers know what these functions do, and leave out a block that nobody uses.
        let block = black_box(block);
        seen &= !block.is_null() && is_counted(len);
        free(block);
        seen &= account.held() == 0;
    };
    let _owner = Owner::enter(account.clone());
    // SAFETY: plain use of the functions of C and C++: every block is freed once, by the function that
    // belongs to the one it came from, and none is used after. A `nothrow_t` is empty.
    unsafe {
        let free = |block| libc::free(block);
        look(libc::malloc(LEN), LEN, &free);
        look(libc::calloc(LEN, 1), LEN, &free);
        look(
            libc::realloc(black_box(libc::malloc(LEN)), 2 * LEN),
            2 * LEN,
            &free,
        );
        let mut block = ptr::null_mut();
        libc::posix_memalign(&mut block, 4096, LEN);
        look(block, LEN, &free);
        let delete = |block| delete(block);
        look(new(LEN), LEN, &delete);
        look(new_or_null(LEN, &0), LEN, &delete);
        let delete_array = |block| delete_array(block);
        look(new_array(LEN), LEN, &delete_array);
        look(new_array_or_null(LEN, &0), LEN, &delete_array);
        look(new_array_aligned(LEN, 4096), LEN, &|block| {
            delete_array_aligned(block, 4096)
        });
    }
    seen
}

#[cfg(test)]
mod tests {
    use std::mem::MaybeUninit;

    use super::*;
    use crate::run::tests::is_alone;

    /// V8's allocator writes `next` where its own header has it. If this fails after an update of V8, compare `Dispatch`
    /// with `allocator_dispatch.h`.
    #[test]
    fn a_table_ends_for_v8_where_it_ends_for_us() {
        if !is_alone("malloc::source::tests::a_table_ends_for_v8_where_it_ends_for_us") {
            return;
        }
        /// A table with memory behind it that nobody has a reason to write to.
        #[repr(C)]
        struct InFront {
            table: Dispatch,
            behind: [usize; 32],
        }
        const UNTOUCHED: usize = 0xA5A5;
        let in_front = Box::into_raw(Box::new(InFront {
            // SAFETY: zeros are null pointers and `None`.
            table: unsafe { MaybeUninit::zeroed().assume_init() },
            behind: [UNTOUCHED; 32],
        }));
        // SAFETY: returns the first table, which is never null and never freed.
        let first = unsafe { first_dispatch() };
        // SAFETY: a table is the first in there, and stays for ever. The pointer is one to all of it, so that what V8 may
        // write behind the table is still ours. An empty place gets the function of the table that was first until now.
        unsafe { insert_dispatch(in_front.cast()) };
        // SAFETY: V8 writes to a table only while it puts it in, and this one is in.
        let InFront { table, behind } = unsafe { &*in_front };
        assert_eq!(table.next, first);
        assert_eq!(*behind, [UNTOUCHED; 32]);
    }
}
