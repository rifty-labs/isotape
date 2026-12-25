//! What a process does before anybody needs it. One test: the counts are of the whole process.

mod common;

use common::program;
use isotape_core::{Counts, counts, has_its_threads, warm_up};

#[test]
fn it_makes_one_isolate_and_runs_nothing_in_it() {
    warm_up().unwrap();
    assert!(has_its_threads(), "the first run would wait for them");
    // It returns before that is done, and the context is the last of it.
    while counts().contexts == 0 {
        std::thread::yield_now();
    }
    let warm = Counts {
        isolates: 1,
        contexts: 1,
        ..Counts::default()
    };
    assert_eq!(counts(), warm);

    // The next run has an isolate of its own.
    common::start(program("export default 1"))
        .unwrap()
        .end()
        .assert_value("1");
    let one_run_more = Counts {
        isolates: 2,
        contexts: 2,
        compiles: 2,
        heaps_counted: u32::from(cfg!(feature = "ptrcomp")),
        ..Counts::default()
    };
    assert_eq!(counts(), one_run_more);
}
