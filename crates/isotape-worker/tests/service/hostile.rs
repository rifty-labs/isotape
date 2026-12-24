//! One hostile program and what is beside it or comes after it.

use super::{Ended, Job, Message, Outcome, Service, show, string};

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

/// The limit holds, but V8 cannot stop `source`: the process has to go. The run beside it still
/// finishes, and the next one is handed back.
pub fn lost(wall_ms: u32, source: &str) -> Ended {
    lost_job(&Job {
        wall_ms,
        ..Job::script(source)
    })
}

pub fn lost_job(job: &Job) -> Ended {
    let mut service = Service::new();
    let beside = service.start(&Job {
        host: &["wait"],
        ..Job::new("export default async (_, host) => [await host.wait(), typeof poison]")
    });
    let call = service.call_of(beside);
    let first = service.start(job);
    let first = service.end_of(first);
    // On a busy machine the end may come before the worker knows that the program is lost. A run waits
    // until it does, and is handed back only after the word that the process leaves.
    let next = service.start(&Job::script(NEXT));
    let leaving = service.next();
    assert!(matches!(leaving, Message::Leaving), "{leaving:?}");
    assert_eq!(service.end_of(next).outcome, Outcome::NotBegun);
    service.answer(&call, &string("waited"));
    service
        .end_of(beside)
        .assert_value(r#"["waited","undefined"]"#);
    service
        .close()
        .assert_said(0, "a program did not stop when told, or V8 could not go on");
    first
}
