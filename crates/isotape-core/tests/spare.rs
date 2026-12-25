//! An isolate that is made before there is a run for it. That it goes when a run needs the room is in `heap_range.rs`. The counts are of the whole process, so each scene has a
//! process of its own.

mod common;

use std::process::Command;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use common::{Ended, Outcome, program, small, state};
use isotape_core::{
    Counts, KeptText, Limits, Lost, Outlet, Program, Run, counts, has_spare, keep_a_spare,
    keep_a_spare_beside,
};
use isotape_protocol::Violation;

const MIB: usize = 1 << 20;

/// Runs `scene` in a process of its own.
fn alone(name: &str, scene: fn()) {
    const CHILD: &str = "ISOTAPE_SCENE";
    if std::env::var(CHILD).is_ok_and(|it| it == name) {
        // Its clock must not decide what a scene finds.
        #[cfg(feature = "ptrcomp")]
        v8::V8::set_flags_from_string("--memory-pool-timeout=3600");
        keep_a_spare();
        return scene();
    }
    let ended = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, name)
        .output()
        .unwrap();
    assert!(
        ended.status.success(),
        "{}: {}{}",
        ended.status,
        String::from_utf8_lossy(&ended.stdout),
        String::from_utf8_lossy(&ended.stderr)
    );
}

macro_rules! scenes {
    ($($(#[$doc:meta])* fn $name:ident() $body:block)*) => {$(
        $(#[$doc])*
        #[test]
        fn $name() {
            alone(stringify!($name), || $body);
        }
    )*};
}

/// Isolates and contexts that were made on the way of a run, and those that were made ahead and went without one.
fn sums() -> [u32; 3] {
    let counts = counts();
    [
        counts.isolates - counts.isolates_ahead,
        counts.contexts - counts.contexts_ahead,
        counts.spares_dropped,
    ]
}

/// Runs the program until nothing of it is left. How it ended, what [`sums`] say more after it than before, and whether there
/// is a spare isolate now.
fn cost(program: Program) -> (Ended, [u32; 3], bool) {
    let before = sums();
    let ended = common::try_run(program).unwrap();
    let is_spare = has_spare();
    let after = sums();
    (ended, [0, 1, 2].map(|at| after[at] - before[at]), is_spare)
}

const MADE_ITS_OWN: [u32; 3] = [1, 1, 0];
const FOUND_ONE: [u32; 3] = [0, 0, 0];

/// Two plain runs with [`small`] limits, so there is a spare isolate.
#[track_caller]
fn warm() {
    for is_spare in [false, true] {
        let (_, cost, has_one) = cost(program("export default 1"));
        assert_eq!((cost, has_one), (MADE_ITS_OWN, is_spare));
    }
}

scenes! {
    fn a_run_makes_no_isolate_if_two_before_it_had_the_same_limits() {
        warm();
        let before = counts();
        for _ in 0..3 {
            let (ended, cost, has_one) = cost(program("export default 1"));
            ended.assert_value("1");
            assert_eq!((cost, has_one), (FOUND_ONE, true));
        }
        // As many as without: the work is the same, only earlier.
        let after = counts();
        assert_eq!(after.isolates - before.isolates, 3);
        assert_eq!(after.contexts - before.contexts, 3);
        // Our script too, and each program.
        assert_eq!(after.compiles - before.compiles, 6);
    }

    /// The thread can wait with it for ever, and would keep for as long what `malloc` has kept for it, with the pages around.
    fn its_thread_gives_back_what_the_run_has_left_before_it_makes_one() {
        warm();
        assert_eq!(counts().caches_emptied, 1);
        for made in 2..5 {
            assert_eq!(cost(program("export default 1")).1, FOUND_ONE);
            assert_eq!(counts().caches_emptied, made);
        }
    }

    /// The next run there can be another tenant's.
    fn among_strangers_each_thread_gives_back_what_the_run_has_left() {
        for run in 1..5 {
            // Other limits each time, so none is made ahead.
            let limits = Limits { heap_bytes: (16 + run as usize) * MIB, ..small() };
            let (_, cost, has_one) = cost(program("export default 1").limits(limits).among_strangers());
            assert_eq!((cost, has_one), (MADE_ITS_OWN, false));
            // Nobody waits for the thread, so the test has to.
            let began = Instant::now();
            while counts().caches_emptied < run && began.elapsed() < Duration::from_secs(20) {
                std::thread::yield_now();
            }
            assert_eq!(counts().caches_emptied, run);
        }
    }

    fn it_is_for_the_limits_it_was_made_with() {
        warm();
        let other = |heap: usize, buffers: usize| {
            program("export default 1").limits(Limits {
                heap_bytes: heap * MIB,
                array_buffer_bytes: buffers * MIB,
                ..small()
            })
        };
        // One alone changes nothing, and the spare one stays for the next that fits.
        for (heap, buffers) in [(17, 128), (16, 127), (18, 128)] {
            let (_, cost, has_one) = cost(other(heap, buffers));
            assert_eq!((cost, has_one), (MADE_ITS_OWN, true));
        }
        assert_eq!(cost(program("export default 1")).1, FOUND_ONE);
        // Now limits have changed with each run, so none is made.
        assert!(!has_spare());
        for (heap, buffers) in [(17, 128), (16, 127), (18, 128)] {
            let (_, cost, has_one) = cost(other(heap, buffers));
            assert_eq!((cost, has_one), (MADE_ITS_OWN, false));
        }
        // Others twice: the one that waits goes, and one for these is made.
        warm();
        assert_eq!(cost(other(20, 128)).1, MADE_ITS_OWN);
        let (_, dropped, _) = cost(other(20, 128));
        assert_eq!(dropped, [1, 1, 1]);
        // The other limits can differ from run to run.
        while !has_spare() {
            assert_eq!(cost(other(20, 128)).1, MADE_ITS_OWN);
        }
        let others = Limits {
            heap_bytes: 20 * MIB,
            wall_time: Duration::from_secs(20),
            output_bytes: 5,
            ..small()
        };
        let (ended, cost, _) = cost(program("console.log('12345678')").limits(others));
        assert_eq!(cost, FOUND_ONE);
        assert!(ended.truncated);
    }

    fn a_run_from_a_state_neither_gets_one_nor_changes_anything() {
        let state = state("globalThis.one = 1");
        warm();
        for _ in 0..2 {
            let (ended, cost, has_one) = cost(program("export default one").snapshot(&state));
            ended.assert_value("1");
            assert_eq!((cost, has_one), (MADE_ITS_OWN, true));
        }
        let (ended, cost, _) = cost(program("export default typeof one"));
        ended.assert_value("\"undefined\"");
        assert_eq!(cost, FOUND_ONE);
    }

    /// Whoever waits for anything of a run must not wait for the next one's isolate.
    fn it_is_begun_only_when_the_run_is_gone() {
        /// The second one hears when the test has let go of the run. Before that the end is not over, so the last who
        /// lets go is always the thread of the run.
        struct Watches(mpsc::Sender<(&'static str, u32)>, Mutex<mpsc::Receiver<()>>);
        impl Watches {
            fn say(&self, what: &'static str) {
                self.0.send((what, counts().isolates_ahead)).unwrap();
            }
        }
        impl Outlet for Watches {
            fn call(&self, _: u32, _: &mut Vec<u8>) {
                unreachable!("no host functions");
            }
            fn leaving(&self, _: Lost) {
                std::process::abort();
            }
            fn worn_out(&self, _: u32) {
                std::process::abort();
            }
            fn ended(&self, _: Vec<u8>) {
                self.say("ended");
                assert!(self.1.lock().unwrap().recv().is_err());
            }
            fn broken(&self, violation: Violation) -> ! {
                panic!("{violation}")
            }
        }
        impl Drop for Watches {
            fn drop(&mut self) {
                self.say("gone");
            }
        }
        for made in [0, 0, 1, 2] {
            let (say, said) = mpsc::channel();
            let (holds, let_go) = mpsc::channel();
            let outlet = Watches(say, Mutex::new(let_go));
            let run = isotape_core::start(program("export default 1"), outlet).unwrap();
            drop(run);
            drop(holds);
            assert_eq!(said.iter().collect::<Vec<_>>(), [("ended", made), ("gone", made)]);
            has_spare();
        }
        assert_eq!(counts().isolates_ahead, 3);
    }

    /// Its thread runs no more than it did before, but nobody has to think about what a program did to get stopped.
    fn none_is_made_after_a_program_that_had_to_be_stopped() {
        let cancelled = || {
            let run = common::start(program("while (true);")).unwrap();
            run.cancel();
            assert_eq!(run.end().outcome, Outcome::Cancelled);
            run.gone();
            has_spare()
        };
        warm();
        assert!(!cancelled());
        warm_again();
        let endless = |limits: Limits| {
            program("while (true);").limits(limits)
        };
        let soon = Duration::from_millis(20);
        let (ended, cost_, has_one) = cost(endless(Limits { wall_time: soon, ..small() }));
        ended.assert_limit("wall");
        assert_eq!((cost_, has_one), (FOUND_ONE, false));
        warm_again();
        let (ended, cost_, has_one) = cost(endless(Limits { cpu_time: soon, ..small() }));
        ended.assert_limit("cpu");
        assert_eq!((cost_, has_one), (FOUND_ONE, false));
        warm_again();
        let fills = "const all = []; while (true) all.push({ all: [1, 2, 3] })";
        let (ended, cost_, has_one) = cost(program(fills));
        ended.assert_limit("memory");
        assert_eq!((cost_, has_one), (FOUND_ONE, false));
        // One that ends with an error of its own has ended by itself.
        warm_again();
        let (ended, cost_, has_one) = cost(program("throw new Error('mine')"));
        ended.assert_error("Error: mine");
        assert_eq!((cost_, has_one), (FOUND_ONE, true));
        // Here isotape stops the program: other jobs may be waiting.
        let in_a_job = "queueMicrotask(() => { throw new Error('mine') }); export default new Promise(() => {})";
        let (ended, cost_, has_one) = cost(program(in_a_job));
        ended.assert_error("Error: mine");
        assert_eq!((cost_, has_one), (FOUND_ONE, false));
    }

    /// It would take a processor from the programs that are at work. One that waits for its host needs none.
    fn none_is_made_while_programs_need_all_processors() {
        struct Calls(mpsc::Sender<u32>);
        impl Outlet for Calls {
            fn call(&self, call: u32, _: &mut Vec<u8>) {
                self.0.send(call).unwrap();
            }
            fn leaving(&self, _: Lost) {
                std::process::abort();
            }
            fn worn_out(&self, _: u32) {
                std::process::abort();
            }
            fn ended(&self, _: Vec<u8>) {}
            fn broken(&self, violation: Violation) -> ! {
                panic!("{violation}")
            }
        }
        let beside = |code: &str| {
            let (calls, called) = mpsc::channel();
            let long = Duration::from_secs(120);
            let limits = Limits { wall_time: long, cpu_time: long, ..small() };
            let program = program(code).host_function("go").limits(limits);
            let run = isotape_core::start(program, Calls(calls)).unwrap();
            called.recv().unwrap();
            (run, called)
        };
        let end = |(run, called): (Run, mpsc::Receiver<u32>)| {
            run.cancel();
            drop(run);
            assert!(called.recv().is_err());
        };
        let next = || cost(program("export default 1")).2;

        // One is at work, and the next run needs the other processor.
        keep_a_spare_beside(2);
        let works = beside("export default (_, { go }) => { go(); while (true); }");
        for _ in 0..5 {
            assert!(!next());
        }
        keep_a_spare_beside(3);
        assert!(next());
        assert!(cost(program("while (true);").limits(Limits {
            cpu_time: Duration::from_millis(1),
            ..small()
        })).0.outcome == Outcome::Limit("cpu"));
        assert!(!has_spare());
        end(works);

        // Its call comes a moment before it waits.
        keep_a_spare_beside(2);
        let waits = beside("export default (_, { go }) => go()");
        assert!((0..1000).any(|_| next()), "it counts as at work");
        end(waits);

        // With nothing else there it takes the only processor from nobody.
        keep_a_spare_beside(1);
        next();
        assert!(next());
    }

    /// What a program finds, and what holds for it, is the same. `for_two` is what two runs that both got a spare isolate say.
    fn a_program_cannot_tell_and_has_all_its_limits() {
        fn for_two(code: &str) -> [Ended; 2] {
            [(); 2].map(|()| {
                warm_again();
                let (ended, cost, _) = cost(program(code));
                assert_eq!(cost, FOUND_ONE);
                ended
            })
        }
        // Seeds are new with each isolate and each context.
        let [one, two] = for_two("export default [1, 2, 3, 4].map(() => Math.random())");
        assert!(matches!(one.outcome, Outcome::Ok(_)));
        assert_ne!(one.outcome, two.outcome);
        // Nothing of the run before is left.
        let marks = "const had = [globalThis.mark, Array.prototype.mark, Symbol.for('mark').description];
            globalThis.mark = Array.prototype.mark = 1;
            console.log('said');
            export default [...had].join()";
        for ended in for_two(marks) {
            ended.assert_value("\",,mark\"");
            assert_eq!(ended.stdout, b"said\n");
        }
        let names = "export default Object.getOwnPropertyNames(globalThis).sort().join()";
        let [one, two] = for_two(names);
        let own = Limits { heap_bytes: 21 * MIB, ..small() };
        let (without, cost_, _) = cost(program(names).limits(own));
        assert_eq!(cost_, MADE_ITS_OWN);
        assert_eq!(one.outcome, without.outcome);
        assert_eq!(two.outcome, without.outcome);
        for ended in for_two(
            "let held = 0; const all = [];
             try { while (true) { all.push(new Uint8Array(2 ** 20)); held++; } } catch {}
             export default held",
        ) {
            ended.assert_value("128");
        }
        // What V8 takes from `malloc` is charged to the run too: these are copies of a text.
        #[cfg(feature = "ptrcomp")]
        for ended in for_two(
            "const all = [], text = 'a b '.repeat(2 ** 20), words = new Intl.Segmenter('en');
             while (all.length < 100) all.push(words.segment(text));
             export default all.length",
        ) {
            ended.assert_limit("memory");
        }
        let empty = "export default WebAssembly.validate(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]))";
        for ended in for_two(empty) {
            ended.assert_value("true");
        }
        let modules = "const bytes = new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]);
            let made = 0;
            try { while (true) { new WebAssembly.Module(bytes); made++; } } catch {}
            export default made";
        for ended in for_two(modules) {
            ended.assert_value("256");
        }
    }

    /// Not when the isolate was made. True on any machine: a run cannot take longer than the test saw.
    fn its_times_begin_with_the_program() {
        warm();
        let waits = Duration::from_millis(300);
        std::thread::sleep(waits);
        let begins = Instant::now();
        let (ended, cost, _) = cost(program("export default performance.now() < 1e6"));
        let took = begins.elapsed().as_secs_f64() * 1000.0;
        ended.assert_value("true");
        assert_eq!(cost, FOUND_ONE);
        assert!(ended.waited_ms + ended.wall_ms <= took, "{ended:?} in {took}");
        assert!(ended.cpu_ms <= took, "{ended:?} in {took}");
    }

    /// In a process that tenants share, whose run made it and whose gets it does not matter.
    fn runs_of_different_tenants_get_no_trace_of_each_other() {
        let text = KeptText::from("export default 1");
        let of = |tenant| Program::new(text.clone()).limits(small()).tenant(tenant);
        cost(of(1));
        cost(of(1));
        assert!(has_spare());
        let before = counts();
        assert_eq!(cost(of(2)).1, FOUND_ONE);
        // What was compiled for one is not used for another.
        let Counts { forms_used, .. } = counts();
        assert_eq!(forms_used, before.forms_used);
    }
}

/// Until there is one for [`small`] limits.
fn warm_again() {
    while !has_spare() {
        cost(program("export default 1"));
    }
}
