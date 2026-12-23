//! One hostile program and what is beside it or comes after it.

use super::{Ended, Job, Outcome, Service, string};

/// Fails if anything of the program before it is still there.
pub const NEXT: &str = "
    const kept = [];
    for (let i = 0; i < 1000; i++) kept.push({ text: 'x'.repeat(100) });
    [6 * 7, [3, 1, 2].sort(), Object.keys(globalThis), {}.poison, new Uint8Array(1 << 20).length,
     new ArrayBuffer(8) instanceof ArrayBuffer, String(new Error('e')), kept.length]";
pub const NEXT_RESULT: &str = r#"[42,[1,2,3],[],undefined,1048576,true,"Error: e",1000]"#;

/// Runs the script `source`, then [`NEXT`], in one process. Checks the second and returns the end of
/// the first.
pub fn hostile(wall_ms: u32, source: &str) -> Ended {
    hostile_job(&Job {
        wall_ms,
        ..Job::script(source)
    })
}

pub fn hostile_job(job: &Job) -> Ended {
    let mut service = Service::new();
    let first = service.run(job);
    service.run(&Job::script(NEXT)).assert_value(NEXT_RESULT);
    service.close().assert_quiet();
    first
}

/// The limit holds, but V8 cannot stop `source`: the process has to go. The run beside it still
/// finishes, and the next one is handed back.
pub fn lost(wall_ms: u32, source: &str) -> Ended {
    lost_job(&Job {
        wall_ms,
        ..Job::script(source)
    })
}

pub fn lost_job(job: &Job) -> Ended {
    lost_beside(&[128], job)
}

/// Beside it is a run for each of `heaps`, with a heap of that many MiB.
pub fn lost_beside(heaps: &[u32], job: &Job) -> Ended {
    let mut service = Service::new();
    let mut beside = Vec::new();
    for &heap_mib in heaps {
        let run = service.start(&Job {
            heap_mib,
            host: &["wait"],
            ..Job::new("export default async (_, host) => [await host.wait(), typeof poison]")
        });
        beside.push((run, service.call_of(run)));
    }
    let first = service.start(job);
    service.leaving_with(first);
    let first = service.end_of(first);
    let next = service.run(&Job::script(NEXT));
    assert_eq!(next.outcome, Outcome::NotBegun);
    for (run, call) in beside {
        service.answer(&call, &string("waited"));
        service
            .end_of(run)
            .assert_value(r#"["waited","undefined"]"#);
    }
    service
        .close()
        .assert_said(0, "a program did not stop when told, or V8 could not go on");
    first
}
