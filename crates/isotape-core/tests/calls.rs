//! When the outlet is told that a program waits.

mod common;

use std::sync::mpsc;

use common::Ended;
use isotape_core::{Answer, Answered, Lost, Outlet, Program};
use isotape_protocol::Violation;

#[derive(Debug, PartialEq)]
enum Said {
    Call(u32),
    Waits,
    Taken(u32),
    Ended,
}

struct Line(mpsc::Sender<Said>);

impl Outlet for Line {
    fn call(&self, call: u32, _: &mut Vec<u8>) {
        self.0.send(Said::Call(call)).unwrap();
    }
    fn waits(&self) {
        self.0.send(Said::Waits).unwrap();
    }
    fn taken(&self, bytes: u32) {
        self.0.send(Said::Taken(bytes)).unwrap();
    }
    fn leaving(&self, _: Lost) {
        panic!("a program did not stop");
    }
    fn worn_out(&self, _: u32) {
        panic!("nothing was left behind");
    }
    fn ended(&self, body: Vec<u8>) {
        Ended::read(&body).assert_value("1");
        self.0.send(Said::Ended).unwrap();
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("{violation}");
    }
}

/// Whoever holds calls back sends them then. If the core did not say it, they would still arrive, but
/// later: so this is the only place where that shows.
#[test]
fn a_program_says_that_it_waits_once_after_calls_it_makes_together_and_which_answers_it_took() {
    let (says, hears) = mpsc::channel();
    let program = Program::new(
        "export default async (_, { f }) => {
           await Promise.allSettled([f(), f(), f()]);
           f();
           return 1;
         }",
    )
    .host_function("f");
    let run = isotape_core::start(program, Line(says)).unwrap();
    let calls = [(); 4].map(|()| hears.recv().unwrap());
    assert_eq!(
        calls,
        [Said::Call(1), Said::Call(2), Said::Call(3), Said::Waits]
    );
    run.answer_all([1, 2, 3].map(|call| Answered {
        call,
        answer: Answer::Failed,
        bytes: call * 100,
    }));
    // It has the outlet, and nothing more comes once that is gone.
    drop(run);
    let rest: Vec<_> = hears.iter().collect();
    let taken = [100, 200, 300].map(Said::Taken);
    let end = [Said::Call(4), Said::Ended];
    assert_eq!(
        rest,
        taken.into_iter().chain(end).collect::<Vec<_>>(),
        "one wake for them all"
    );
}
