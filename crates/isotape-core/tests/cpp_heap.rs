//! What V8 keeps of some objects outside the heaps, such as those of `Temporal`, counts for the program that made them.

mod common;

use std::sync::mpsc;
use std::time::Duration;

use common::{Ended, Outcome};
use isotape_core::{Answer, Limits, Lost, Outlet, Program, Run};
use isotape_protocol::Violation;

const MIB: usize = 1 << 20;

enum Said {
    Call(u32),
    Ended(Ended),
}

struct Line(mpsc::Sender<Said>);

impl Outlet for Line {
    fn call(&self, call: u32, _: &mut Vec<u8>) {
        let _ = self.0.send(Said::Call(call));
    }
    fn leaving(&self, why: Lost) {
        // On another thread than the test, which waits.
        eprintln!("a program is lost: {why:?}");
        std::process::abort();
    }
    fn worn_out(&self, _: u32) {
        eprintln!("programs left too much behind");
        std::process::abort();
    }
    fn ended(&self, body: Vec<u8>) {
        let _ = self.0.send(Said::Ended(Ended::read(&body)));
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("{violation}")
    }
}

struct Actor {
    run: Run,
    says: mpsc::Receiver<Said>,
}

impl Actor {
    /// Of a tenant of its own, in a process with others.
    fn start(tenant: u32, heap_mib: usize, body: &str) -> Self {
        let long = Duration::from_secs(120);
        let code = format!("export default async (_, host) => {{ const kept = []; {body} }}");
        let program = Program::new(code)
            .tenant(tenant)
            .among_strangers()
            .host_function("go")
            .limits(Limits {
                heap_bytes: heap_mib * MIB,
                array_buffer_bytes: 256 * MIB,
                wall_time: long,
                cpu_time: long,
                ..Limits::default()
            });
        let (line, says) = mpsc::channel();
        let run = isotape_core::start(program, Line(line)).unwrap();
        Self { run, says }
    }

    #[track_caller]
    fn waits(&self) -> u32 {
        match self.says.recv().unwrap() {
            Said::Call(call) => call,
            Said::Ended(ended) => panic!("it ended: {:?}", ended.outcome),
        }
    }

    fn go(&self, call: u32) {
        self.run
            .answer(call, Answer::Value(common::input(&common::string("go"))));
    }

    fn outcome(self) -> Outcome {
        let Said::Ended(ended) = self.says.recv().unwrap() else {
            panic!("it calls nothing")
        };
        // Until its isolate is gone too.
        drop(self.run);
        while self.says.recv().is_ok() {}
        ended.outcome
    }
}

#[track_caller]
fn assert_goes_on(heap_mib: usize, body: &str) {
    let outcome = Actor::start(1, heap_mib, body).outcome();
    assert!(
        matches!(outcome, Outcome::Ok(_)),
        "{outcome:?} for {body} with {heap_mib} MiB"
    );
}

/// In pieces, so that no array has to grow.
fn keeps(count: usize, object: &str) -> String {
    format!(
        "for (let i = 0; i < {count}; i += 1000) {{
           const some = new Array(1000);
           for (let k = 0; k < 1000; k++) some[k] = {object};
           kept.push(some);
         }}"
    )
}

const SMALL: &str = "new Temporal.PlainTime()";

#[test]
fn a_program_that_keeps_too_many_ends_and_its_neighbour_goes_on() {
    assert_goes_on(256, &keeps(1_000_000, SMALL));

    let neighbour = Actor::start(1, 16, "await host.go();");
    let call = neighbour.waits();
    // More than one may have whose collections took long, as they can on a busy machine.
    let outcome = Actor::start(2, 256, &keeps(2_900_000, SMALL)).outcome();
    assert_eq!(outcome, Outcome::Limit("memory"));
    neighbour.go(call);
    let outcome = neighbour.outcome();
    assert!(matches!(outcome, Outcome::Ok(_)), "{outcome:?}");
}

const ALL: [&str; 8] = [
    "new Temporal.Duration(1)",
    "new Temporal.Instant(1n)",
    "new Temporal.PlainDate(2000, 1, 1)",
    "new Temporal.PlainDateTime(2000, 1, 1)",
    "new Temporal.PlainMonthDay(1, 1)",
    "new Temporal.PlainTime(1)",
    "new Temporal.PlainYearMonth(2000, 1)",
    "new Temporal.ZonedDateTime(1n, 'UTC')",
];

/// What V8 has not collected yet is no reason to stop a program.
#[test]
fn a_program_that_drops_them_goes_on() {
    std::thread::scope(|threads| {
        for buffers in [0, 60, 100] {
            threads.spawn(move || {
                for object in ALL {
                    let body = format!(
                        "for (let i = 0; i < {buffers}; i++) kept.push(new Uint8Array(1 << 20).fill(1));
                         for (let i = 0; i < 1_500_000; i++) {object};"
                    );
                    assert_goes_on(128, &body);
                }
            });
        }
    });
}

/// It keeps nearly as much as it may and drops the rest, so it is past the mark again and again, and never after a collection.
#[test]
fn a_program_that_keeps_many_and_drops_more_goes_on() {
    let body = format!(
        "{} for (let i = 0; i < 1_500_000; i++) {SMALL};",
        keeps(1_300_000, SMALL)
    );
    assert_goes_on(256, &body);
}

/// What has outlived one collection can be garbage at the next.
#[test]
fn a_program_that_drops_what_it_kept_goes_on() {
    for buffers in [400_000, 600_000] {
        let body = format!(
            "{} kept.length = 0; {}",
            keeps(1_400_000, SMALL),
            keeps(buffers, "new ArrayBuffer(0)")
        );
        assert_goes_on(256, &body);
    }
}
