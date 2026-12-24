//! The memory all heaps of the process share.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use crate::Error;
use crate::limits::HEAP_CUSHION;

/// What limits are checked against: the 4 GiB all heaps in one process have together when V8
/// compresses pointers, less room for what V8 itself keeps there.
const SHARED_HEAP_BYTES: usize = if cfg!(feature = "ptrcomp") {
    3584 * 1024 * 1024
} else {
    // No limit, but less than a `Hold` needs.
    usize::MAX - 1
};

struct Heap {
    /// Of the runs whose end was not said yet.
    claimed: usize,
    /// Of the isolates that exist, but not that of [`warm_up`](crate::warm_up), which is small and has no
    /// share. Can hold a run more than `claimed`: its end was said, but its isolate is still there.
    taken: usize,
    leaving: Leaving,
    /// In no order; each has its turn. Grows in [`with_a_place`] only.
    queue: Vec<Place>,
    next_turn: u64,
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

/// Runs begin in the order they were accepted, except that one may go before others if it leaves
/// them what they need. So a run waits only for isolates of runs that had ended when it was
/// accepted, and not for those that come after it.
#[derive(Clone, Copy)]
struct Place {
    turn: u64,
    needs: usize,
}

static HEAP: Mutex<Heap> = Mutex::new(Heap {
    claimed: 0,
    taken: 0,
    leaving: Leaving::No,
    queue: Vec::new(),
    next_turn: 0,
});
static CHANGED: Condvar = Condvar::new();

/// Whoever holds this waits for nothing, so a lost thread may take it. Not for `malloc` either: in a
/// build that does not count, a lost thread may keep its lock, and then nobody could say that the process
/// is leaving.
fn lock() -> MutexGuard<'static, Heap> {
    HEAP.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The lock, with room for one more in the queue.
fn with_a_place() -> MutexGuard<'static, Heap> {
    loop {
        let needed = {
            let heap = lock();
            if heap.queue.len() < heap.queue.capacity() {
                return heap;
            }
            2 * heap.queue.len() + 8
        };
        let mut larger = Vec::with_capacity(needed);
        let mut heap = lock();
        if heap.queue.capacity() < needed {
            larger.append(&mut heap.queue);
            std::mem::swap(&mut heap.queue, &mut larger);
        }
        // Before the smaller one is given back.
        drop(heap);
    }
}

impl Heap {
    fn queue(&mut self, needs: usize) -> Place {
        let turn = self.next_turn;
        self.next_turn += 1;
        let place = Place { turn, needs };
        self.queue.push(place);
        place
    }

    /// Whether it was there.
    fn unqueue(&mut self, place: Place) -> bool {
        let at = self.queue.iter().position(|it| it.turn == place.turn);
        at.map(|at| self.queue.swap_remove(at)).is_some()
    }

    fn may_begin(&self, place: Place) -> bool {
        let up_to_it = self.queue.iter().filter(|it| it.turn <= place.turn);
        let needed = up_to_it.fold(0, |sum: usize, it| sum.saturating_add(it.needs));
        self.leaving == Leaving::No && needed <= SHARED_HEAP_BYTES - self.taken
    }
}

/// From now on nothing begins in this process. `say` tells the service.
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

/// A run was cancelled: if it waits here, it need not any more.
pub(crate) fn wake() {
    // With the lock, or it could come between the look of the run and its sleep.
    let heap = lock();
    CHANGED.notify_all();
    drop(heap);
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
pub(crate) struct Claim {
    /// What it claims, until the end was said.
    claimed: Mutex<Option<usize>>,
    place: Place,
}

impl Claim {
    pub(crate) fn new(heap_bytes: usize) -> Result<Self, Error> {
        let asked = heap_bytes + HEAP_CUSHION;
        let mut heap = with_a_place();
        let left = SHARED_HEAP_BYTES - heap.claimed;
        if asked > left {
            return Err(Error::NoHeapLeft { asked, left });
        }
        heap.claimed += asked;
        Ok(Self {
            claimed: Mutex::new(Some(asked)),
            place: heap.queue(asked),
        })
    }

    /// Waits until runs that have ended gave back enough. `None` if the process is about to end, or
    /// if `is_cancelled` says so; see [`wake`].
    pub(crate) fn take(&self, is_cancelled: impl Fn() -> bool) -> Option<Share> {
        let mut heap = lock();
        loop {
            if heap.leaving == Leaving::Said || is_cancelled() {
                heap.unqueue(self.place);
                // `wake` wakes all at once. One behind this one may have looked first, found it still in the
                // queue and gone back to sleep. No test can force that order.
                CHANGED.notify_all();
                return None;
            }
            if heap.may_begin(self.place) {
                heap.unqueue(self.place);
                heap.taken += self.place.needs;
                return Some(Share(self.place.needs));
            }
            heap = CHANGED.wait(heap).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// The end of the run is about to be said.
    pub(crate) fn release(&self) {
        let claimed = self
            .claimed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(claimed) = claimed else {
            return;
        };
        let mut heap = lock();
        heap.claimed -= claimed;
        // Still there if the run never got as far as to wait for its share.
        if heap.unqueue(self.place) {
            CHANGED.notify_all();
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.release();
    }
}

/// Given back on drop, that is, when the isolate is gone.
pub(crate) struct Share(usize);

impl Drop for Share {
    fn drop(&mut self) {
        lock().taken -= self.0;
        CHANGED.notify_all();
    }
}

/// While this is there, no run begins that is accepted later. Its owner is a run whose end is said
/// though its thread is still busy. If it does not come back, the process has to end, and a run
/// that had begun meanwhile could be lost with it, through no fault of its own.
pub(crate) struct Hold(Place);

impl Hold {
    pub(crate) fn new() -> Self {
        // Nobody can leave it that much.
        Self(with_a_place().queue(usize::MAX))
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        lock().unqueue(self.0);
        CHANGED.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMALL: usize = 16 << 20;

    #[test]
    fn a_run_does_not_wait_for_those_accepted_after_it() {
        let run = Claim::new(SMALL).unwrap();
        let _later = Hold::new();
        assert!(run.take(|| false).is_some());
    }

    #[test]
    fn a_run_that_never_began_keeps_no_place() {
        let large = || Claim::new(2 << 30).unwrap();
        // It got no thread.
        drop(large());
        // Its limits were too small, and somebody still has its `Run`.
        let refused = large();
        refused.release();
        assert!(large().take(|| false).is_some());
    }
}
