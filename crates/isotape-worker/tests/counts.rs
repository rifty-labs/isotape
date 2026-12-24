//! How often the worker writes to its pipe, as exact numbers. A change that raises one says why. What a
//! run costs in V8 is in `isotape-core`'s test of this name.
//!
//! Only Linux has a pipe that keeps writes apart.
#![cfg(target_os = "linux")]

mod service;

use std::sync::atomic::Ordering;

use service::{Job, Model, Outcome, Service};

#[test]
fn a_run_is_one_write_and_so_is_each_call() {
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
        ..Job::new("export default (_, host) => Promise.all([1, 2, 3].map(() => host.get()))")
    });
    let calls = [(); 3].map(|()| service.call_of(run));
    assert_eq!(since(), 3, "three calls at once");
    for call in &calls {
        service.answer(call, &Model::Null);
    }
    service.end_of(run).assert_value("[null,null,null]");
    assert_eq!(since(), 1, "the end after them");
    service.close().assert_quiet();
}
