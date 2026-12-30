//! A process whose memory stays past its bound while short programs come one after the other, with breaks between them in
//! which it has none: <https://github.com/rifty-labs/isotape/issues/392>. Alone in its file, and so in its process: there is
//! one bound for all.
//!
//! The watchdog looks at the memory of the process only while programs run. Each program here gets exactly one look: the
//! next one waits in `held` until the program has ended and the next has begun. So no test needs a clock: which look a
//! program gets is counted. Nor does it wait for the break: it is as short as the test likes, see
//! [`isotape_core::breaks_after`].
//!
//! How much ended programs can leave in a process nobody has shown (#392), so the figure for its memory is made up: this shows
//! what follows from such looks, not that a program can bring them about.
#![cfg(feature = "ptrcomp")]

mod common;

use std::io;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use common::model::Model;
use common::{Ended, Outcome, small};
use isotape_core::{Answer, Lost, Outlet, Program};
use isotape_protocol::Violation;

const MIB: u64 = 1024 * 1024;

/// How many looks have begun to ask how much the process holds, and how many may.
static LOOKS: AtomicU32 = AtomicU32::new(0);
static MAY_LOOK: AtomicU32 = AtomicU32::new(0);
/// How much it holds, in MiB.
static HOLDS: AtomicU64 = AtomicU64::new(0);

/// How much the process holds, once the look may have it.
fn held() -> io::Result<u64> {
    let look = LOOKS.fetch_add(1, Ordering::SeqCst) + 1;
    while look > MAY_LOOK.load(Ordering::SeqCst) {
        thread::yield_now();
    }
    Ok(HOLDS.load(Ordering::SeqCst) * MIB)
}

#[derive(Debug, PartialEq)]
enum Said {
    Call(u32),
    WornOut(u32),
    Ended(Outcome),
}

struct Line(mpsc::Sender<Said>);

impl Outlet for Line {
    fn call(&self, call: u32, _: &mut Vec<u8>) {
        self.0.send(Said::Call(call)).unwrap();
    }
    fn leaving(&self, why: Lost) {
        eprintln!("a program was lost: {why:?}");
        std::process::abort();
    }
    fn worn_out(&self, by: u32) {
        self.0.send(Said::WornOut(by)).unwrap();
    }
    fn ended(&self, body: Vec<u8>) {
        self.0
            .send(Said::Ended(Ended::read(&body).outcome))
            .unwrap();
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("{violation}")
    }
}

/// Waits for an answer, and then comes to its end at once.
fn short() -> Program {
    let code = "export default async (_, { f }) => { await f().catch(() => {}); return 1 }";
    Program::new(code).host_function("f").limits(small())
}

const DONE: Said = Said::Ended(Outcome::Ok(Model::Number(1.0)));

/// Runs a [`short`] program while the watchdog looks once, and returns what the process said of it, but its call. The next
/// look waits for the next program.
fn with_one_look() -> Vec<Said> {
    let (says, hears) = mpsc::channel();
    let run = isotape_core::start(short(), Line(says)).unwrap();
    // The program runs, so the watchdog watches it.
    let Said::Call(call) = hears.recv().unwrap() else {
        panic!("no call");
    };
    // The look that waits, or the first.
    let look = MAY_LOOK.fetch_add(1, Ordering::SeqCst) + 1;
    // When the next one asks, this one is over, and what it has done is said.
    while LOOKS.load(Ordering::SeqCst) <= look {
        thread::yield_now();
    }
    run.answer(call, Answer::Failed);
    // Not until the outlet is gone: the look that waits keeps it.
    let mut said = Vec::new();
    while !said.ends_with(&[DONE]) {
        said.push(hears.recv().unwrap());
    }
    said
}

/// The program of a tenant comes to its end before a second look, and the next comes after a break. Once the look of before
/// did not count after a break, and so the process took such programs for as long as the tenant liked, whatever it held.
#[test]
fn a_process_found_past_its_bound_before_and_after_a_break_takes_no_more_runs() {
    // Beside the limits of the run, which are less than 200 MiB.
    isotape_core::bound_process_at(100 << 20, 0, held);
    isotape_core::breaks_after(Duration::ZERO);

    // Whatever the process holds in a break, it is reused if that has gone when the next program is there.
    HOLDS.store(600, Ordering::SeqCst);
    assert_eq!(with_one_look(), [DONE]);
    HOLDS.store(10, Ordering::SeqCst);
    assert_eq!(with_one_look(), [DONE]);

    // Past the bound once is nothing: memory comes and goes.
    HOLDS.store(600, Ordering::SeqCst);
    assert_eq!(with_one_look(), [DONE]);
    // Twice is enough, with a break between them. Nobody has to stop for that look: the program that has just come ends as it
    // would have. The process names nobody.
    assert_eq!(with_one_look(), [Said::WornOut(0), DONE]);

    // The next one goes to another process.
    let (says, hears) = mpsc::channel();
    drop(isotape_core::start(short(), Line(says)).unwrap());
    let said: Vec<Said> = hears.iter().collect();
    assert_eq!(said, [Said::Ended(Outcome::NotBegun)]);
    MAY_LOOK.store(u32::MAX, Ordering::SeqCst);
}
