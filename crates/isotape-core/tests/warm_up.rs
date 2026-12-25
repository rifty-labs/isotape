//! What a process does before anybody needs it. One test: the counts are of the whole process.

mod common;

use common::program;
use isotape_core::{Counts, counts, has_its_threads, warm_up};

#[test]
fn it_makes_one_isolate_and_runs_no_program_in_it() {
    warm_up().unwrap();
    assert!(has_its_threads(), "the first run would wait for them");
    // It returns before that is done. Last, V8 compiles the scripts around `JSON.parse`, `JSON.stringify` and
    // `WebAssembly`.
    while counts().own_forms_made < 2 {
        std::thread::yield_now();
    }
    let warm = Counts {
        isolates: 1,
        contexts: 1,
        compiles: 2,
        own_forms_made: 2,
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
        // Only the program. `WebAssembly` is opened from its form.
        compiles: 3,
        own_forms_used: 1,
        own_forms_made: 2,
        heaps_counted: u32::from(cfg!(feature = "ptrcomp")),
        ..Counts::default()
    };
    assert_eq!(counts(), one_run_more);

    // One that works with JSON has nothing more to compile.
    common::start(program("export default JSON.parse(JSON.stringify(1))"))
        .unwrap()
        .end()
        .assert_value("1");
    let one_with_json = Counts {
        isolates: 3,
        contexts: 3,
        compiles: 4,
        own_forms_used: 4,
        heaps_counted: 2 * u32::from(cfg!(feature = "ptrcomp")),
        ..one_run_more
    };
    assert_eq!(counts(), one_with_json);
}
