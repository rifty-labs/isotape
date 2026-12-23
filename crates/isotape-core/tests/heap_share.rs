//! Alone in its file, and so in its process: it takes most of the heap a process has.
#![cfg(feature = "ptrcomp")]

mod common;

use common::{Outcome, start};
use isotape_core::{Error, HEAP_CUSHION, Limits, Program};

/// All heaps of a process, less what V8 keeps for itself.
const ALL: usize = 3584 << 20;

fn with_heap(code: &str, heap_bytes: usize) -> Program {
    Program::new(code).limits(Limits {
        heap_bytes,
        ..Limits::default()
    })
}

/// Whoever starts runs counts the share of a run as free once its end was said. The isolate may
/// still be there then: the next run waits, and is not refused.
#[test]
fn a_run_gets_the_heap_of_the_one_that_ended() {
    let largest = Limits::MAX_HEAP_BYTES;
    let rest = ALL - largest - 2 * HEAP_CUSHION;
    let mut old = Vec::new();
    for _ in 0..20 {
        let waits = "await new Promise((done) => isotape.startTimer(done, 1e9))";
        let large = start(with_heap(waits, largest)).unwrap();
        let small = start(with_heap(waits, rest)).unwrap();
        // Not a byte is left.
        let refused = start(with_heap("export default 1", Limits::MIN_HEAP_BYTES));
        assert!(matches!(refused, Err(Error::NoHeapLeft { left: 0, .. })));
        for run in [large, small] {
            run.cancel();
            assert_eq!(run.end().outcome, Outcome::Cancelled);
            old.push(run);
        }
    }
    for run in old {
        run.gone();
    }
}
