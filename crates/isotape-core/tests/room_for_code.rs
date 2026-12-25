//! V8 has one range for the machine code of all programs of a process. It reserves that with the first isolate, which
//! decides how long it is, and ends the process when it is full. So it has to be whole, whatever comes first.
//! Each test needs a process of its own.
#![cfg(feature = "ptrcomp")]

mod common;

use std::process::Command;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use common::{Ended, Outcome, prepare, start};
use isotape_core::{
    Limits, Lost, Outlet, Program, Setup, Snapshot, counts, javascript_code,
    javascript_code_reserved, warm_up,
};
use isotape_protocol::Violation;

const MIB: usize = 1 << 20;

/// V8 cannot have more: its jumps do not reach further.
const WHOLE: usize = if cfg!(target_arch = "aarch64") {
    256 * MIB
} else {
    512 * MIB
};

/// Set in the process that is alone to the number of the one that waits for it.
const ALONE: &str = "ISOTAPE_TEST_ALONE";

/// Says how a program ends, and how much machine code there is then. Its isolate is still there.
struct Measured(mpsc::Sender<(Vec<u8>, usize)>);

impl Outlet for Measured {
    fn call(&self, _: u32, _: &mut Vec<u8>) {
        unreachable!("no host functions");
    }
    fn leaving(&self, why: Lost) {
        // On another thread than the test, which waits.
        eprintln!("the program is lost: {why:?}");
        std::process::abort();
    }
    fn worn_out(&self, _: u32) {}
    fn ended(&self, body: Vec<u8>) {
        self.0.send((body, javascript_code())).unwrap();
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("{violation}")
    }
}

/// A process in which `comes_first` was there first runs a program with the usual limit for the heap and about 100 MiB of machine
/// code, beside another one.
fn has_room_after(name: &str, comes_first: impl FnOnce()) {
    if std::env::var_os(ALONE).is_none() {
        let ended = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env(ALONE, std::process::id().to_string())
            .output()
            .unwrap();
        assert!(ended.status.success(), "{ended:?}");
        let said = String::from_utf8_lossy(&ended.stdout);
        assert!(said.contains("1 passed"), "{said}");
        return;
    }
    comes_first();
    assert_eq!(javascript_code_reserved(), WHOLE);
    let long = Limits {
        cpu_time: Duration::from_secs(120),
        wall_time: Duration::from_secs(120),
        ..Limits::default()
    };
    let neighbour =
        Program::new("await new Promise((done) => setTimeout(done, 1e6))").limits(long.clone());
    let neighbour = start(neighbour).unwrap();
    let hungry = Program::new(
        "const word = (n) => {
            let w = '';
            for (let k = 0; k < 6; k++) { w += String.fromCharCode(97 + n % 26); n = (n * 31 + 17) >>> 0 }
            return w;
        };
        const all = [];
        // V8 drops the code of an expression that is not used for a while.
        const use = (it) => it.test('zzzz qqqq xxxx');
        for (let i = 0; i < 400; i++) {
            const words = Array.from({ length: 2000 }, (_, j) => word((i * 7919 + j * 104729 + 12345) >>> 0));
            const it = new RegExp(words.join('|'));
            use(it); use(it);
            all.push(it);
            if (i % 20 === 0) all.forEach(use);
        }
        export default all.length",
    );
    let (says, ends) = mpsc::channel();
    let run = isotape_core::start(hungry.limits(long), Measured(says)).unwrap();
    // If V8 has no room for the code, this process ends here.
    let (body, code) = ends.recv().unwrap();
    Ended::read(&body).assert_value("400");
    assert!(code > 80 * MIB, "{code}");
    drop(run);
    assert!(ends.recv().is_err(), "a run ends once");
    neighbour.cancel();
    let end = neighbour.end();
    assert!(matches!(end.outcome, Outcome::Cancelled), "{end:?}");
    neighbour.gone();
}

fn smallest() -> Limits {
    Limits {
        heap_bytes: Limits::MIN_HEAP_BYTES,
        ..Limits::default()
    }
}

fn runs(program: Program) {
    let run = start(program.limits(smallest())).unwrap();
    run.end().assert_value("1");
    run.gone();
}

#[test]
fn after_the_warming_up() {
    has_room_after("after_the_warming_up", || {
        warm_up().unwrap();
        // It returns before that is done, and the context is the last of it.
        while counts().contexts == 0 {
            std::thread::yield_now();
        }
    });
}

#[test]
fn after_a_program_with_the_smallest_heap() {
    has_room_after("after_a_program_with_the_smallest_heap", || {
        runs(Program::new("export default 1"));
    });
}

#[test]
fn after_a_setup_with_the_smallest_heap() {
    has_room_after("after_a_setup_with_the_smallest_heap", || {
        let end = prepare(Setup::new("globalThis.kept = 1").limits(smallest()));
        assert!(matches!(end.outcome, Outcome::Environment(_)), "{end:?}");
    });
}

#[test]
fn after_a_program_that_starts_from_a_state() {
    // Another process has stored it, as in the service. Others may run this test at the same time.
    let parent = std::env::var(ALONE).ok();
    let id = parent
        .clone()
        .unwrap_or_else(|| std::process::id().to_string());
    let file = format!("{}/room_for_code-{id}.state", env!("CARGO_TARGET_TMPDIR"));
    if parent.is_none() {
        let setup = Setup::new("globalThis.kept = 1").limits(smallest());
        match prepare(setup).outcome {
            Outcome::Environment(state) => std::fs::write(&file, state).unwrap(),
            other => panic!("no state: {other:?}"),
        }
    }
    has_room_after("after_a_program_that_starts_from_a_state", || {
        let state = std::fs::read(&file).unwrap();
        // SAFETY: this test has just stored it, with the same build.
        let state = unsafe { Snapshot::from_state(Arc::new(state)) }.unwrap();
        runs(Program::new("export default kept").snapshot(&state));
    });
    if parent.is_none() {
        std::fs::remove_file(&file).unwrap();
    }
}
