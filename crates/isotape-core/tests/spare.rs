//! An isolate that is made before there is a run for it. That it goes when a run needs the room is in `heap_range.rs`.
//! The counts are of the whole process, so each scene has a process of its own.

mod common;

use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::{Duration, Instant};

use common::{Ended, Outcome, program, small, state};
use isotape_core::{
    Answer, Counts, KeptText, Limits, Lost, Outlet, Program, Run, Setup, Snapshot, counts,
    has_spare, is_looking_after_kept_pages, is_making_a_spare, keep_a_spare, keep_a_spare_beside,
    load_ahead, look_after_kept_pages_every, look_after_the_spare, warm_up,
};
use isotape_protocol::{KeepReady, Violation};

const MIB: usize = 1 << 20;

/// Runs `scene` in a process of its own.
fn alone(name: &str, scene: fn()) {
    const CHILD: &str = "ISOTAPE_SCENE";
    if std::env::var(CHILD).is_ok_and(|it| it == name) {
        // Its clock must not decide what a scene finds.
        #[cfg(feature = "ptrcomp")]
        v8::V8::set_flags_from_string("--memory-pool-timeout=3600");
        look_after_kept_pages_every(Duration::MAX);
        keep_a_spare(|_| std::process::abort());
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
    /// The functions around `JSON.parse` and `JSON.stringify` are made with it.
    fn a_run_that_works_with_json_finds_the_functions_made() {
        warm();
        // Each text was compiled once, for its form. In the isolate that waits both functions are out of it, and `WebAssembly`
        // was opened from the other.
        let Counts { own_forms_made, own_forms_used, .. } = counts();
        assert_eq!((own_forms_made, own_forms_used), (2, 3));
        // What a run and the isolate that is made after it take: the same whether the program uses the two or not. They are made
        // for the next run each time, and not once more in this one.
        for code in ["export default '[1]'", "export default JSON.stringify(JSON.parse('[1]'))"] {
            let before = counts();
            let (ended, cost, has_one) = cost(program(code));
            ended.assert_value(r#""[1]""#);
            assert_eq!((cost, has_one), (FOUND_ONE, true));
            let after = counts();
            // The program.
            assert_eq!(after.compiles - before.compiles, 1, "{code}");
            assert_eq!(after.own_forms_used - before.own_forms_used, 3, "{code}");
        }
    }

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
        // Each program.
        assert_eq!(after.compiles - before.compiles, 3);
        // Our scripts were compiled once, for the first that was made ahead.
        assert_eq!(after.own_forms_made, 2);
        assert_eq!(after.own_forms_used - before.own_forms_used, 3 * 3);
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

    fn a_run_finds_its_state_loaded_if_two_before_it_started_from_it() {
        let state = state("globalThis.one = 1");
        let run = || program("export default one").snapshot(&state);
        let start = counts();
        for is_spare in [false, true] {
            let (ended, cost, has_one) = cost(run());
            ended.assert_value("1");
            assert_eq!((cost, has_one), (MADE_ITS_OWN, is_spare));
        }
        let before = counts();
        assert_eq!(before.contexts_from_a_state - start.contexts_from_a_state, 3);
        for _ in 0..3 {
            let (ended, cost, has_one) = cost(run());
            ended.assert_value("1");
            assert_eq!((cost, has_one), (FOUND_ONE, true));
        }
        // As many as without: the state is loaded once for each run, only earlier.
        let after = counts();
        assert_eq!(after.isolates_from_a_state - before.isolates_from_a_state, 3);
        assert_eq!(after.contexts_from_a_state - before.contexts_from_a_state, 3);
        assert_eq!(after.isolates - before.isolates, 3);
        assert_eq!(after.contexts - before.contexts, 3);
        assert_eq!(after.compiles - before.compiles, 3);
        // Never where a setup has run: V8 takes for code what is in a form, and all tenants get it.
        assert_eq!(after.own_forms_made, 0);
    }

    /// The bytes of the last two are the same, and still the second one's program must not start from the first one: whoever
    /// releases one of them releases that one.
    fn it_is_for_the_state_it_was_made_from() {
        let one = state("globalThis.one = 1");
        let bytes = bytes_of("globalThis.one = 2");
        let [two, too] = [(); 2].map(|()| from_bytes(&bytes));
        let all = [None, Some(&one), Some(&two), Some(&too)];
        let run = |state: Option<&Snapshot>| {
            let program = program("export default typeof one === 'number' ? one : 0");
            cost(match state {
                Some(state) => program.snapshot(state),
                None => program,
            })
        };
        for (made_for, value) in all.into_iter().zip(["0", "1", "2", "2"]) {
            for (other, others) in all.into_iter().zip(["0", "1", "2", "2"]) {
                until_there_is_one(|| run(made_for).2);
                let is_same = match (made_for, other) {
                    (None, None) => true,
                    (Some(one), Some(other)) => std::ptr::eq(one, other),
                    _ => false,
                };
                let (ended, cost, _) = run(other);
                ended.assert_value(others);
                assert_eq!(cost, if is_same { FOUND_ONE } else { MADE_ITS_OWN });
                // It is still there, or there is one again.
                let (ended, cost, _) = run(made_for);
                ended.assert_value(value);
                assert_eq!(cost, FOUND_ONE);
            }
        }
    }

    /// A thread has only the state of its own run. If the last two runs had another one, it must make none, and above all not one
    /// with its own state for them.
    fn a_thread_makes_none_from_the_state_of_another_run() {
        let [one, other] = ["globalThis.one = 1", "globalThis.one = 2"].map(state);
        let run = || program("export default one").snapshot(&other);
        // It has its isolate then, and the place for the next one is empty.
        let waits = |state: &Snapshot| {
            let (run, called) = waits(program("export default (_, { go }) => go()").snapshot(state));
            let call = called.recv().unwrap();
            (run, called, call)
        };
        let end = |(run, called, call): (Run, mpsc::Receiver<u32>, u32)| {
            run.answer(call, Answer::Value(common::input(&common::string("go"))));
            drop(run);
            assert!(called.recv().is_err());
        };
        let first = waits(&one);
        until_there_is_one(|| cost(run()).2);
        let has_it = waits(&other);
        let before = counts();
        end(first);
        assert!(!has_spare());
        assert_eq!(counts().isolates_ahead, before.isolates_ahead);
        end(has_it);
        assert!(has_spare());
        let (ended, cost, _) = cost(run());
        ended.assert_value("2");
        assert_eq!(cost, FOUND_ONE);
    }

    /// Whoever drops what is there for the other kind each time pays for a load each time, and nobody has it.
    fn runs_with_and_without_a_state_that_take_turns_waste_nothing() {
        let state = state("globalThis.one = 1");
        let both = || {
            let plain = cost(program("export default 1")).1;
            [plain, cost(program("export default one").snapshot(&state)).1]
        };
        (0..3).for_each(|_| _ = both());
        for _ in 0..5 {
            // One of the two finds its isolate each time.
            let costs = both();
            assert!(costs.contains(&FOUND_ONE) && costs.contains(&MADE_ITS_OWN), "{costs:?}");
        }
        assert_eq!(counts().spares_dropped, 0);
        // When only the other kind is left, it gets one.
        for _ in 0..2 {
            let run = || cost(program("export default one").snapshot(&state));
            until_there_is_one(|| run().2);
            assert_eq!(run().1, FOUND_ONE);
            let run = || cost(program("export default 1"));
            until_there_is_one(|| run().2);
            assert_eq!(run().1, FOUND_ONE);
        }
    }

    /// Nothing is left of a state that no run can start from.
    fn it_goes_when_its_state_is_released() {
        let (state, bytes) = watched("globalThis.one = 1");
        let other = state.clone();
        let run = |state: &Snapshot| cost(program("export default one").snapshot(state));
        run(&state);
        assert!(run(&state).2);
        drop(state);
        assert!(has_spare(), "there is another clone");
        drop(other);
        assert!(!has_spare());
        assert_eq!(counts().spares_dropped, 1);
        assert!(bytes.upgrade().is_none());
        // And nothing is remembered of it.
        assert!(!look_after_the_spare());
    }

    /// While the last run from it goes on, that one still has the state. It must not be loaded for nobody after that.
    fn none_is_made_from_a_state_that_was_released_meanwhile() {
        let (state, bytes) = watched("globalThis.one = 1");
        let run = |state: &Snapshot| cost(program("export default one").snapshot(state));
        run(&state);
        let (first, called) = waits(program("export default (_, { go }) => go()").snapshot(&state));
        drop(state);
        assert!(bytes.upgrade().is_some());
        first.answer(called.recv().unwrap(), Answer::Value(common::input(&common::string("go"))));
        drop(first);
        assert!(called.recv().is_err());
        assert!(!has_spare());
        assert_eq!((counts().isolates_ahead, counts().spares_dropped), (0, 0));
        assert!(bytes.upgrade().is_none());
    }

    /// Loading cannot be broken off. The isolate goes as soon as it is there.
    fn a_state_can_be_released_while_it_is_loaded() {
        let source = "globalThis.all = Array.from({ length: 100_000 }, (_, i) => ({ i, text: 'text ' + i }))";
        let bytes = bytes_from(roomy(source));
        for _ in 0..5 {
            let state = Arc::new(bytes.clone());
            let kept = Arc::downgrade(&state);
            // SAFETY: this process has just stored it.
            let state = unsafe { Snapshot::from_state(state) }.unwrap();
            let run = || {
                let run = program("export default all.length").snapshot(&state).limits(large());
                let run = common::start(run).unwrap();
                run.end().assert_value("100000");
                run.gone();
            };
            run();
            let before = counts();
            run();
            while counts().isolates_ahead == before.isolates_ahead {
                std::hint::spin_loop();
            }
            drop(state);
            assert!(!has_spare());
            assert_eq!(counts().spares_dropped, before.spares_dropped + 1);
            assert!(kept.upgrade().is_none());
        }
    }

    fn none_is_made_from_a_large_state() {
        let of = |mib: usize| state(&format!("globalThis.all = new Uint8Array({mib} * 2 ** 20).fill(7)"));
        let run = |state: &Snapshot| cost(program("export default all[1]").snapshot(state));
        let large = of(33);
        for _ in 0..3 {
            let (ended, cost, has_one) = run(&large);
            ended.assert_value("7");
            assert_eq!((cost, has_one), (MADE_ITS_OWN, false));
        }
        let less = of(31);
        run(&less);
        assert!(run(&less).2);
        // A run from the large one changes nothing.
        run(&large);
        run(&large);
        assert_eq!(run(&less).1, FOUND_ONE);
    }

    /// V8 stores a row of the same value as one number.
    fn none_is_made_from_a_state_that_is_large_only_when_it_is_loaded() {
        let of = |rows: usize| {
            let state = bytes_from(roomy(&format!(
                "globalThis.all = Array.from({{ length: {rows} }}, () => new Array(4 << 20).fill(null))"
            )));
            assert!(state.len() < MIB);
            from_bytes(&state)
        };
        let has_one = |state: &Snapshot| {
            (0..2).any(|_| {
                let program = program("export default all.length").limits(large());
                cost(program.snapshot(state)).2
            })
        };
        assert!(!has_one(&of(4)));
        assert!(has_one(&of(3)));
        // What its buffers hold counts too: these have 48 MiB, and 20 or 10 more.
        let with_buffer = |mib: usize| {
            common::state_of(roomy(&format!(
                "globalThis.all = Array.from({{ length: 3 }}, () => new Array(4 << 20).fill(null));
                globalThis.buffer = new ArrayBuffer({mib} << 20)"
            )))
        };
        assert!(!has_one(&with_buffer(20)));
        assert!(has_one(&with_buffer(10)));
    }

    /// Not for runs without a state either. And such runs take nothing from others: what those left there stays.
    fn none_is_made_for_a_service_that_wants_nothing() {
        let state = state("globalThis.one = 1");
        let nothing = |program: Program| cost(program.keep_ready(KeepReady::Nothing));
        for _ in 0..3 {
            assert_eq!(nothing(program("export default 1")).1, MADE_ITS_OWN);
            assert_eq!(nothing(program("export default one").snapshot(&state)).1, MADE_ITS_OWN);
        }
        assert!(!has_spare());
        assert_eq!(counts().isolates_ahead, 0);
        warm();
        for _ in 0..3 {
            assert_eq!(nothing(program("export default one").snapshot(&state)).1, MADE_ITS_OWN);
        }
        assert!(has_spare());
        assert_eq!(cost(program("export default 1")).1, FOUND_ONE);
    }

    /// Each is too large for [`KeepReady::Auto`] in one way: stored, loaded, and with its buffers.
    fn a_service_that_wants_everything_gets_one_from_a_large_state() {
        let rows = |rows: usize| format!("Array.from({{ length: {rows} }}, () => new Array(4 << 20).fill(null))");
        for code in [
            "globalThis.all = new Uint8Array(33 << 20).fill(7)".to_owned(),
            format!("globalThis.all = {}", rows(5)),
            format!("globalThis.all = {}; globalThis.buffer = new ArrayBuffer(20 << 20)", rows(3)),
        ] {
            let state = common::state_of(roomy(&code));
            let run = |what| {
                let program = program("export default all.length").snapshot(&state).limits(large());
                cost(program.keep_ready(what))
            };
            run(KeepReady::Auto);
            assert!(!run(KeepReady::Auto).2, "{code}");
            run(KeepReady::Everything);
            assert!(run(KeepReady::Everything).2, "{code}");
            assert_eq!(run(KeepReady::Everything).1, FOUND_ONE);
            // Its memory comes back at once.
            let before = counts().spares_dropped;
            drop(state);
            assert!(!has_spare());
            assert_eq!(counts().spares_dropped, before + 1);
        }
    }

    fn a_service_that_wants_everything_keeps_it_though_no_run_comes() {
        let (state, bytes) = watched("globalThis.one = 1");
        // Now: a setup runs a program of its own, and that counts in this process.
        let other = common::state("globalThis.one = 2");
        let run = |state: &Snapshot, what| cost(program("export default one").snapshot(state).keep_ready(what));
        // However long it was between the two.
        run(&state, KeepReady::Everything);
        assert!(!look_after_the_spare(), "nothing goes later, so nobody has to look");
        look_after_the_spare();
        assert!(run(&state, KeepReady::Everything).2);
        (0..3).for_each(|_| assert!(!look_after_the_spare()));
        assert!(has_spare());
        assert_eq!(run(&state, KeepReady::Everything).1, FOUND_ONE);
        // There is one in a process. Two runs like each other get it, and that one goes as always.
        run(&other, KeepReady::Auto);
        assert!(has_spare(), "one run does not change it");
        until_there_is_one(|| run(&other, KeepReady::Auto).2);
        assert_eq!(run(&other, KeepReady::Auto).1, FOUND_ONE);
        assert!(look_after_the_spare());
        look_after_the_spare();
        look_after_the_spare();
        assert!(!has_spare());
        drop(state);
        assert!(bytes.upgrade().is_none());
    }

    /// Without a run before it. And after that run the next one is made at once.
    fn the_first_run_finds_a_state_that_was_loaded_for_it() {
        let state = state_from_elsewhere("globalThis.one = new Uint8Array(33 << 20).fill(1)");
        load_ahead(&state, &large()).unwrap();
        assert!(has_spare());
        for _ in 0..3 {
            let first = program("export default one[7]").snapshot(&state).limits(large()).tenant(1);
            let (ended, cost, has_one) = cost(first.keep_ready(KeepReady::Everything));
            ended.assert_value("1");
            assert_eq!((cost, has_one), (FOUND_ONE, true));
        }
    }

    /// V8 keeps what it had open, and may not look for that again by itself.
    #[cfg(feature = "ptrcomp")]
    fn what_a_state_leaves_that_no_run_came_for_is_looked_after() {
        let state = state_from_elsewhere("globalThis.all = Array.from({ length: 600_000 }, (_, i) => ({ i, all: [i] }))");
        load_ahead(&state, &large()).unwrap();
        assert!(has_spare());
        assert!(!is_looking_after_kept_pages());
        drop(state);
        assert!(!has_spare());
        assert_eq!(counts().spares_dropped, 1);
        assert!(is_looking_after_kept_pages());
    }

    /// V8 closes the page of a large object at once. So nobody has to look, and only without the isolate that shows.
    #[cfg(feature = "ptrcomp")]
    fn nobody_looks_for_what_goes_with_a_state_that_no_run_came_for() {
        let state = state_from_elsewhere("globalThis.all = 'a'.repeat(20_000_000); all.indexOf('b')");
        load_ahead(&state, &large()).unwrap();
        assert!(has_spare());
        assert!(isotape_core::heap_range().1 > 16 * MIB);
        drop(state);
        assert!(!has_spare());
        assert!(!is_looking_after_kept_pages());
    }

    /// It was a guess. No other run need come for it, so its memory goes at once.
    fn a_first_run_of_another_kind_makes_a_state_go_that_was_loaded() {
        let state = state_from_elsewhere("globalThis.one = 1");
        load_ahead(&state, &small()).unwrap();
        assert!(has_spare());
        let (ended, cost, has_one) = cost(program("export default 1"));
        ended.assert_value("1");
        assert_eq!((cost, has_one), ([1, 1, 1], false));
    }

    /// Also if it is from the same state, and wants the same kept.
    fn a_first_run_with_another_heap_makes_a_state_go_that_was_loaded() {
        first_run_with_other_limits(Limits { heap_bytes: 17 * MIB, ..small() });
    }

    fn a_first_run_with_other_buffers_makes_a_state_go_that_was_loaded() {
        first_run_with_other_limits(Limits { array_buffer_bytes: 127 * MIB, ..small() });
    }

    /// Nor does what the service wants for this run have to be the same.
    fn a_first_run_that_nothing_is_kept_for_makes_a_state_go_that_was_loaded() {
        let state = state_from_elsewhere("globalThis.one = 1");
        load_ahead(&state, &small()).unwrap();
        assert!(has_spare());
        let run = program("export default one").snapshot(&state);
        assert_eq!(cost(run.keep_ready(KeepReady::Nothing)).1, [1, 1, 1]);
        assert!(!has_spare());
    }

    /// One load for a process. What its runs need later is known from them.
    fn a_state_is_loaded_ahead_once_and_only_before_the_first_run() {
        let (one, other) = (state_from_elsewhere("globalThis.one = 1"), state_from_elsewhere("globalThis.one = 2"));
        load_ahead(&one, &small()).unwrap();
        load_ahead(&other, &small()).unwrap();
        assert!(has_spare());
        assert_eq!(counts().isolates_ahead, 1);
        let run = |state| cost(program("export default one").snapshot(state).keep_ready(KeepReady::Everything));
        assert_eq!(run(&one).1, FOUND_ONE);
        drop(one);
        assert!(!has_spare());
        let ahead = counts().isolates_ahead;
        load_ahead(&other, &small()).unwrap();
        assert!(!has_spare());
        assert_eq!(counts().isolates_ahead, ahead);
    }

    /// Before its thread has begun, in the middle, or after: that is up to the system.
    fn a_state_that_was_loaded_ahead_goes_when_it_is_released() {
        let kept = Arc::new(bytes_from_elsewhere("globalThis.all = Array.from({ length: 1000 }, (_, i) => ({ i }))"));
        let bytes = Arc::downgrade(&kept);
        // SAFETY: a build of this program has just stored it.
        let state = unsafe { Snapshot::from_state(kept) }.unwrap();
        load_ahead(&state, &small()).unwrap();
        drop(state);
        assert!(!has_spare());
        assert!(bytes.upgrade().is_none());
        assert_eq!(cost(program("export default 1")).1, MADE_ITS_OWN);
    }

    /// And a tenant that never comes again keeps none.
    fn the_first_run_finds_the_isolate_of_the_warm_up() {
        first_run_after_the_warm_up(KeepReady::Auto);
    }

    /// Without a state there is nothing that could be kept for longer.
    fn the_first_run_finds_it_too_if_everything_is_to_be_kept() {
        first_run_after_the_warm_up(KeepReady::Everything);
    }

    /// V8 would take it down on another processor, and the run would be slower for that. After the run it is of no use.
    fn a_first_run_with_other_limits_leaves_the_isolate_of_the_warm_up_until_it_is_over() {
        first_run_of_another_kind(program(WAITS), false);
    }

    fn a_first_run_from_a_state_leaves_the_isolate_of_the_warm_up_until_it_is_over() {
        let state = state_from_elsewhere("globalThis.one = 1");
        first_run_of_another_kind(program(WAITS).limits(Limits::default()).snapshot(&state), false);
    }

    fn a_first_run_that_nothing_is_kept_for_leaves_the_isolate_of_the_warm_up_until_it_is_over() {
        let first = program(WAITS).limits(Limits::default());
        first_run_of_another_kind(first.keep_ready(KeepReady::Nothing), false);
    }

    /// Nor does it matter how that run ends.
    fn a_first_run_that_is_stopped_makes_the_isolate_of_the_warm_up_go() {
        first_run_of_another_kind(program(WAITS), true);
    }

    /// Nor whether it began at all.
    fn a_first_run_that_is_refused_makes_the_isolate_of_the_warm_up_go() {
        let state = state_from_elsewhere("globalThis.all = Array.from({ length: 300_000 }, (_, i) => ({ i }))");
        warm_up().unwrap();
        assert!(has_spare());
        let limits = Limits { heap_bytes: Limits::MIN_HEAP_BYTES, ..Limits::default() };
        let (ended, cost, has_one) = cost(program("export default 1").snapshot(&state).limits(limits));
        assert!(!matches!(ended.outcome, Outcome::Ok(_)), "{ended:?}");
        assert_eq!((cost, has_one), ([0, 0, 1], false));
    }

    /// As long as it is there, any run it fits may have it.
    fn a_run_beside_the_first_finds_the_isolate_of_the_warm_up() {
        warm_up().unwrap();
        let (first, called) = waits(program(WAITS));
        called.recv().unwrap();
        assert!(has_spare());
        assert_eq!(cost(program("export default 1").limits(Limits::default())).1, FOUND_ONE);
        first.cancel();
        drop(first);
        assert!(called.recv().is_err());
        assert_eq!(counts().spares_dropped, 0);
    }

    /// The end of the first run takes only what was made before it.
    fn the_end_of_the_first_run_leaves_an_isolate_that_was_made_later() {
        // A call comes a moment before its program waits, and until then that needs a processor.
        keep_a_spare_beside(100);
        warm_up().unwrap();
        assert!(has_spare());
        let (first, called) = waits(program(WAITS));
        called.recv().unwrap();
        // This one takes it and goes on. The next is the first to end, and like the one before it.
        let (second, calls) = waits(program(WAITS).limits(Limits::default()));
        calls.recv().unwrap();
        let (_, cost, has_one) = cost(program("export default 1").limits(Limits::default()));
        assert_eq!((cost, has_one), (MADE_ITS_OWN, true));
        assert_eq!(counts().isolates_ahead, 2);
        for (run, calls) in [(first, called), (second, calls)] {
            run.cancel();
            drop(run);
            assert!(calls.recv().is_err());
            assert!(has_spare());
        }
        assert_eq!(counts().spares_dropped, 0);
    }

    /// There is one place.
    fn a_second_warm_up_makes_no_second_isolate_for_the_first_run() {
        warm_up().unwrap();
        warm_up().unwrap();
        assert!(has_spare());
        assert_eq!(cost(program("export default 1").limits(Limits::default())).1[2], 0);
        assert!(!has_spare());
        assert_eq!(counts().isolates_ahead, 1);
    }

    /// The service cannot know when the process is warm. So the isolate can be there, or be made still, or its thread has not
    /// begun.
    fn a_state_takes_the_place_of_the_isolate_of_the_warm_up() {
        let state = state_from_elsewhere("globalThis.one = 1");
        warm_up().unwrap();
        assert!(has_spare());
        first_run_finds_its_state(&state);
        // The third is for the next run.
        assert_eq!((counts().isolates_ahead, counts().spares_dropped), (3, 1));
    }

    fn a_state_that_is_wanted_right_after_the_warm_up_is_there_for_the_first_run() {
        let state = state_from_elsewhere("globalThis.one = 1");
        warm_up().unwrap();
        first_run_finds_its_state(&state);
    }

    /// It has the place, and the first run may come for it.
    fn a_warm_up_leaves_a_state_that_was_loaded_before() {
        let state = state_from_elsewhere("globalThis.one = 1");
        load_ahead(&state, &small()).unwrap();
        warm_up().unwrap();
        assert!(has_spare());
        // It warms up in one of its own then, beside this. That must not count as the run's.
        while sums()[..2] != [1, 1] {
            std::thread::yield_now();
        }
        let first = program("export default one").snapshot(&state).keep_ready(KeepReady::Everything);
        assert_eq!(cost(first).1, FOUND_ONE);
    }

    /// What its runs need is known from them.
    fn a_warm_up_after_a_run_keeps_no_isolate() {
        assert_eq!(cost(program("export default 1")).1, MADE_ITS_OWN);
        warm_up().unwrap();
        assert!(!has_spare());
        assert_eq!(counts().isolates_ahead, 0);
    }

    /// The bound of [`KeepReady::Everything`], and limits that the state does not fit in.
    fn a_state_is_not_loaded_ahead_where_it_has_no_room() {
        let large_one = state_from_elsewhere("globalThis.all = Array.from({ length: 3 }, () => new Array(4 << 20).fill(null))");
        load_ahead(&large_one, &small()).unwrap();
        assert!(!has_spare());
        assert_eq!(counts().isolates_ahead, 0);
    }

    /// V8 ends the process if the limits leave no room for a state. The runs that ask for that are refused, and must not
    /// decide what is made on the thread of another one.
    fn limits_that_are_too_small_for_the_state_make_none() {
        let source = "globalThis.all = Array.from({ length: 300_000 }, (_, i) => ({ i }))";
        let state = common::state_of(roomy(source));
        let run = |heap_bytes: usize| {
            program("export default (_, { go }) => go()")
                .snapshot(&state)
                .limits(Limits { heap_bytes, ..large() })
        };
        let good = || {
            let (first, called) = waits(run(64 * MIB));
            let call = called.recv().unwrap();
            for _ in 0..2 {
                let ended = common::try_run(run(Limits::MIN_HEAP_BYTES)).unwrap();
                assert!(matches!(ended.outcome, Outcome::LimitsTooSmall { .. }), "{ended:?}");
            }
            first.answer(call, Answer::Value(common::input(&common::string("go"))));
            drop(first);
            assert!(called.recv().is_err());
            has_spare()
        };
        assert!(!good());
        // They do not count at all: these are two in a row.
        assert!(good());
    }

    /// Its memory does not stay for a tenant that has a run now and then, and such a one pays for no loads.
    fn it_goes_when_no_run_has_come_for_a_while() {
        let (state, bytes) = watched("globalThis.one = 1");
        let run = || cost(program("export default one").snapshot(&state));
        assert!(!look_after_the_spare(), "there is nothing to look for");
        // Slow: each comes after the one before it is forgotten.
        for _ in 0..3 {
            assert_eq!((run().1, has_spare()), (MADE_ITS_OWN, false));
            assert!(look_after_the_spare());
            assert!(!look_after_the_spare());
        }
        assert_eq!(counts().isolates_ahead, 0);
        // Quick: one look between them forgets nothing.
        run();
        look_after_the_spare();
        assert!(run().2);
        look_after_the_spare();
        assert!(has_spare());
        assert_eq!(run().1, FOUND_ONE);
        look_after_the_spare();
        assert!(has_spare(), "this is another one");
        look_after_the_spare();
        assert!(!has_spare());
        assert_eq!(counts().spares_dropped, 1);
        // Two in a row again.
        assert_eq!((run().1, has_spare()), (MADE_ITS_OWN, false));
        assert!(run().2);
        // One without a state is small, and stays.
        drop(state);
        assert!(!has_spare());
        assert!(bytes.upgrade().is_none());
        warm();
        (0..3).for_each(|_| _ = look_after_the_spare());
        assert!(has_spare());
    }

    /// Nothing will be made for such a run, so what is there for those without a state stays.
    fn a_run_from_a_state_now_and_then_does_not_drop_a_plain_one() {
        let state = state("globalThis.one = 1");
        warm();
        for _ in 0..3 {
            cost(program("export default one").snapshot(&state));
            assert!(has_spare());
            look_after_the_spare();
            look_after_the_spare();
        }
        assert_eq!(counts().spares_dropped, 0);
    }

    /// Runs of others do not keep it, whatever they are.
    fn runs_from_other_states_do_not_keep_it() {
        let [one, other] = ["globalThis.one = 1", "globalThis.one = 2"].map(state);
        let run = |state: &Snapshot| cost(program("export default one").snapshot(state));
        run(&one);
        assert!(run(&one).2);
        let ahead = counts().isolates_ahead;
        for _ in 0..2 {
            look_after_the_spare();
            run(&other);
            cost(program("export default 1"));
        }
        assert_eq!(counts().spares_dropped, 1);
        assert_eq!(run(&one).1, MADE_ITS_OWN);
        assert!(counts().isolates_ahead > ahead, "the others got theirs");
    }

    /// There is a thread that looks, also if programs have left next to nothing. And it goes back to sleep.
    fn a_thread_sees_to_it() {
        look_after_kept_pages_every(Duration::from_secs(1));
        let state = state("globalThis.one = 1");
        for _ in 0..2 {
            // On a slow machine it may be forgotten between two runs.
            while !cost(program("export default one").snapshot(&state)).2 {}
            while has_spare() || is_looking_after_kept_pages() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    /// The load of one tenant takes a while, and is work for nobody yet. Another one's runs begin and end meanwhile: they wait
    /// neither for its thread nor for a lock of V8's or ours.
    fn a_tenant_does_not_wait_for_the_load_of_another() {
        keep_a_spare_beside(64);
        let source = "globalThis.all = Array.from({ length: 300_000 }, (_, i) => ({ i, text: 'text ' + i }))";
        let state = common::state_of(roomy(source));
        let load = || program("export default all.length").snapshot(&state).limits(large()).tenant(1);
        // The first one makes none.
        cost(load());
        let was_beside = || {
            has_spare();
            let before = counts();
            let run = common::start(load()).unwrap();
            run.end().assert_value("300000");
            run.gone();
            while counts().isolates_ahead == before.isolates_ahead {
                std::hint::spin_loop();
            }
            // It is being loaded.
            common::try_run(program("export default 1").tenant(2)).unwrap().assert_value("1");
            is_making_a_spare()
        };
        // Not each time: on a slow machine the load may be quicker.
        let often = (0..400).filter(|_| was_beside()).take(10).count();
        assert_eq!(often, 10, "runs of the other one do not end before the load does");
    }

    /// What a program finds, and what holds for it, is the same as if the state had been loaded for it.
    fn a_program_cannot_tell_that_its_state_was_there() {
        let state = state("globalThis.one = { held: new Uint8Array(20 * 2 ** 20).fill(7) };
            globalThis.random = Math.random();");
        let run = |code: &str, limits: Limits| cost(program(code).snapshot(&state).limits(limits));
        let for_two = |code: &str| {
            [(); 2].map(|()| {
                until_there_is_one(|| run("export default 1", small()).2);
                let (ended, cost, _) = run(code, small());
                assert_eq!(cost, FOUND_ONE);
                ended
            })
        };
        let [one, two] = for_two("export default [1, 2, 3, 4].map(() => Math.random())");
        assert!(matches!(one.outcome, Outcome::Ok(_)));
        assert_ne!(one.outcome, two.outcome);
        // Nothing of the run before is left.
        let marks = "const had = [globalThis.mark, one.mark, Array.prototype.mark, one.held[5]];
            globalThis.mark = one.mark = Array.prototype.mark = 1;
            one.held[5] = 8;
            console.log('said');
            export default had.join()";
        for ended in for_two(marks) {
            ended.assert_value("\",,,7\"");
            assert_eq!(ended.stdout, b"said\n");
        }
        let names = "export default Object.getOwnPropertyNames(globalThis).sort().join()";
        let own = Limits { heap_bytes: 21 * MIB, ..small() };
        let (without, cost_, _) = run(names, own);
        assert_eq!(cost_, MADE_ITS_OWN);
        for ended in for_two(names) {
            assert_eq!(ended.outcome, without.outcome);
        }
        // The buffers of the state count.
        for ended in for_two(
            "let held = 0; const all = [];
             try { while (true) { all.push(new Uint8Array(2 ** 20)); held++; } } catch {}
             export default held",
        ) {
            ended.assert_value("108");
        }
        for ended in for_two("const all = []; while (true) all.push({ all: [1, 2, 3] })") {
            ended.assert_limit("memory");
        }
        let modules = "const bytes = new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]);
            let made = 0;
            try { while (true) { new WebAssembly.Module(bytes); made++; } } catch {}
            export default made";
        for ended in for_two(modules) {
            ended.assert_value("256");
        }
        // The time is that of the program, not of the isolate.
        until_there_is_one(|| run("export default 1", small()).2);
        std::thread::sleep(Duration::from_millis(300));
        let begins = Instant::now();
        let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
        let (ended, cost, _) = run(&format!("export default Date.now() > {}", since.as_millis() - 100), small());
        let took = begins.elapsed().as_secs_f64() * 1000.0;
        ended.assert_value("true");
        assert_eq!(cost, FOUND_ONE);
        assert!(ended.waited_ms + ended.wall_ms <= took, "{ended:?} in {took}");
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
        let beside = |code: &str| {
            let long = Duration::from_secs(120);
            let limits = Limits { wall_time: long, cpu_time: long, ..small() };
            let (run, called) = waits(program(code).limits(limits));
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

/// Twice, so that one for other runs goes. While that is going, none is made.
fn until_there_is_one(mut makes_one: impl FnMut() -> bool) {
    makes_one();
    while !makes_one() {}
}

/// Its program calls `go`, and waits for the answer.
fn waits(program: Program) -> (Run, mpsc::Receiver<u32>) {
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
    let (calls, called) = mpsc::channel();
    let run = isotape_core::start(program.host_function("go"), Calls(calls)).unwrap();
    (run, called)
}

fn first_run_with_other_limits(limits: Limits) {
    let state = state_from_elsewhere("globalThis.one = 1");
    load_ahead(&state, &small()).unwrap();
    assert!(has_spare());
    let run = program("export default one")
        .snapshot(&state)
        .limits(limits);
    let (ended, cost, has_one) = cost(run.keep_ready(KeepReady::Everything));
    ended.assert_value("1");
    assert_eq!((cost, has_one), ([1, 1, 1], false));
}

/// Waits for the test with one call.
const WAITS: &str = "export default (_, { go }) => go()";

fn first_run_after_the_warm_up(keep_ready: KeepReady) {
    warm_up().unwrap();
    assert!(has_spare());
    let run = || {
        let run = program("export default 1").limits(Limits::default());
        let (ended, cost, has_one) = cost(run.keep_ready(keep_ready));
        ended.assert_value("1");
        (cost, has_one)
    };
    assert_eq!(run(), (FOUND_ONE, false));
    assert_eq!(run(), (MADE_ITS_OWN, true));
}

/// It cannot use the isolate of the warm-up.
fn first_run_of_another_kind(first: Program, is_stopped: bool) {
    warm_up().unwrap();
    assert!(has_spare());
    let before = sums();
    let more = || {
        let after = sums();
        [0, 1, 2].map(|at| after[at] - before[at])
    };
    let (run, called) = waits(first);
    let call = called.recv().unwrap();
    assert!(has_spare(), "it goes beside the run");
    assert_eq!(more(), MADE_ITS_OWN);
    if is_stopped {
        run.cancel();
    } else {
        let value = common::input(&common::string("go"));
        run.answer(call, Answer::Value(value));
    }
    drop(run);
    assert!(called.recv().is_err());
    assert!(!has_spare());
    assert_eq!(more(), [1, 1, 1]);
}

/// Though the isolate of the warm-up has the place, or is about to.
fn first_run_finds_its_state(state: &Snapshot) {
    load_ahead(state, &small()).unwrap();
    assert!(has_spare());
    let first = program("export default one").snapshot(state);
    let (ended, cost, has_one) = cost(first.keep_ready(KeepReady::Everything));
    ended.assert_value("1");
    assert_eq!((cost, has_one), (FOUND_ONE, true));
}

/// For states of some MiB.
fn large() -> Limits {
    Limits {
        heap_bytes: 128 * MIB,
        ..Limits::default()
    }
}

fn roomy(source: &str) -> Setup {
    let long = Duration::from_secs(60);
    Setup::new(source).limits(Limits {
        wall_time: long,
        cpu_time: long,
        ..large()
    })
}

/// The same, but no program has run in this process for it: a setup runs one.
fn state_from_elsewhere(code: &str) -> Snapshot {
    from_bytes(&bytes_from_elsewhere(code))
}

fn bytes_from_elsewhere(code: &str) -> Vec<u8> {
    static LAST: AtomicU32 = AtomicU32::new(0);
    let number = LAST.fetch_add(1, Ordering::Relaxed);
    let file = std::env::temp_dir().join(format!("isotape-state-{}-{number}", std::process::id()));
    let ended = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "stores_a_state_for_another_process"])
        .env(STATE_CODE, code)
        .env(STATE_FILE, &file)
        .status()
        .unwrap();
    assert!(ended.success());
    let bytes = std::fs::read(&file).unwrap();
    std::fs::remove_file(&file).unwrap();
    bytes
}

const STATE_CODE: &str = "ISOTAPE_STATE_CODE";
const STATE_FILE: &str = "ISOTAPE_STATE_FILE";

/// Only for [`bytes_from_elsewhere`].
#[test]
fn stores_a_state_for_another_process() {
    let Ok(code) = std::env::var(STATE_CODE) else {
        return;
    };
    std::fs::write(std::env::var(STATE_FILE).unwrap(), bytes_from(roomy(&code))).unwrap();
}

/// What a setup with this code leaves, as it is stored.
fn bytes_of(code: &str) -> Vec<u8> {
    bytes_from(Setup::new(code).limits(small()))
}

fn bytes_from(setup: Setup) -> Vec<u8> {
    match common::prepare(setup).outcome {
        Outcome::Environment(state) => state,
        other => panic!("no state: {other:?}"),
    }
}

fn from_bytes(bytes: &[u8]) -> Snapshot {
    // SAFETY: this process has just stored it.
    unsafe { Snapshot::from_state(Arc::new(bytes.to_vec())) }.unwrap()
}

/// A state, and what tells whether it is still in memory.
fn watched(code: &str) -> (Snapshot, Weak<Vec<u8>>) {
    let bytes = Arc::new(bytes_of(code));
    let watch = Arc::downgrade(&bytes);
    // SAFETY: as above.
    (unsafe { Snapshot::from_state(bytes) }.unwrap(), watch)
}

/// Until there is one for [`small`] limits.
fn warm_again() {
    while !has_spare() {
        cost(program("export default 1"));
    }
}
