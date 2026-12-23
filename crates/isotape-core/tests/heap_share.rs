//! Alone in its file, and so in its process: it takes most of the heap a process has.
#![cfg(feature = "ptrcomp")]

use std::time::Duration;

use isotape_core::{Error, Limit, Limits, Outcome, Program, Worker};

#[test]
fn programs_that_could_need_more_heap_than_v8_has_do_not_start() {
    let program = |source: &str, heap_bytes, wall_time| {
        Program::new(source).limits(Limits {
            heap_bytes,
            wall_time,
            ..Limits::default()
        })
    };
    let hour = Duration::from_secs(3600);
    let mut worker = Worker::new();

    // V8 cannot stop this one, so it keeps its share.
    let lost = program(
        "[].indexOf.call({ length: 2 ** 53 - 1 }, 1)",
        Limits::MAX_HEAP_BYTES,
        Duration::from_millis(100),
    );
    let report = worker.run(&lost).unwrap();
    assert_eq!(report.outcome, Outcome::Limit(Limit::WallTime));
    assert!(report.leaked);

    let large = program("1", Limits::MAX_HEAP_BYTES, hour);
    assert!(matches!(worker.run(&large), Err(Error::NoHeapLeft { .. })));

    // What fits runs, and gives its share back every time.
    let fits = program("1", Limits::MAX_HEAP_BYTES / 2, hour);
    for _ in 0..3 {
        let report = worker.run(&fits).unwrap();
        assert_eq!(report.outcome, Outcome::Value(Some("1".into())));
    }
}
