//! How often the worker writes to its pipe, as exact numbers. A change that raises one says why. What a
//! run costs in V8 is in `isotape-core`'s test of this name.
//!
//! Only Linux has a pipe that keeps writes apart.
#![cfg(target_os = "linux")]

mod service;

use std::sync::atomic::Ordering;

use service::{Job, Model, Outcome, Service};

#[test]
fn a_run_is_one_write_and_calls_made_together_are_two() {
    let (mut service, writes) = Service::counting_writes();
    let since = || writes.swap(0, Ordering::Relaxed);
    assert_eq!(since(), 1, "hello");

    for _ in 0..2 {
        service.run(&Job::new("export default 1")).assert_value("1");
        assert_eq!(since(), 1, "a run");
    }

    let mut other = Service::new();
    let setup = other.prepare(&Job::new("globalThis.one = 1"));
    let Outcome::Environment(state) = other.end_of(setup).outcome else {
        panic!("no state");
    };
    let environment = service.environment(&state);
    let job = Job {
        environment,
        ..Job::new("export default one")
    };
    service.run(&job).assert_value("1");
    assert_eq!(since(), 1, "a run from a state");

    let run = service.start(&Job {
        host: &["get"],
        ..Job::new(
            "export default (_, { get }) => Promise.all([1, 2, 3].map(async () => {
               await get();
               return get();
             }))",
        )
    });
    for time in ["first", "second"] {
        let calls = [(); 3].map(|()| service.call_of(run));
        // The first, then the others: `calls.rs` has the exact test. Here it depends on the machine
        // whether the program is so slow that somebody else sends the second.
        let writes = since();
        assert!(
            (2..=3).contains(&writes),
            "{writes} for three calls, the {time} time"
        );
        service.at_once(|service| {
            for call in &calls {
                service.answer(call, &Model::Null);
            }
        });
    }
    service.end_of(run).assert_value("[null,null,null]");
    assert_eq!(since(), 1, "the end after them");

    let ended = service.run(&Job {
        host: &["log"],
        ..Job::new("export default (_, { log }) => { log(1); log(2); return 3 }")
    });
    ended.assert_value("3");
    assert!((2..=3).contains(&since()), "calls nobody waits for");
    service.close().assert_quiet();
}
