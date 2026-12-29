//! What the outlet is told of calls, and what their messages leave behind.

mod common;

use std::sync::mpsc;

use common::Ended;
use isotape_core::{Answer, Answered, Limits, Lost, Outlet, Program};
use isotape_protocol::{MAX_PAYLOAD, Violation};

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

/// The room that the message of a call has, or the message that says the end.
type Room = Result<(u32, usize), Vec<u8>>;

/// More than any small message here takes by itself.
const ROOM: usize = 1000;

/// Like the worker it keeps a message that does not go out at once.
struct Rooms(mpsc::Sender<Room>);

impl Outlet for Rooms {
    fn call(&self, call: u32, body: &mut Vec<u8>) {
        self.0.send(Ok((call, body.capacity()))).unwrap();
        if body.len() > MAX_PAYLOAD {
            drop(std::mem::take(body));
        } else {
            // To be known again.
            body.reserve_exact(ROOM);
        }
    }
    fn leaving(&self, _: Lost) {
        panic!("a program did not stop");
    }
    fn worn_out(&self, _: u32) {
        panic!("nothing was left behind");
    }
    fn ended(&self, body: Vec<u8>) {
        self.0.send(Err(body)).unwrap();
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("{violation}");
    }
}

/// No limit of the program counts the room of a message, so it must be gone with the message. The next call would get it, and
/// that shows it.
#[test]
fn a_small_message_leaves_its_room_to_the_next_and_a_large_one_none() {
    let mut kept = Vec::new();
    // In each the second call is the first that is sent after the large message was written.
    for (what, calls) in [
        ("small", "f();"),
        ("sent", "f(large);"),
        ("refused", "await f([large, Symbol()]).catch(() => {});"),
        ("too large", "await f([large, large]).catch(() => {});"),
        // Only one can be in flight.
        ("has to wait", "f(); f(); f(large); last = f;"),
    ] {
        let (says, hears) = mpsc::channel();
        let code = format!(
            "export default async (_, host) => {{
               const f = (value) => host.f(value).catch(() => {{}});
               const large = Array(4).fill('x'.repeat(2 ** 20));
               let last = () => {{}};
               {calls}
               f();
               await last();
               return 1;
             }}"
        );
        let program = Program::new(code.as_str())
            .host_function("f")
            .limits(Limits {
                host_calls: if what == "has to wait" { 1 } else { 64 },
                value_bytes: 5 << 20,
                ..Limits::default()
            });
        let run = isotape_core::start(program, Rooms(says)).unwrap();
        let mut rooms = Vec::new();
        let end = loop {
            match hears.recv().unwrap() {
                Err(end) => break end,
                Ok(room) => rooms.push(room),
            }
            run.answer_all([Answered {
                call: rooms.last().unwrap().0,
                answer: Answer::Failed,
                bytes: 1,
            }]);
        };
        Ended::read(&end).assert_value("1");
        // A small one leaves its room to the next, and that is not taken anew for each call.
        assert!(what != "small" || rooms[1].1 >= ROOM, "{rooms:?}");
        let (_, room) = rooms.iter().find(|(call, _)| *call == 2).unwrap();
        if *room > 2 * MAX_PAYLOAD {
            kept.push((what, rooms));
        }
    }
    assert!(kept.is_empty(), "{kept:?}");
}
