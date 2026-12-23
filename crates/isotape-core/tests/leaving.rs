//! Alone in its file, and so in its process: it loses a program, and nothing begins there any more.

mod common;

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use common::{Ended, Outcome, program, small};
use isotape_core::{Error, Limits, Outlet, Program, Snapshot};
use isotape_protocol::Violation;

#[derive(Debug, PartialEq)]
enum Said {
    Leaving,
    Ended(&'static str, Outcome),
}

/// Starts another program while it says that the process is leaving.
struct Line {
    name: &'static str,
    said: mpsc::Sender<Said>,
}

impl Outlet for Line {
    fn call(&self, _: u32, _: &mut Vec<u8>) {
        unreachable!("no host functions");
    }
    fn leaving(&self) {
        let next = Line {
            name: "next",
            said: self.said.clone(),
        };
        isotape_core::start(program("export default 42"), next).unwrap();
        // Time for it to begin, if it could.
        for _ in 0..100_000 {
            thread::yield_now();
        }
        self.said.send(Said::Leaving).unwrap();
    }
    fn ended(&self, body: Vec<u8>) {
        let ended = Ended::read(&body);
        self.said
            .send(Said::Ended(self.name, ended.outcome))
            .unwrap();
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("{violation}")
    }
}

#[test]
fn nothing_begins_once_the_process_says_that_it_is_leaving() {
    let (said, hears) = mpsc::channel();
    let endless = "[].indexOf.call({ length: 2 ** 53 - 1 }, 1)";
    let endless = Program::new(endless).limits(Limits {
        wall_time: Duration::from_millis(50),
        ..small()
    });
    isotape_core::start(endless, Line { name: "lost", said }).unwrap();

    let mut said: Vec<Said> = hears.iter().take(3).collect();
    // On a busy machine this end can come before anybody knows that the program is lost.
    let end = Said::Ended("lost", Outcome::Limit("wall"));
    let at = said.iter().position(|it| *it == end);
    said.remove(at.unwrap_or_else(|| panic!("{said:?}")));
    assert_eq!(
        said,
        [Said::Leaving, Said::Ended("next", Outcome::NotBegun)]
    );

    // It cannot try its snapshot, and must not call it good.
    let snapshot = Snapshot::build("globalThis.x = 1");
    assert!(matches!(snapshot, Err(Error::SnapshotNotProven)));
}
