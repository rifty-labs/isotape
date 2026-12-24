//! The memory all heaps of the process share.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use crate::Error;
use crate::limits::HEAP_CUSHION;

/// What limits are checked against: the 4 GiB all heaps in one process have together when V8
/// compresses pointers, less room for what V8 itself keeps there.
const SHARED_HEAP_BYTES: usize = if cfg!(feature = "ptrcomp") {
    3584 * 1024 * 1024
} else {
    usize::MAX
};

struct Heap {
    /// Of the runs whose end was not said yet.
    claimed: usize,
    /// Of the isolates that exist. Can hold a run more than `claimed`: its end was said, but its
    /// isolate is still being taken down.
    taken: usize,
    leaving: Leaving,
}

/// An isolate is stuck and never gives its share back, so the process has to end, and no other run
/// may begin. The service hears of that first, and only then of the runs that did not begin.
#[derive(Clone, Copy, PartialEq)]
enum Leaving {
    No,
    /// It is being said. Runs that would begin wait.
    BeingSaid,
    Said,
}

static HEAP: Mutex<Heap> = Mutex::new(Heap {
    claimed: 0,
    taken: 0,
    leaving: Leaving::No,
});
static CHANGED: Condvar = Condvar::new();

fn lock() -> MutexGuard<'static, Heap> {
    HEAP.lock().unwrap_or_else(PoisonError::into_inner)
}

/// From now on nothing begins in this process. `say` tells the service.
///
/// Whoever holds this module's lock waits for nothing, so a lost thread may take it.
pub(crate) fn leave(say: impl FnOnce()) {
    {
        let mut heap = lock();
        if heap.leaving == Leaving::No {
            heap.leaving = Leaving::BeingSaid;
        }
    }
    say();
    lock().leaving = Leaving::Said;
    CHANGED.notify_all();
}

/// Whether what live isolates may take is no more than half of the heap. Then the next run finds room for its share,
/// unless many come at once or it asks for more than half.
pub(crate) fn is_half_free() -> bool {
    lock().taken <= SHARED_HEAP_BYTES / 2
}

/// A run's share of the heap of the process. V8 ends the process when a heap needs a page and there
/// is none, so programs that could need more than there is must not run at the same time.
///
/// It is claimed when a run is accepted, taken before its isolate is made, and given back when
/// that is gone. Whoever hears of the end of a run may use its share again at once: the claim ends
/// with [`release`](Self::release), and the next run waits until the memory is really there.
///
/// Not counted yet, see <https://github.com/rifty-labs/isotape/issues/3>:
///
/// - The one string of up to 1 GiB that V8 lets through whatever the limit. A few programs with
///   one each can still fill the 4 GiB, and then the next isolate ends the process.
/// - Machine code, which has 512 MiB of its own for all programs together. If that is full, a
///   regular expression ends its program as if the heap were full.
pub(crate) struct Claim(Mutex<Option<usize>>);

impl Claim {
    pub(crate) fn new(heap_bytes: usize) -> Result<Self, Error> {
        let asked = heap_bytes + HEAP_CUSHION;
        let mut heap = lock();
        let left = SHARED_HEAP_BYTES - heap.claimed;
        if asked > left {
            return Err(Error::NoHeapLeft { asked, left });
        }
        heap.claimed += asked;
        Ok(Self(Mutex::new(Some(asked))))
    }

    /// The end of the run is about to be said.
    pub(crate) fn release(&self) {
        let share = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        lock().claimed -= share.unwrap_or(0);
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.release();
    }
}

/// Given back on drop, that is, when the isolate is gone.
pub(crate) struct Share(usize);

impl Share {
    /// Waits until runs that have ended gave back enough. `None` if the process is about to end.
    pub(crate) fn take(heap_bytes: usize) -> Option<Self> {
        let share = heap_bytes + HEAP_CUSHION;
        let mut heap = lock();
        loop {
            if heap.leaving == Leaving::Said {
                return None;
            }
            if heap.leaving == Leaving::No && share <= SHARED_HEAP_BYTES - heap.taken {
                heap.taken += share;
                return Some(Self(share));
            }
            heap = CHANGED.wait(heap).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        lock().taken -= self.0;
        CHANGED.notify_all();
    }
}
