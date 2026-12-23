//! Several workers in one process: what one program does must not reach the others.

use std::time::Duration;

use isotape_core::{Limit, Limits, Outcome, Program, Worker};

const MIB: usize = 1024 * 1024;

#[test]
fn neighbours_go_on_while_one_is_stopped_or_lost() {
    let limits = Limits {
        heap_bytes: 32 * MIB,
        array_buffer_bytes: 32 * MIB,
        // No program here needs it, so a slow machine does not change the outcome.
        wall_time: Duration::from_secs(120),
        ..Limits::default()
    };
    let hostile = [
        // V8 gives up on this isolate and its thread is lost.
        ("new Array(2 ** 28).fill(0)", true),
        (
            "const a = []; while (true) a.push({ x: 'a'.repeat(1024) })",
            false,
        ),
        (
            "(function f() { return Promise.resolve().then(f) })()",
            false,
        ),
    ];
    std::thread::scope(|threads| {
        for (source, leaked) in hostile {
            let limits = &limits;
            threads.spawn(move || {
                let mut worker = Worker::new();
                for _ in 0..2 {
                    let report = worker
                        .run(&Program::new(source).limits(limits.clone()))
                        .unwrap();
                    assert_eq!(report.outcome, Outcome::Limit(Limit::Heap), "{source}");
                    assert_eq!(report.leaked, leaked, "{source}");
                }
            });
        }
        for _ in 0..3 {
            let limits = &limits;
            threads.spawn(move || {
                let mut worker = Worker::new();
                let program = Program::new(
                    "let sum = 0;
                     for (let i = 0; i < 3e5; i++) sum += [i, String(i)].length;
                     sum",
                )
                .limits(limits.clone());
                for _ in 0..20 {
                    let report = worker.run(&program).unwrap();
                    assert_eq!(report.outcome, Outcome::Value(Some("600000".into())));
                }
            });
        }
    });
}
