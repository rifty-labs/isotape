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

use super::{Account, GRAIN, MIB, Owner, SIZES, ZEROED_SIZES, admit, allocated, freed};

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

/// What PartitionAlloc keeps for itself in each block, at the least: `kInSlotMetadataSizeAdjustment`, on macOS too. In a block from
/// `malloc` or `new` it is up to 4 more, see `GetExternalUsableSize`.
const KEEPS: usize = 8;

/// All that a small block takes, with room for `size` bytes. They are multiples of 16 bytes, which makes good what [`KEEPS`] leaves out.
/// In a large one it is some bytes too many or too few.
pub(super) fn takes(size: usize) -> usize {
    (size + KEEPS).next_multiple_of(16)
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
    // One after the other: `freed` may empty the cache of this thread, and then all of them would come after that.
    for at in 0..count as usize {
        // SAFETY: the caller's list has `count` places.
        let block = unsafe { blocks.add(at) };
        // SAFETY: as above.
        freed(unsafe { *block });
        forward!(batch_free(block, 1, context));
    }
}

unsafe extern "C" {
    /// `allocator_shim::GetAllocatorDispatchChainHeadForTesting()`
    #[link_name = "_ZN14allocator_shim39GetAllocatorDispatchChainHeadForTestingEv"]
    fn first_dispatch() -> *const Dispatch;
    /// `allocator_shim::InsertAllocatorDispatch(allocator_shim::AllocatorDispatch*)`
    #[link_name = "_ZN14allocator_shim23InsertAllocatorDispatchEPNS_17AllocatorDispatchE"]
    fn insert_dispatch(dispatch: *mut Dispatch);
}

/// PartitionAlloc's cache for each thread, which V8's archive has and does not use. Without it every `malloc` and `free`
/// of the process takes one lock, and two programs that allocate much cost several times the processor time
/// each: <https://github.com/rifty-labs/isotape/issues/227>.
///
/// A thread keeps small blocks it has freed, up to 512 bytes each and 224 KiB together, on macOS 66, until [`empty`] or its end.
/// They are on nobody's account then, as all that is freed: our hooks sit in front of this and see every block.
///
/// A block that is kept also keeps the pages around it: PartitionAlloc gives back 4 to 16 of them at once, when no block
/// is left there. Who arranges it that each of the 1664 blocks lies among others has 31 MiB kept. The pages of macOS are four
/// times as large, so a thread keeps [fewer](thread_cache::FEWER) there, 492 at most, and with them 31 MiB as well.
/// So a thread for runs empties its cache when it is time, see `run::on_threads`, and any other does it often: see
/// [`super::EMPTY_AFTER`].
mod thread_cache {
    use std::ffi::c_void;

    // We hand over a struct of PartitionAlloc's by value, and the linker does not see what is in it. With another
    // one it would read other bytes than we wrote.
    const _: () = assert!(
        crate::engine::is_v8([15, 8, 62, 113]),
        "another V8. If you did not want one, docs/v8-bump.md says under `A build has another V8` where it can come from. Else compare `Quarantine`, `configure` and `Stats` here with its PartitionAlloc, see docs/v8-bump.md, then change the numbers"
    );

    /// `StrongAlias<Tag, bool>` in `strong_alias.h`. Not a plain `bool`: on macOS those on the stack lie one byte
    /// apart, and structs eight, so C++ would read a byte that we have not written.
    #[repr(C)]
    struct Flag(bool);

    /// `SchedulerLoopQuarantineConfig` in `scheduler_loop_quarantine.h`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Quarantine {
        capacity: usize,
        leak_on_destruction: bool,
        enable: bool,
        zap: bool,
        purge_by_task: bool,
        pause_between_tasks: bool,
        exclude_non_ipc_tasks: bool,
        largest: usize,
        headroom_percent: usize,
        name: [u8; 32],
    }

    const NO_QUARANTINE: Quarantine = Quarantine {
        capacity: 0,
        leak_on_destruction: false,
        enable: false,
        zap: false,
        purge_by_task: false,
        pause_between_tasks: false,
        exclude_non_ipc_tasks: false,
        largest: 0,
        headroom_percent: 0,
        name: [0; 32],
    };

    /// `TagViolationReportingMode::kUndefined` in `tagging.h`.
    const NO_TAGS: i32 = 0;
    /// `BucketDistribution::kNeutral` in `allocator_shim.h`: the sizes of blocks that it has without us.
    const NEUTRAL: u8 = 0;

    /// How many blocks of each size a thread keeps, as a multiple of 64. PartitionAlloc has 2 if nobody asks for another. It
    /// takes an eighth of them at once from all, so with fewer a thread takes the lock of all more often: once for 4 blocks
    /// of up to 128 bytes instead of 16.
    const FEWER: Option<f32> = if cfg!(target_os = "macos") {
        Some(0.6)
    } else {
        None
    };

    /// `ThreadCacheStats` in `partition_stats.h`.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    pub(in super::super) struct Stats {
        pub(in super::super) allocated: u64,
        pub(in super::super) allocated_from_cache: u64,
        not_from_cache: u64,
        not_as_empty: u64,
        not_as_too_large: u64,
        freed: u64,
        pub(in super::super) freed_to_cache: u64,
        freed_as_too_large: u64,
        /// How often it took blocks from all, several at once.
        pub(in super::super) filled: u64,
        /// Bytes it keeps.
        pub(in super::super) keeps: u32,
        own_size: u32,
    }

    /// PartitionAlloc clears the whole struct first. In a build for its developers there is more at the end.
    #[repr(C)]
    struct AnyStats {
        stats: Stats,
        more: [u64; 512],
    }

    unsafe extern "C" {
        /// `allocator_shim::ConfigurePartitions`, in `allocator_shim.h`.
        #[link_name = "_ZN14allocator_shim19ConfigurePartitionsEN15partition_alloc8internal4base11StrongAliasINS_12EnableBrpTagEbEEmNS3_INS_22EnableMemoryTaggingTagEbEENS0_25TagViolationReportingModeENS_18BucketDistributionENS1_29SchedulerLoopQuarantineConfigESA_SA_NS3_INS_28EventuallyZeroFreedMemoryTagEbEENS3_INS_33EnableTighterAlignedAllocBoundTagEbEE"]
        fn configure(
            count_references: Flag,
            more_for_references: usize,
            tag: Flag,
            tags: i32,
            distribution: u8,
            quarantine: Quarantine,
            quarantine_of_thread: Quarantine,
            quarantine_of_sanitized: Quarantine,
            zero_what_is_freed: Flag,
            tighter_aligned: Flag,
        );
        /// `allocator_shim::internal::PartitionAllocMalloc::Allocator(size_t)`
        #[link_name = "_ZN14allocator_shim8internal20PartitionAllocMalloc9AllocatorEm"]
        fn root(index: usize) -> *mut c_void;
        /// `partition_alloc::PartitionRoot::EnableThreadCacheIfSupported()`
        #[link_name = "_ZN15partition_alloc13PartitionRoot28EnableThreadCacheIfSupportedEv"]
        fn enable(root: *mut c_void);
        /// `partition_alloc::ThreadCache::SetThreadCacheMultiplier(float)`
        #[link_name = "_ZN15partition_alloc11ThreadCache24SetThreadCacheMultiplierEf"]
        fn keep(times_64: f32);
        /// `partition_alloc::internal::ThreadCacheRegistry::Instance()`
        #[link_name = "_ZN15partition_alloc8internal19ThreadCacheRegistry8InstanceEv"]
        fn registry() -> *mut c_void;
        /// `partition_alloc::internal::ThreadCacheRegistry::DumpStats(bool, ThreadCacheStats*, size_t)`
        #[link_name = "_ZN15partition_alloc8internal19ThreadCacheRegistry9DumpStatsEbPNS_16ThreadCacheStatsEm"]
        fn read_stats(
            registry: *mut c_void,
            only_this_thread: bool,
            stats: *mut AnyStats,
            index: usize,
        );
        /// `partition_alloc::ThreadCache::PurgeCurrentThread()`
        ///
        /// Safe: it takes nothing, and does no harm on a thread without a cache. It must not be called inside of
        /// PartitionAlloc, and no code of ours runs there: our hooks come before it, and no signal handler calls this.
        #[link_name = "_ZN15partition_alloc11ThreadCache18PurgeCurrentThreadEv"]
        pub(super) safe fn empty();
    }

    /// Leaves ones on the stack where [`switch_on`] is about to put its arguments, so that C++ does not find a 0 by chance
    /// where we have written nothing.
    #[cfg(test)]
    #[inline(never)]
    pub(super) fn fill_the_stack() {
        let mut below = std::mem::MaybeUninit::<[u8; 4096]>::uninit();
        std::hint::black_box(&mut below).write([1; 4096]);
        std::hint::black_box(&below);
    }

    /// Once per process, and best before it has other threads, as `engine::start` does it. If there are some, they do
    /// without a cache until all is ready.
    #[cfg_attr(test, inline(never))]
    pub(super) fn switch_on() {
        // `EnableThreadCacheIfSupported` alone ends the process: the partition that is there from the start has no place for
        // a cache. This makes another one, as Chrome does, that has. A block goes back to the one it came from.
        //
        // SAFETY: the arguments are those of the declaration, which the version above pins. Everything is as in the
        // partition from the start, references included: they are how a block that is freed twice ends the process. Only the
        // largest size of a quarantine is another, and there is no quarantine.
        // Nobody else calls this in our process; a second call would end it.
        // `keep` takes any number above 0, and has no effect before there is a cache.
        unsafe {
            configure(
                Flag(true),
                0,
                Flag(false),
                NO_TAGS,
                NEUTRAL,
                NO_QUARANTINE,
                NO_QUARANTINE,
                NO_QUARANTINE,
                Flag(false),
                Flag(false),
            );
            enable(root(0));
            if let Some(times_64) = FEWER {
                keep(times_64);
            }
        }
    }

    /// What the cache of this thread has done.
    pub(in super::super) fn stats() -> Stats {
        let mut stats = AnyStats {
            stats: Stats::default(),
            more: [0; 512],
        };
        // SAFETY: writes the struct, which is no longer than ours.
        unsafe { read_stats(registry(), true, &mut stats, 0) };
        stats.stats
    }

    /// Whether this thread has one that works.
    pub(super) fn works() -> bool {
        let before = stats();
        for _ in 0..2 {
            // SAFETY: plain use of the C functions.
            unsafe { libc::free(std::hint::black_box(libc::malloc(100))) };
        }
        let after = stats();
        // The second block came from there at the latest.
        after.allocated_from_cache > before.allocated_from_cache
            && after.freed_to_cache >= before.freed_to_cache + 2
    }
}

/// Called once. Whether this thread, and so each other one, has a cache of its own from now on.
pub(super) fn cache_per_thread() -> bool {
    #[cfg(test)]
    thread_cache::fill_the_stack();
    thread_cache::switch_on();
    thread_cache::works()
}

pub(super) fn empty_cache() {
    thread_cache::empty();
}

/// The addresses that all blocks of the process come from. PartitionAlloc takes them in pieces of 2 MiB and keeps each for ever,
/// but for those of a block larger than [`LARGEST_BLOCK`], which go with it. When there are none left it ends the process.
mod pool {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

    // This reads a number in the middle of a struct of PartitionAlloc's.
    const _: () = assert!(
        crate::engine::is_v8([15, 8, 62, 113]),
        "another V8. If you did not want one, docs/v8-bump.md says under `A build has another V8` where it can come from. Else look whether `POOL`, `PIECE`, `LARGEST_BLOCK` and `TOTALS_AT` here are still those of its PartitionAlloc, see docs/v8-bump.md, then change the numbers"
    );

    /// `kPoolMaxSize` in `partition_alloc_public_constants.h`.
    pub(crate) const POOL: usize = 16 << 30;
    /// `kSuperPageSize` in `partition_alloc_public_constants.h`.
    pub(crate) const PIECE: usize = 2 << 20;
    /// `kMaxBucketSize` in `bucket_lookup.h`, without the 8 bytes that PartitionAlloc has in each block for itself.
    pub(crate) const LARGEST_BLOCK: usize = 960 * 1024 - 8;

    /// `total_size_of_super_pages_` and `total_size_of_direct_mapped_pages_` in `partition_root.h`, one after the other: the addresses
    /// that a partition has now, in bytes. The machine code of `PartitionRoot::OutOfMemory` begins with reading the two, and shows
    /// where they are.
    type Totals = [AtomicUsize; 2];
    const TOTALS_AT: usize = if cfg!(target_os = "macos") {
        0x19a0
    } else {
        0x1960
    };

    /// `kBRPPoolHandle` in `partition_alloc_public_constants.h`: the pool of a partition that counts references, as ours does.
    const OURS: u32 = 2;
    /// `std::bitset<8192>`.
    type Pieces = [u64; POOL / PIECE / 64];

    unsafe extern "C" {
        /// `allocator_shim::internal::PartitionAllocMalloc::Allocator(size_t)`
        #[link_name = "_ZN14allocator_shim8internal20PartitionAllocMalloc9AllocatorEm"]
        fn root(index: usize) -> *mut c_void;
        /// `allocator_shim::internal::PartitionAllocMalloc::OriginalAllocator(size_t)`: the partition that was there from the start, or null.
        #[link_name = "_ZN14allocator_shim8internal20PartitionAllocMalloc17OriginalAllocatorEm"]
        fn first_root(index: usize) -> *mut c_void;
        /// `partition_alloc::internal::AddressPoolManager::GetInstance()`
        #[link_name = "_ZN15partition_alloc8internal18AddressPoolManager11GetInstanceEv"]
        fn pools() -> *mut c_void;
        /// `partition_alloc::internal::AddressPoolManager::GetPoolUsedSuperPages(pool_handle, std::bitset<8192>&)`
        #[link_name = "_ZN15partition_alloc8internal18AddressPoolManager21GetPoolUsedSuperPagesENS0_11pool_handleERNSt4__Cr6bitsetILm8192EEE"]
        fn read_pieces(pools: *mut c_void, pool: u32, pieces: *mut Pieces);
        /// `allocator_shim::UncheckedAlloc(size_t)`: null where `malloc` ends the process.
        #[link_name = "_ZN14allocator_shim14UncheckedAllocEm"]
        fn alloc_unchecked(len: usize) -> *mut c_void;
        /// `allocator_shim::UncheckedCalloc(size_t, size_t)`
        #[link_name = "_ZN14allocator_shim15UncheckedCallocEmm"]
        fn calloc_unchecked(count: usize, len: usize) -> *mut c_void;
    }

    /// Those of the partition that all blocks come from. Set once, by [`finds`].
    static TOTALS: AtomicPtr<Totals> = AtomicPtr::new(ptr::null_mut());
    /// What [`used_by_others`] was at the last look. An embedder can have taken much before it started V8.
    static OTHERS: AtomicUsize = AtomicUsize::new(0);

    /// How many bytes of the pool are taken, by whomever. No lock, and no call.
    pub(crate) fn used() -> usize {
        read(sum) + OTHERS.load(Ordering::Relaxed)
    }

    /// The same, but also right if large blocks from before the start of V8 are gone. Can be called inside `malloc`.
    pub(crate) fn used_after_a_look() -> usize {
        OTHERS.store(used_by_others(), Ordering::Relaxed);
        used()
    }

    /// The part of them that no block gives back.
    pub(crate) fn kept() -> usize {
        read(|[normal, _]| normal.load(Ordering::Relaxed))
    }

    fn read(what: impl FnOnce(&Totals) -> usize) -> usize {
        // SAFETY: null, or set by `finds` to numbers of a partition, which is never freed. Others only write to them as to atomics.
        let read = unsafe { TOTALS.load(Ordering::Acquire).as_ref() }.map_or(0, what);
        #[cfg(test)]
        let read = read + super::super::PRETENDED_OF_POOL.load(Ordering::Relaxed);
        read
    }

    fn sum(totals: &Totals) -> usize {
        // One of them can be from before and the other from after. They are for marks that are far apart.
        let [normal, large] = totals.each_ref().map(|total| total.load(Ordering::Relaxed));
        normal.wrapping_add(large)
    }

    /// What the pool itself says, which takes its lock.
    pub(crate) fn taken() -> usize {
        let mut pieces: Pieces = [0; _];
        // SAFETY: fills the bits, which are as many as in the declaration, in words of 64. The pools are there as long as the process,
        // and `OURS` is one of them.
        unsafe { read_pieces(pools(), OURS, &mut pieces) };
        let count: u32 = pieces.iter().map(|some| some.count_ones()).sum();
        count as usize * PIECE
    }

    fn totals_of(root: *mut c_void) -> *mut Totals {
        root.wrapping_byte_add(TOTALS_AT).cast()
    }

    /// What the partition has that was there from the start: some blocks from before [`thread_cache::switch_on`](super::thread_cache::switch_on),
    /// and none after.
    fn used_by_others() -> usize {
        // SAFETY: gives out a pointer that it keeps, or null.
        let first = unsafe { first_root(0) };
        if first.is_null() {
            return 0;
        }
        // SAFETY: as in `finds`.
        unsafe { sum(&*totals_of(first)) }
    }

    /// Whether the numbers are where we look for them: then the partitions have together what the pool says is taken. Once,
    /// after `thread_cache::switch_on`, which changes the partition.
    pub(in super::super) fn finds() -> bool {
        // SAFETY: gives out a pointer that it keeps.
        let now = totals_of(unsafe { root(0) });
        let is_so = || {
            // SAFETY: the struct is far longer than `TOTALS_AT` in the version above, and never freed. There it has two
            // `std::atomic<size_t>`, one after the other.
            let ours = unsafe { &*now };
            // This partition has small blocks by now. If that number were none, it would be another one, and the next the one for all.
            ours[0].load(Ordering::Relaxed) > 0
                && sum(ours).wrapping_add(used_by_others()) == taken()
        };
        // Another thread, if there is one, can take or give back a piece between the two. It gets the time to finish.
        let finds = (0..100).any(|_| {
            is_so() || {
                std::thread::sleep(std::time::Duration::from_millis(1));
                false
            }
        });
        if finds {
            OTHERS.store(used_by_others(), Ordering::Relaxed);
            TOTALS.store(now, Ordering::Release);
        }
        finds
    }

    pub(in super::super) fn zeroed_or_null(len: usize) -> *mut c_void {
        // SAFETY: plain use of a `calloc`.
        unsafe { calloc_unchecked(1, len) }
    }

    pub(in super::super) fn unwritten_or_null(len: usize) -> *mut c_void {
        // SAFETY: plain use of a `malloc`.
        unsafe { alloc_unchecked(len) }
    }
}

#[cfg(test)]
pub(crate) use pool::taken as pool_taken;
pub(crate) use pool::{
    LARGEST_BLOCK, PIECE, POOL, kept as pool_kept, used as pool_used,
    used_after_a_look as pool_used_after_a_look,
};
pub(super) use pool::{finds as finds_pool, unwritten_or_null, zeroed_or_null};

/// What a thread keeps at most of blocks it has freed: the first and the last size, how far they are apart, and how many of
/// each. All that is said about full caches follows from this.
/// `kDefaultLargeSizeThreshold`, `kDefaultMultiplier` and `SetGlobalLimits` in `thread_cache.h` and `.cc`. On macOS we ask
/// for [fewer](thread_cache::FEWER).
const CACHED: [(usize, usize, usize, usize); 3] = if cfg!(target_os = "macos") {
    [(16, 128, 16, 38), (144, 256, 16, 19), (320, 512, 64, 9)]
} else {
    [(16, 128, 16, 128), (144, 256, 16, 64), (320, 512, 64, 32)]
};

/// A page of the system, for this `malloc`.
const PAGE: usize = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    16 * 1024
} else {
    4 * 1024
};

/// The run of pages that blocks of `size` are cut from: it goes back when none of them is in use. 4 to 16 pages, the
/// first number of them that leaves next to nothing over. `None` for some sizes: they get the one that leaves the least.
/// `ComputeSystemPagesPerSlotSpan` in `partition_bucket.cc`.
const fn run_of(size: usize) -> Option<usize> {
    let mut fours = 1;
    while fours <= 4 {
        let run = fours * 4 * PAGE;
        if run % size * 50 <= PAGE {
            return Some(run);
        }
        fours += 1;
    }
    None
}

/// The runs around one in `part` of the blocks that a thread keeps, if each lies in another one. And the longest run.
const fn runs_around(part: usize) -> (usize, usize) {
    let (mut sum, mut longest) = (0, 0);
    let mut at = 0;
    while at < CACHED.len() {
        let (mut size, last, step, blocks) = CACHED[at];
        while size <= last {
            let run = run_of(size).expect("the sizes that threads keep have one");
            sum += blocks / part * run;
            if run > longest {
                longest = run;
            }
            size += step;
        }
        at += 1;
    }
    (sum, longest)
}

/// The most that the cache of one thread keeps from going back to the system: 31 MiB, also on a Mac with
/// its larger pages and fewer blocks.
pub(crate) const KEPT_BY_A_THREAD: usize = runs_around(1).0;

/// The same for V8's own threads together, 16 at most, which empty theirs [often](super::EMPTY_AFTER): what each has freed since,
/// and an eighth of its cache, which it takes at once when it needs one block. 109 MiB, or 116 on
/// a Mac with an Apple chip.
pub(crate) const HELPERS_KEEP: usize = {
    let (taken, longest) = runs_around(8);
    16 * (taken + super::EMPTY_AFTER * longest)
};

/// The bytes in the blocks that a thread keeps at most.
#[cfg(test)]
pub(crate) const MOST_CACHED: usize = {
    let (mut sum, mut at) = (0, 0);
    while at < CACHED.len() {
        let (mut size, last, step, blocks) = CACHED[at];
        while size <= last {
            sum += size * blocks;
            size += step;
        }
        at += 1;
    }
    sum
};

#[cfg(test)]
pub(super) use thread_cache::stats;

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

/// Asks for memory in every way that V8 and the C library use, one after the other.
///
/// Small blocks are enough for what is in our own binary: from there each function goes to the first table whatever the size is, see
/// `shim_alloc_functions.h`. Only behind our hooks, in PartitionAlloc, a large block takes another way, and
/// `a_block_of_any_size_counts_whoever_asks` tests that it counts. On macOS the functions of C are in a library of the
/// system, which goes its own ways and can change under a finished binary. So they have to show it with a large block, too.
fn proves_itself() -> bool {
    /// From `GRAIN` on every block counts, and smaller ones only by chance.
    const SMALL: usize = 2 * GRAIN;
    /// Has a mapping of its own, as all of more than 960 KiB: `kMaxBucketSize` in `bucket_lookup.h`.
    const LARGE: usize = MIB;
    counts_from_c(SMALL)
        && counts_from_cpp(SMALL)
        && (!cfg!(target_os = "macos") || counts_from_c(LARGE))
}

/// A program that asks for blocks, one after the other.
struct Asks {
    account: Arc<Account>,
    _owner: Owner,
    seen: bool,
}

impl Asks {
    fn new() -> Self {
        let account = Arc::new(Account::default());
        Self {
            _owner: Owner::enter(account.clone()),
            account,
            seen: true,
        }
    }

    /// Whether `block` counts, which has `len` bytes and takes up to twice as many, and does no more when it is gone.
    fn look(&mut self, block: *mut c_void, len: usize, free: impl Fn(*mut c_void)) {
        // Compilers know what these functions do, and leave out a block that nobody uses.
        let block = black_box(block);
        self.seen &= !block.is_null() && (len..=2 * len).contains(&self.account.held());
        free(block);
        self.seen &= self.account.held() == 0;
    }
}

/// Whether blocks of `len` bytes from the functions of C count. `len` is at least `GRAIN`.
fn counts_from_c(len: usize) -> bool {
    let mut asks = Asks::new();
    // SAFETY: plain use of the functions of C: every block is freed once, and none is used after.
    unsafe {
        let free = |block| libc::free(block);
        asks.look(libc::malloc(len), len, free);
        asks.look(libc::calloc(len, 1), len, free);
        let grown = libc::realloc(black_box(libc::malloc(len)), 2 * len);
        asks.look(grown, 2 * len, free);
        let mut block = ptr::null_mut();
        libc::posix_memalign(&mut block, 4096, len);
        asks.look(block, len, free);
    }
    asks.seen
}

/// The same for those of C++.
fn counts_from_cpp(len: usize) -> bool {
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
    let mut asks = Asks::new();
    // SAFETY: plain use of the functions of C++: every block is freed once, by the function that
    // belongs to the one it came from, and none is used after. A `nothrow_t` is empty.
    unsafe {
        asks.look(new(len), len, |block| delete(block));
        asks.look(new_or_null(len, &0), len, |block| delete(block));
        asks.look(new_array(len), len, |block| delete_array(block));
        asks.look(new_array_or_null(len, &0), len, |block| delete_array(block));
        asks.look(new_array_aligned(len, 4096), len, |block| {
            delete_array_aligned(block, 4096)
        });
    }
    asks.seen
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
        /// A table with memory behind it that nobody has a reason to write to. It is empty, as V8 fills only empty places.
        #[repr(C)]
        struct InFront {
            table: Dispatch,
            behind: [usize; 32],
        }
        let in_front = Box::into_raw(Box::new(InFront {
            // SAFETY: zeros are null pointers and `None`.
            table: unsafe { MaybeUninit::zeroed().assume_init() },
            behind: [0; 32],
        }));
        // SAFETY: returns the first table, which is never null and never freed.
        let first = unsafe { first_dispatch() };
        // SAFETY: a table is the first in there, and stays for ever. The pointer is one to all of it, so that what V8 may
        // write behind the table is still ours. An empty place gets the function of the table that was first until now.
        unsafe { insert_dispatch(in_front.cast()) };
        // SAFETY: V8 writes to a table only while it puts it in, and this one is in.
        let InFront { table, behind } = unsafe { &*in_front };
        assert_eq!(table.next, first);
        assert_eq!(*behind, [0; 32]);
    }

    /// Of the ways a program has to memory, the proof at the start tries only small blocks, except for some on macOS.
    #[test]
    fn a_block_of_any_size_counts_whoever_asks() {
        if !is_alone("malloc::source::tests::a_block_of_any_size_counts_whoever_asks") {
            return;
        }
        // PartitionAlloc has slots up to 960 KiB, cuts them in another way from 16 pages on, and maps what is larger.
        for shift in 12..26 {
            for len in [(1 << shift) - 8, 1 << shift, 3 << (shift - 1)] {
                let len = len.max(GRAIN);
                assert!(counts_from_c(len), "C, {len}");
                assert!(counts_from_cpp(len), "C++, {len}");
            }
        }
    }

    /// The `malloc` of this process says of each block that it has 1 byte, so blocks count only by chance.
    #[test]
    fn nothing_starts_if_blocks_do_not_count() {
        const CHILD: &str = "ISOTAPE_TEST_UNCOUNTED";
        const HEARD: i32 = 7;
        static REAL: AtomicPtr<Dispatch> = AtomicPtr::new(ptr::null_mut());
        /// 0 stays 0: so V8 tells macOS that a block is not its own.
        unsafe extern "C" fn at_most_one(block: *mut c_void, context: Context) -> usize {
            // SAFETY: set before anybody can call this, to a table that is never freed.
            let real = unsafe { &*REAL.load(Ordering::Acquire) };
            // SAFETY: the same arguments.
            unsafe { real.size_estimate.expect("V8 has one")(block, context) }.min(1)
        }
        if std::env::var_os(CHILD).is_some() {
            // SAFETY: zeros are null pointers and `None`.
            let mut table: Dispatch = unsafe { MaybeUninit::zeroed().assume_init() };
            table.size_estimate = Some(at_most_one);
            // SAFETY: as in `install`.
            REAL.store(unsafe { first_dispatch() }.cast_mut(), Ordering::Release);
            // SAFETY: as in `install`. The table is ours and stays for ever.
            unsafe { insert_dispatch(Box::into_raw(Box::new(table))) };
            crate::engine::start(|why| {
                eprintln!("heard: {why}");
                // SAFETY: ends the process, and nothing of V8 runs yet.
                unsafe { libc::_exit(HEARD) }
            });
            panic!("it started");
        }
        let ended = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture", "--test-threads=1"])
            .arg("malloc::source::tests::nothing_starts_if_blocks_do_not_count")
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert_eq!(ended.status.code(), Some(HEARD), "{ended:?}");
        let said = String::from_utf8(ended.stderr).unwrap();
        let why = "heard: what V8 takes from `malloc` cannot be counted with this build of V8";
        assert!(said.contains(why), "{said}");
    }
}
