//! The line about a lost program has to come out while the lost thread keeps the lock of `malloc`.
//! Alone in its file: the line is written once per process, and the first use of a lock is what counts.

#[path = "../src/end.rs"]
#[expect(dead_code, reason = "the test does not end the process")]
mod end;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct Counting;

thread_local! {
    // `const` and without a destructor: using it never allocates.
    static CALLS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: every call goes to `System` unchanged, and what is not here comes to `alloc`.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        CALLS.set(CALLS.get() + 1);
        // SAFETY: the caller keeps the contract of `alloc`, which is the same here.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        // SAFETY: `at` came from `System`, by the method above.
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// On macOS a lock of the standard library takes memory when it is used for the first time.
#[test]
fn the_line_about_a_lost_program_takes_no_memory() {
    end::get_ready();
    let before = CALLS.get();
    end::say_lost(isotape_core::Lost::StackFull);
    assert_eq!(CALLS.get() - before, 0);
}
