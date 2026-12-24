//! Programs that hold much are asked to collect their garbage. What the process holds counts, and so do the collections, so the
//! tests take turns.

mod common;

use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
use std::time::Duration;

use common::{Ended, Outcome, show, string};
use isotape_core::{Answer, Limits, Lost, Outlet, Program, Run, counts};
use isotape_protocol::Violation;

const MIB: usize = 1 << 20;

fn alone() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    TURN.lock().unwrap_or_else(PoisonError::into_inner)
}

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

/// A program that may wait for the test with `await host.go()`.
struct Actor {
    run: Run,
    says: mpsc::Receiver<Said>,
}

impl Actor {
    fn start(tenant: u32, body: &str) -> Self {
        let long = Duration::from_secs(120);
        let program = Program::new(format!("export default async (_, host) => {{ {body} }}"))
            .tenant(tenant)
            .host_function("go")
            .limits(Limits {
                heap_bytes: 1024 * MIB,
                array_buffer_bytes: 1024 * MIB,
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
            .answer(call, Answer::Value(common::input(&string("go"))));
    }

    #[track_caller]
    fn assert_ends_with(self, expected: &str) {
        let Said::Ended(ended) = self.says.recv().unwrap() else {
            panic!("it waits for the test")
        };
        let Outcome::Ok(value) = &ended.outcome else {
            panic!("{:?}", ended.outcome)
        };
        assert_eq!(show(value), expected);
        // Until its isolate is gone too.
        drop(self.run);
        while self.says.recv().is_ok() {}
    }

    fn has_ended(&self) -> bool {
        self.says.try_recv().is_ok()
    }
}

fn collected() -> u32 {
    counts().collected_when_asked
}

/// Holds the last 250 MB of what it makes, and makes five times that.
const CHURNS: &str = "const last = [];
    for (let i = 0; i < 12_500; i++) last[i % 2500] = new Array(12_500).fill(1.5);
    return last.length";

/// One long loop, with no `await` in it. From <https://github.com/rifty-labs/isotape/issues/56>.
#[test]
fn a_loop_that_never_waits_is_reached() {
    let _alone = alone();
    let before = collected();
    let program = "const N = 100_000, w = new Array(N);
        for (let i = 0; i < 2e7; i++) w[i % N] = { a: i, b: [i, i + 1] };
        return w.reduce((sum, { a, b }) => sum + b[1] - a, 0)";
    Actor::start(1, program).assert_ends_with("100000");
    assert!(collected() > before);
}

/// So is one that waits for its host. It does not even wake up for it.
#[test]
fn a_program_that_waits_is_reached() {
    let _alone = alone();
    let before = collected();
    // Less than what makes the process look for garbage.
    let waits = Actor::start(
        1,
        "let all = Array.from({ length: 50 }, () => new ArrayBuffer(1e6));
        const dropped = new WeakRef(all);
        all = null;
        await host.go();
        return dropped.deref() === undefined",
    );
    let call = waits.waits();
    assert_eq!(collected(), before);
    // Now it is more, and nearly all of that can be garbage of the first.
    let other = Actor::start(
        1,
        "const all = Array.from({ length: 24 }, () => new ArrayBuffer(1e6));
        // It says what it holds when V8 has collected, if only a little.
        let last;
        for (let i = 0; i < 5e6; i++) last = { i };
        await host.go();
        return all.length",
    );
    let other_call = other.waits();
    while collected() == before {
        assert!(!waits.has_ended());
        std::thread::yield_now();
    }
    waits.go(call);
    waits.assert_ends_with("true");
    other.go(other_call);
    other.assert_ends_with("24");
}

#[test]
fn dropped_buffers_count_too() {
    let _alone = alone();
    let before = collected();
    let program = "const last = [];
        for (let i = 0; i < 3000; i++) last[i % 40] = new ArrayBuffer(1e6);
        return last.length";
    Actor::start(1, program).assert_ends_with("40");
    assert!(collected() > before);
}

/// The other one is asked again and again. This one took nothing since it was asked.
#[test]
fn a_tenant_that_keeps_the_process_full_does_not_make_a_neighbour_collect_again() {
    let _alone = alone();
    let honest = Actor::start(
        2,
        "const kept = Array.from({ length: 400 }, () => new Array(12_500).fill(1.5));
        const isCollected = async () => {
            const it = new WeakRef({});
            await host.go();
            return it.deref() === undefined;
        };
        return [await isCollected(), await isCollected(), kept.length]",
    );
    for _ in 0..2 {
        let call = honest.waits();
        let before = collected();
        Actor::start(1, CHURNS).assert_ends_with("2500");
        assert!(collected() > before);
        honest.go(call);
    }
    honest.assert_ends_with("[true, false, 400]");
}
