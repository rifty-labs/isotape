//! The bound on the mappings of a process, against the real worker in its real sandbox. What happens at each mark, and that we never count too few, is in
//! the tests of `isotape-core`. This one shows that the worker asks the system how many it allows.
#![cfg(all(feature = "ptrcomp", target_os = "linux"))]

mod service;

use service::{Job, Outcome, Service};

/// Each of 55 programs gets the same 950 shared bytes, and each has mappings of its own for them. That is 52,250, and so the process
/// never comes to the limit of the system, also if nobody stops them. Then this waits for a message that does not come.
#[test]
#[ignore = "needs a system with vm.max_map_count=65530, see .github/workflows/ci.yml"]
fn a_worker_is_replaced_and_its_programs_stop_before_the_mappings_run_out() {
    // What Linux allows by itself. Where a system allows a million, 55 programs are far from the marks.
    let most = std::fs::read_to_string("/proc/sys/vm/max_map_count").unwrap();
    assert_eq!(most.trim(), "65530", "vm.max_map_count");

    let mut service = Service::new();
    // With less than 1,024 files open, which is all that some systems allow.
    let ids: Vec<u32> = (0..950).map(|_| service.shared_bytes(b"a page")).collect();
    let job = Job {
        heap_mib: 16,
        buffers_mib: 1,
        host: &["more"],
        ..Job::new(
            "export default async (_, { more }) => { globalThis.kept = await more(); await more(); }",
        )
    };
    let runs = [(); 55].map(|()| service.start(&job));
    let calls = runs.map(|run| service.call_of(run));
    let (first, others) = calls.split_at(38);
    // With what 55 programs can have in any case and what `malloc` can still take, 36,100 are too many for more runs, and not for those that
    // are there.
    for call in first {
        service.answer_shared_bytes(call, &ids);
        service.call_of(call.run);
    }
    assert_eq!(service.worn_out(), 0);
    let refused = service.run(&Job {
        heap_mib: 16,
        ..Job::new("export default 1")
    });
    assert_eq!(refused.outcome, Outcome::NotBegun);
    for call in others {
        service.answer_shared_bytes(call, &ids);
    }
    for run in runs {
        service.end_of(run).assert_limit("process-memory");
    }
    service.close().assert_quiet();
}
