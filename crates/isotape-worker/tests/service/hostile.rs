//! One hostile program and what is beside it or comes after it.

use super::{End, Ended, Job, Message, Outcome, Service, show, string};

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
    let next = service.run(&Job::script(NEXT));
    let end = service.close();
    let value = match &next.outcome {
        Outcome::Ok(value) => show(value),
        _ => String::new(),
    };
    assert_eq!(
        value,
        NEXT_RESULT,
        "after {:?} with {}, which ended as {:?}: {next:?} {end:?}",
        job.code,
        show(&job.input),
        first.outcome
    );
    end.assert_quiet();
    first
}

/// Why the process ends, from the list in docs/protocol.md.
pub const OUT_OF_MEMORY: &[&str] = &["out-of-memory: "];
pub const ARRAY_TOO_LONG: &[&str] = &["array-too-long: "];
pub const STACK_FULL: &[&str] = &["stack-full: "];
pub const DID_NOT_STOP: &[&str] = &["did-not-stop: "];
/// For a program that is told to stop at its heap limit and goes on filling the heap, in a function of
/// V8's own. It depends on the machine what is over first: the memory, or its time to stop.
pub const FULL_OR_LATE: &[&str] = &["out-of-memory: ", "did-not-stop: "];

#[track_caller]
pub fn assert_lost(end: &End, code: i32, whys: &[&str]) {
    let said = whys.iter().find(|why| end.said.contains(**why));
    end.assert_said(code, said.unwrap_or(&whys[0]));
}

/// The limit holds, but V8 cannot stop `source`: the process has to go. The run beside it still
/// finishes, and the next one is handed back. The process says one of `whys`.
pub fn lost(wall_ms: u32, source: &str, whys: &[&str]) -> Ended {
    let job = Job {
        wall_ms,
        ..Job::script(source)
    };
    lost_job(&job, whys)
}

/// The same for `job`.
pub fn lost_job(job: &Job, whys: &[&str]) -> Ended {
    lost_beside(&[128], job, whys)
}

/// The same beside a run for each of `heaps`, with a heap of that many MiB.
pub fn lost_beside(heaps: &[u32], job: &Job, whys: &[&str]) -> Ended {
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
    let first = service.end_of(first);
    // On a busy machine the end may come before the worker knows that the program is lost. A run waits
    // until it does, and is handed back only after the word that the process leaves.
    let next = service.start(&Job::script(NEXT));
    let leaving = service.next();
    assert!(matches!(leaving, Message::Leaving), "{leaving:?}");
    assert_eq!(service.end_of(next).outcome, Outcome::NotBegun);
    for (run, call) in beside {
        service.answer(&call, &string("waited"));
        service
            .end_of(run)
            .assert_value(r#"["waited","undefined"]"#);
    }
    assert_lost(&service.close(), 0, whys);
    first
}
