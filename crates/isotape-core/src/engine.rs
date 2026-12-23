//! V8 itself: started once per process, never shut down.

use std::sync::Once;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::Error;
use crate::limits::HEAP_CUSHION;

/// The flags isotape starts V8 with. They hold for the whole process.
///
/// ```
/// println!("V8 runs with {}", isotape_core::V8_FLAGS.join(" "));
/// ```
pub const V8_FLAGS: &[&str] = &[
    // Isolates in one process share V8's read-only heap, which the first of them fills. By
    // default a snapshot may bring its own; V8 then does not notice when the next isolate needs
    // another one, and corrupts memory. Without this, a process could not use two snapshots, or
    // one snapshot and none.
    "--no-extensible-ro-snapshot",
    // V8 compiles hot functions on threads of its own, and puts the code on the program's heap.
    // If that is full, such a thread can neither stop the program nor ask us for room, and V8
    // ends the process. On the thread of the run both work. Cost: the program waits for its
    // compiler. https://github.com/rifty-labs/isotape/issues/15
    "--no-concurrent-recompilation",
    "--no-concurrent-sparkplug",
    // By default V8 also goes by time. From 95% of the limit on it looks whether the program got
    // less than 40% of the time around its last collections. If so once, it gives up sooner on an
    // allocation that finds no room; if so four times in a row, it calls the heap full. That ends
    // programs that fit, the more so on a busy machine. Without it V8 goes by size. Cost: up to
    // two more collections before such an allocation gives up, and a program that stays just
    // below its limit goes on collecting garbage until its wall time. If it makes that garbage in
    // V8's own functions, it may lose its thread there, as `Report::leaked` says.
    // https://github.com/rifty-labs/isotape/issues/24
    "--no-detect-ineffective-gcs-near-heap-limit",
    // V8 keeps what it works out for `Intl.DateTimeFormat` for the whole process. One of the
    // tables grows for ever by default; with this it is emptied at 9 locales, like the others.
    "--intl-date-time-pattern-generator-cache-eviction",
];

/// Starts V8 if this process has not done so yet.
pub(crate) fn start() {
    static START: Once = Once::new();
    START.call_once(|| {
        for flag in V8_FLAGS {
            v8::V8::set_flags_from_string(flag);
        }
        // 0 threads means V8 picks a number that suits the machine.
        let platform = v8::new_default_platform(0, false).make_shared();
        v8::V8::initialize_platform(platform);
        v8::V8::initialize();
    });
}

/// A share of the 4 GiB that all heaps in one process have together when V8 compresses
/// pointers. V8 ends the process when a heap needs a page and there is none, so programs that
/// could need more than that together must not run at the same time.
///
/// Given back on drop, that is, when the heap is gone. A program that could not be stopped
/// keeps its share.
///
/// Not counted yet, see <https://github.com/rifty-labs/isotape/issues/3>:
///
/// - The one string of up to 1 GiB that V8 lets through whatever the limit. A few programs with
///   one each can still fill the 4 GiB, and then the next isolate ends the process.
/// - Machine code, which has 512 MiB of its own for all programs together. If that is full, a
///   regular expression ends its program as if the heap were full.
pub(crate) struct HeapShare(usize);

/// What limits are checked against: 4 GiB less room for what V8 itself keeps there.
const SHARED_HEAP_BYTES: usize = if cfg!(feature = "ptrcomp") {
    3584 * 1024 * 1024
} else {
    usize::MAX
};

static TAKEN: AtomicUsize = AtomicUsize::new(0);

impl HeapShare {
    pub(crate) fn take(heap_bytes: usize) -> Result<Self, Error> {
        let share = heap_bytes + HEAP_CUSHION;
        // The number guards no other memory, so relaxed ordering is enough.
        TAKEN
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |taken| {
                taken
                    .checked_add(share)
                    .filter(|total| *total <= SHARED_HEAP_BYTES)
            })
            .map(|_| Self(share))
            .map_err(|taken| Error::NoHeapLeft {
                asked: share,
                left: SHARED_HEAP_BYTES - taken,
            })
    }
}

impl Drop for HeapShare {
    fn drop(&mut self) {
        TAKEN.fetch_sub(self.0, Ordering::Relaxed);
    }
}

/// The version of the V8 this build is linked with.
///
/// ```
/// println!("V8 {}", isotape_core::v8_version()); // V8 15.8.62.23-rusty
/// ```
pub fn v8_version() -> &'static str {
    v8::V8::get_version()
}
