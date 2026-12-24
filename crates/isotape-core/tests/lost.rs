//! The ways a program can take its thread with it, all at once. Alone in its file, and so in its
//! process: nothing begins there any more afterwards.
//!
//! One is missing, the full stack. A test in `run.rs` fills it, and `hostile.rs` of the worker does it
//! with programs.

mod common;

use std::sync::mpsc;
use std::time::Duration;

use common::{Ended, small, string};
use isotape_core::{Answer, Limits, Lost, Outlet, Program, Run};
use isotape_protocol::Violation;

#[derive(Debug)]
enum Said {
    Call(usize, u32),
    Leaving(usize, Lost),
    Ended(usize, Ended),
}

struct Line {
    program: usize,
    said: mpsc::Sender<Said>,
}

impl Outlet for Line {
    fn call(&self, call: u32, _: &mut Vec<u8>) {
        self.said.send(Said::Call(self.program, call)).unwrap();
    }
    fn leaving(&self, why: Lost) {
        self.said.send(Said::Leaving(self.program, why)).unwrap();
    }
    fn worn_out(&self, _: u32) {
        panic!("nothing was left behind");
    }
    fn ended(&self, body: Vec<u8>) {
        let ended = Ended::read(&body);
        self.said.send(Said::Ended(self.program, ended)).unwrap();
    }
    fn back(&self) {
        panic!("a lost thread does not come back");
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("{violation}")
    }
}

#[test]
fn a_lost_program_reports_its_limit_and_its_neighbour_goes_on() {
    let ways = [
        // V8 wants to end the process, and only prints why.
        (
            "'a'.repeat(2 ** 28).split('')",
            "memory",
            &[Lost::ArrayTooLong][..],
        ),
        // The heap is full inside one call. A single piece does not fit,
        (
            "'a'.repeat(2 ** 28).replace(/a/g, 'bb')",
            "memory",
            &[Lost::OutOfMemory],
        ),
        // or it fills up, and it depends on the machine what is over first: the memory, or the time to stop.
        (
            "new Array(2 ** 28).fill(0)",
            "memory",
            &[Lost::OutOfMemory, Lost::DidNotStop],
        ),
        // V8 does not look for the stop.
        (
            "[].indexOf.call({ length: 2 ** 53 - 1 }, 1)",
            "cpu",
            &[Lost::DidNotStop],
        ),
    ];
    let neighbour = ways.len();

    let (said, hears) = mpsc::channel();
    let runs: Vec<Run> = ways
        .into_iter()
        .chain([("return 'still here'", "", &[][..])])
        .enumerate()
        .map(|(program, (way, limit, _))| {
            let code = format!("export default async (_, host) => {{ await host.go(); {way} }}");
            let started = Program::new(code).host_function("go").limits(Limits {
                heap_bytes: 64 << 20,
                // On a busy machine this goes on while a program waits for its turn.
                wall_time: Duration::from_secs(120),
                // Enough to fill the heap many times. A program that goes on for longer has gone wrong.
                cpu_time: match limit {
                    "cpu" => Duration::from_secs(1),
                    _ => Duration::from_secs(15),
                },
                ..small()
            });
            let said = said.clone();
            isotape_core::start(started, Line { program, said }).unwrap()
        })
        .collect();

    // Nothing begins once the first is lost, so all have to be there before.
    let mut calls = vec![0; runs.len()];
    for _ in &runs {
        match hears.recv().unwrap() {
            Said::Call(program, call) => calls[program] = call,
            other => panic!("{other:?}"),
        }
    }
    let go = |program: usize| {
        let value = Answer::Value(common::input(&string("go")));
        runs[program].answer(calls[program], value);
    };
    (0..neighbour).for_each(go);

    // In any order: the end is said after a second, and that a thread is lost once it is known.
    let mut has_left = vec![false; neighbour];
    let mut open = vec![true; neighbour];
    while open.contains(&true) || has_left.contains(&false) {
        match hears.recv().unwrap() {
            Said::Leaving(program, why) => {
                assert!(
                    ways[program].2.contains(&why),
                    "{why:?} {:?}",
                    ways[program]
                );
                has_left[program] = true;
            }
            Said::Ended(program, ended) => {
                ended.assert_limit(ways[program].1);
                assert!(ended.stays, "{:?}", ways[program]);
                assert!(std::mem::take(&mut open[program]), "{:?}", ways[program]);
            }
            other => panic!("{other:?}"),
        }
    }
    go(neighbour);
    loop {
        match hears.recv().unwrap() {
            Said::Leaving(..) => {}
            Said::Ended(program, ended) => {
                assert_eq!(program, neighbour);
                return ended.assert_value("\"still here\"");
            }
            other => panic!("{other:?}"),
        }
    }
}
