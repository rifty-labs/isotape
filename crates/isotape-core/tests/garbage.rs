//! Programs of a tenant that hold much are asked to collect their garbage. The collections are counted for the whole process, so
//! the tests take turns.

mod common;

use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
use std::time::Duration;

use common::{Ended, Outcome, model::Model, show, string};
use isotape_core::{Answer, Limits, Lost, Outlet, Program, Run, counts, looks};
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
        Self::with_heap(1024 * MIB, tenant, body)
    }

    fn with_heap(heap_bytes: usize, tenant: u32, body: &str) -> Self {
        Self::of(heap_bytes, tenant, body, |program| program)
    }

    fn of(
        heap_bytes: usize,
        tenant: u32,
        body: &str,
        with: impl FnOnce(Program) -> Program,
    ) -> Self {
        let long = Duration::from_secs(120);
        let program = Program::new(format!(
            "export default async (input, host) => {{ {body} }}"
        ))
        .tenant(tenant)
        .host_function("go")
        .limits(Limits {
            heap_bytes,
            array_buffer_bytes: 1024 * MIB,
            wall_time: long,
            // Beyond the other: the watchdog looks at everybody when either may be over, and nobody is to be asked
            // for that alone. Whoever waits for something that does not come ends with `wall` then.
            cpu_time: 2 * long,
            ..Limits::default()
        });
        let (line, says) = mpsc::channel();
        let run = isotape_core::start(with(program), Line(line)).unwrap();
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
        assert_eq!(self.result(), expected);
    }

    #[track_caller]
    fn result(self) -> String {
        let Said::Ended(ended) = self.says.recv().unwrap() else {
            panic!("it waits for the test")
        };
        let Outcome::Ok(value) = &ended.outcome else {
            panic!("{:?}", ended.outcome)
        };
        // Until its isolate is gone too.
        drop(self.run);
        while self.says.recv().is_ok() {}
        show(value)
    }

    fn has_ended(&self) -> bool {
        self.says.try_recv().is_ok()
    }

    /// Until somebody has collected after `before`. If nobody is ever asked, this one ends with `wall`.
    #[track_caller]
    fn runs_until_asked(&self, before: u32) {
        while collected() == before {
            assert!(!self.has_ended(), "nobody was asked");
            std::thread::yield_now();
        }
    }

    #[track_caller]
    fn assert_can_be_cancelled(self) {
        self.run.cancel();
        let Ok(Said::Ended(ended)) = self.says.recv() else {
            panic!("it calls nothing")
        };
        assert!(
            matches!(ended.outcome, Outcome::Cancelled),
            "{:?}",
            ended.outcome
        );
    }
}

fn collected() -> u32 {
    counts().collected_when_asked
}

/// A program with no `await` in it. From <https://github.com/rifty-labs/isotape/issues/56>. It loops without an end, so it cannot be
/// over before the watchdog looks, and it holds 80 MiB for as long as that takes. With much more V8 would collect of its own
/// accord, and nobody would have to be asked.
#[test]
fn a_loop_that_never_waits_is_reached() {
    let _alone = alone();
    let before = collected();
    let program = "const one = new Array(1000).fill(0.5);
        let all = Array.from({ length: 8200 }, () => one.slice());
        // The program says what it holds when V8 collects the small garbage.
        let last;
        for (let i = 0; i < 2e6; i++) last = [i];
        all = null;
        for (;;);";
    let program = Actor::start(1, program);
    program.runs_until_asked(before);
    program.assert_can_be_cancelled();
}

/// So is one that waits for its host. It does not even wake up for it. Neither of the two has collected anything before, so
/// they say what they hold because they wait.
#[test]
fn a_program_that_waits_is_reached() {
    let _alone = alone();
    let before = collected();
    // Less than what makes isotape look for garbage.
    let start = || {
        let program = Actor::start(
            1,
            "let all = Array.from({ length: 50 }, () => new ArrayBuffer(1e6));
            const dropped = new WeakRef(all);
            all = null;
            await host.go();
            return dropped.deref() === undefined",
        );
        let call = program.waits();
        (program, call)
    };
    let first = start();
    assert_eq!(collected(), before);
    // Now it is more. The first one to collect leaves less than that.
    let second = start();
    while collected() == before {
        assert!(!first.0.has_ended() && !second.0.has_ended());
        std::thread::yield_now();
    }
    let ended = [first, second].map(|(program, call)| {
        program.go(call);
        program.result()
    });
    assert!(ended.contains(&"true".to_owned()), "{ended:?}");
}

/// The heap of this one stays small. It drops them in a loop, and is not over before it was asked.
#[test]
fn dropped_buffers_count_too() {
    let _alone = alone();
    let before = collected();
    let program = "const last = [];
        for (let i = 0; i < 1000; i++) last[i % 40] = new ArrayBuffer(1e6);
        await host.go();
        return last.length";
    let program = Actor::start(1, program);
    let call = program.waits();
    program.runs_until_asked(before);
    program.go(call);
    program.assert_ends_with("40");
}

/// It has dropped nothing yet when it begins.
#[test]
fn a_program_does_not_collect_for_its_input() {
    let _alone = alone();
    let before = collected();
    let input = common::input(&Model::Bytes(vec![1; 100 << 20]));
    let first = Actor::of(
        1024 * MIB,
        1,
        "await host.go(); return input.length",
        |program| program.input(input),
    );
    let call = first.waits();
    // The watchdog looks at both before it asks this one.
    let second = Actor::start(
        2,
        "let all = Array.from({ length: 100 }, () => new ArrayBuffer(1e6));
        all = null;
        await host.go();
        return 1",
    );
    let other = second.waits();
    while collected() == before {
        assert!(!first.has_ended() && !second.has_ended());
        std::thread::yield_now();
    }
    first.go(call);
    first.assert_ends_with("104857600");
    second.go(other);
    second.assert_ends_with("1");
    assert_eq!(collected(), before + 1);
}

/// V8 could take so long with its heap that the program would not hear in time that it has to stop. The array is more than
/// isotape allows for that, in one step, so no collection before has seen a smaller part of it.
#[test]
fn a_program_with_a_large_heap_is_passed_over() {
    let _alone = alone();
    let before = collected();
    let drops = "let all = Array.from({ length: 100 }, () => new ArrayBuffer(1e6));
        all = null;
        await host.go();";
    let large = "const array = new Array(16 << 20).fill(0.5);";
    let first = Actor::start(1, &format!("{large} {drops} return array.length"));
    let call = first.waits();
    // The watchdog looks at both before it asks this one.
    let second = Actor::start(2, &format!("{drops} return 1"));
    let other = second.waits();
    while collected() == before {
        assert!(!first.has_ended() && !second.has_ended());
        std::thread::yield_now();
    }
    first.go(call);
    first.assert_ends_with("16777216");
    second.go(other);
    second.assert_ends_with("1");
    assert_eq!(collected(), before + 1);
}

/// The watchdog looks at every run of every tenant when it is woken, and nobody pays for that. This one takes and gives back more
/// than what is news to it, 2000 times.
#[test]
fn a_program_that_takes_and_gives_back_does_not_wake_the_watchdog_each_time() {
    let _alone = alone();
    let holds = Actor::start(
        1,
        "const all = Array.from({ length: 100 }, () => new ArrayBuffer(1e6));
        await host.go();
        return all.length",
    );
    let call = holds.waits();
    let before = looks();
    let swings = "for (let i = 0; i < 2000; i++) {
            const buffer = new ArrayBuffer(9 << 20);
            await new Promise((done) => setTimeout(done, 0));
            buffer.transfer(0);
            await new Promise((done) => setTimeout(done, 0));
        }
        return 1";
    Actor::start(2, swings).assert_ends_with("1");
    // About 20, more on a slow machine. If each time woke it there would be 1700 and more.
    let looks = looks() - before;
    assert!(looks < 1000, "{looks}");
    holds.go(call);
    holds.assert_ends_with("100");
}

/// What it has made since its last small collection is no reason to ask it: the next one takes that for much less.
#[test]
fn a_program_is_not_asked_each_time_for_what_it_has_just_dropped() {
    let _alone = alone();
    let holds = Actor::start(
        1,
        "const buffer = new ArrayBuffer(70 << 20); await host.go(); return buffer.byteLength",
    );
    let call = holds.waits();
    let before = collected();
    let drops = Actor::start(
        1,
        "const make = () => Array.from({ length: 4_000 }, (_, i) => ({ a: i, b: [i, i + 1] }));
        let n = 0;
        for (let i = 0; i < 200; i++) {
            for (let k = 0; k < 20; k++) n += make().length;
            await host.go();
        }
        return n",
    );
    for _ in 0..200 {
        drops.go(drops.waits());
    }
    drops.assert_ends_with("16000000");
    // One, mostly. It makes less than 1000 MiB in all, and the part for new objects has at least 1 MiB. So there are less than 1000 small
    // collections, and each finds no more than 4,000 objects alive, a quarter of a MiB. Were all of that garbage, it would be worth 16
    // full ones. What is alive all at once is another matter: see `what_small_collections_take_is_no_reason_to_ask` in `run.rs`.
    let asked = collected() - before;
    assert!(asked < 20, "{asked}");
    holds.go(call);
    holds.assert_ends_with("73400320");
}

/// It hears that only after the collections, and has a second for it among strangers. Else its thread is lost, and with it
/// the process: `Line::leaving`. The arrays, one inside the other, come in one step, so nobody asks for less of them. V8 cannot
/// share the work of such a chain between its threads. There are only as many as take a tenth of that second or less, and the
/// buffers make it enough to be asked. With 45 of them V8 would collect of its own accord if the watchdog looks late.
#[test]
fn a_program_that_is_stopped_while_it_collects_keeps_its_thread() {
    let _alone = alone();
    let beside = Actor::start(2, "await host.go(); return 1");
    let call = beside.waits();
    let before = collected();
    let program = "const buffers = Array.from({ length: 35 }, () => new ArrayBuffer(1e6));
        const N = 1e6, chain = JSON.parse('['.repeat(N) + ']'.repeat(N));
        for (;;) if (chain.length + buffers.length === 0) return 1";
    let stopped = Actor::of(1024 * MIB, 1, program, Program::among_strangers);
    stopped.runs_until_asked(before);
    stopped.assert_can_be_cancelled();
    assert_eq!(collected(), before + 1);
    beside.go(call);
    beside.assert_ends_with("1");
}

/// Its neighbour holds more than that all the time, and has nothing to collect.
#[test]
fn a_tenant_that_holds_much_does_not_make_a_neighbour_collect() {
    let _alone = alone();
    let before = collected();
    let holds = Actor::start(
        1,
        "const all = Array.from({ length: 100 }, () => new ArrayBuffer(1e6));
        await host.go();
        return all.length",
    );
    let call = holds.waits();
    while collected() == before {
        assert!(!holds.has_ended());
        std::thread::yield_now();
    }
    let before = collected();
    // Nearly all it makes lives long enough to stay until a full collection. It has room for less than isotape looks at.
    // With one mark for all tenants it was asked 17 times.
    let churns = "const N = 100_000, last = new Array(N);
        for (let i = 0; i < 5e6; i++) last[i % N] = { a: i, b: [i, i + 1] };
        return last.length";
    Actor::with_heap(56 * MIB, 2, churns).assert_ends_with("100000");
    assert_eq!(collected(), before);
    holds.go(call);
    holds.assert_ends_with("100");
}
