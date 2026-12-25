//! All heaps of a process share 4 GiB of addresses. V8 ends the process when it finds no room there at
//! a bad moment, so each test here runs in a process of its own, one after another: they take gigabytes.
#![cfg(feature = "ptrcomp")]

mod common;

use std::collections::BTreeSet;
use std::ops::Range;
use std::process::Command;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;

use common::{Ended, Outcome, show, string};
use isotape_core::{Answer, Error, Limits, Lost, Outlet, Program, Run, Setup, Snapshot};
use isotape_protocol::Violation;

const MIB: usize = 1 << 20;

/// Runs `scene` in a process of its own.
fn alone(name: &str, scene: fn()) {
    const CHILD: &str = "ISOTAPE_SCENE";
    if std::env::var(CHILD).is_ok_and(|it| it == name) {
        // How long V8 keeps pages of programs that have ended. Its clock must not decide what a scene finds.
        v8::V8::set_flags_from_string("--memory-pool-timeout=3600");
        return scene();
    }
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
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

enum Said {
    Call(u32),
    Leaving(Lost),
    Ended(Ended),
}

struct Line(mpsc::Sender<Said>);

impl Outlet for Line {
    fn call(&self, call: u32, _: &mut Vec<u8>) {
        let _ = self.0.send(Said::Call(call));
    }
    fn leaving(&self, why: Lost) {
        let _ = self.0.send(Said::Leaving(why));
    }
    fn worn_out(&self, _: u32) {
        panic!("nothing was left behind");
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

fn program(heap_bytes: usize, body: &str) -> Program {
    let code = format!("export default async (_, host) => {{ {body} }}");
    let long = Duration::from_secs(120);
    Program::new(code).host_function("go").limits(Limits {
        heap_bytes,
        wall_time: long,
        cpu_time: long,
        ..Limits::default()
    })
}

/// How a program ended, and why its thread was lost with it, if it was.
#[derive(Debug, PartialEq)]
struct End {
    outcome: String,
    lost: Option<Lost>,
}

impl Actor {
    fn start(heap_bytes: usize, body: &str) -> Self {
        Self::of(program(heap_bytes, body))
    }

    fn of(program: Program) -> Self {
        let (line, says) = mpsc::channel();
        let run = isotape_core::start(program, Line(line)).unwrap();
        Self { run, says }
    }

    /// Waits until the program waits for the test, or ends.
    fn waits(&self) -> Result<u32, End> {
        let mut lost = None;
        loop {
            match self.says.recv().unwrap() {
                Said::Leaving(why) => lost = Some(why),
                Said::Call(call) => return Ok(call),
                Said::Ended(ended) => {
                    let outcome = match &ended.outcome {
                        Outcome::Ok(value) => show(value),
                        Outcome::Limit(limit) => (*limit).to_owned(),
                        other => format!("{other:?}"),
                    };
                    return Err(End { outcome, lost });
                }
            }
        }
    }

    fn go(&self, call: u32) {
        let value = Answer::Value(common::input(&string("go")));
        self.run.answer(call, value);
    }

    fn end(&self) -> End {
        self.waits().expect_err("it waits for the test")
    }

    /// What it waits for the test with, if it does already.
    fn has_called(&self) -> Option<u32> {
        match self.says.try_recv() {
            Ok(Said::Call(call)) => Some(call),
            Ok(_) => panic!("it ended"),
            Err(_) => None,
        }
    }

    fn has_said_something(&self) -> bool {
        self.says.try_recv().is_ok()
    }

    /// The isolate is gone too.
    fn gone(self) {
        drop(self.run);
        while self.says.recv().is_ok() {}
    }
}

fn bytes_of(code: &str) -> Vec<u8> {
    let long = Duration::from_secs(120);
    let setup = Setup::new(code).limits(Limits {
        heap_bytes: 1200 * MIB,
        wall_time: long,
        cpu_time: long,
        ..Limits::default()
    });
    match common::prepare(setup).outcome {
        Outcome::Environment(state) => state,
        other => panic!("no state: {other:?}"),
    }
}

fn state_of(code: &str) -> Snapshot {
    // SAFETY: this process has just stored it.
    unsafe { Snapshot::from_state(Arc::new(bytes_of(code))) }.unwrap()
}

/// `state` with other numbers for what it holds.
fn with_held(state: &[u8], bytes: usize, addresses: usize) -> Result<Snapshot, Error> {
    let mut state = state.to_vec();
    state[32..40].copy_from_slice(&(bytes as u64).to_le_bytes());
    state[40..48].copy_from_slice(&(addresses as u64).to_le_bytes());
    // SAFETY: this process has stored it, and V8's part is as it was.
    unsafe { Snapshot::from_state(Arc::new(state)) }
}

fn ended(outcome: &str) -> End {
    End {
        outcome: outcome.to_owned(),
        lost: None,
    }
}

/// Three of these have most of the range.
const THIRD: usize = 1090 * MIB;

/// 950 MiB in pages of 256 KiB, which V8 keeps for others when a program ends.
const IN_PAGES: &str = "const all = [];
    for (let i = 0; i < 118; i++) {
        const some = new Array(1024);
        for (let j = 0; j < 1024; j++) some[j] = new Array(1000).fill(1.5);
        all.push(some);
    }";

/// 880 MiB in pieces of 8 MiB.
const IN_PIECES: &str = "const all = [];
    for (let i = 0; i < 110; i++) all.push(new Array(1 << 20).fill(1.5));";

/// 2.6 GiB that belong to nobody.
fn fill_with_pages_of_ended_programs() {
    let programs: Vec<_> = (0..3)
        .map(|_| Actor::start(THIRD, &format!("{IN_PAGES} return all.length")))
        .collect();
    for program in programs {
        assert_eq!(program.end(), ended("118"));
        program.gone();
    }
    assert!(isotape_core::heap_range().1 > 2000 * MIB);
}

/// V8 looks for pages to close every second, and starts its task again after 5. Before the first program.
fn with_v8s_timer() {
    v8::V8::set_flags_from_string("--memory-pool-timeout=1");
    isotape_core::look_after_kept_pages_every(Duration::MAX);
}

/// `between`: what others do meanwhile. Waits for V8, however long that takes, but not for ever.
fn look_until_they_are_gone(mut between: impl FnMut()) {
    for _ in 0..600 {
        between();
        isotape_core::look_after_kept_pages();
        if isotape_core::heap_range().1 < 32 * MIB {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("still open: {} MiB", isotape_core::heap_range().1 / MIB);
}

struct Random(u64);

impl Random {
    fn below(&mut self, end: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (self.0 >> 33) % end
    }
}

/// The same for programs. They have `s`.
const RANDOM: &str = "const r = n => (s = (Math.imul(s, 1103515245) + 12345) >>> 1) % n;";

/// Objects of every shape: long and short, just past half a step of the range, tables that grow, garbage.
const WILD: &str = "let all = [];
    const text = '[' + '[1,2,3],'.repeat(20_000) + '0]';
    const shapes = [
        () => new Array(1 << (10 + r(12))).fill(1.5),
        () => Array.from({ length: 1 << r(9) }, () => new Array(16_800 + r(12_000)).fill(1.5)),
        () => { const it = 'x'.repeat(1 << (12 + r(13))) + r(100); it.indexOf('y'); return it },
        () => { const it = new Map(); for (let i = 1 << (8 + r(11)); i > 0; i--) it.set(i, i); return it },
        () => { const it = new WeakMap(); for (const some of all) it.set(new Object(some), it); return it },
        () => { const it = []; for (let i = 1 << (8 + r(14)); i > 0; i--) it.push(i + 0.5); it.length >>= r(4); return it },
        () => new WebAssembly.Table({ initial: 1 << (8 + r(13)), element: r(2) ? 'externref' : 'anyfunc' }),
        () => 'ab'.repeat(1 << (8 + r(10))).match(/ab/g),
        () => Array.from({ length: 1 << r(8) }, () => JSON.parse(text)),
        () => Array.from({ length: 1 << r(18) }, (_, i) => ({ i, some: [i, i + 0.5] })),
        () => Array.from({ length: 1 << r(11) }, () => { const it = new Array(16_800 + r(60_000)).fill(1.5); it.length = 1 + r(400); return it }),
        () => { all = all.filter(() => r(3)); return 0 },
        () => { for (let i = 0; i < 50; i++) new Array(1 << (10 + r(9))).fill(1.5); return 0 },
        () => { for (const it of all) if (it instanceof WebAssembly.Table && r(3) === 0) it.grow(1 << r(16)); return 0 },
    ];
    // Mostly one shape: a mistake about one would drown among the others.
    const favourite = shapes[r(shapes.length)];
    for (;;) {
        await host.go();
        for (let i = 1 + r(6); i > 0; i--) {
            try { all.push((r(3) ? favourite : shapes[r(shapes.length)])()) } catch {}
        }
        if (r(12) === 0) all = [];
    }";

scenes! {
    /// V8 keeps the pages of programs that have ended for a while. They are nobody's.
    fn pages_of_ended_programs_are_no_neighbours_loss() {
        fill_with_pages_of_ended_programs();
        let next: Vec<_> = (0..3)
            .map(|_| Actor::start(THIRD, &format!("{IN_PIECES} await host.go(); return all.length")))
            .collect();
        let calls: Vec<_> = next.iter().map(|program| program.waits().unwrap()).collect();
        for (program, call) in next.iter().zip(calls) {
            program.go(call);
            assert_eq!(program.end(), ended("110"));
        }
    }

    /// An isolate that waits for a run is made after these programs, and has no share. A run with other limits finds the
    /// range short.
    fn a_spare_isolate_goes_when_a_run_needs_the_room() {
        isotape_core::keep_a_spare(|_| std::process::abort());
        fill_with_pages_of_ended_programs();
        assert!(isotape_core::has_spare());
        let next = Actor::start(2048 * MIB, "return 1");
        assert_eq!(next.end(), ended("1"));
        next.gone();
        assert!(!isotape_core::has_spare());
        assert_eq!(isotape_core::counts().spares_dropped, 1);
    }

    /// 25 MiB in 50 MiB of addresses. The isolate that has the state already knows as much about them as one that loads it.
    fn a_run_counts_what_a_state_wastes_if_it_was_there_before() {
        let state = state_of("globalThis.all = [];
            for (let i = 0; i < 190; i++) all.push(new Array(16_800).fill(1.5));");
        // Garbage, so that V8 collects it all, and the program is counted.
        let code = "for (let i = 0; i < 40; i++) new Array(1 << 20).fill(1.5); await host.go(); return all.length";
        let nobodys = || {
            let run = Actor::of(program(120 * MIB, code).snapshot(&state));
            let call = run.waits().unwrap();
            let sums = isotape_core::heap_sums();
            run.go(call);
            assert_eq!(run.end(), ended("190"));
            run.gone();
            sums.1
        };
        nobodys();
        let without = nobodys();
        isotape_core::keep_a_spare(|_| std::process::abort());
        nobodys();
        nobodys();
        for _ in 0..3 {
            assert!(isotape_core::has_spare());
            let before = isotape_core::counts();
            let with = nobodys();
            isotape_core::has_spare();
            let after = isotape_core::counts();
            assert_eq!(after.isolates_ahead - before.isolates_ahead, 1);
            assert_eq!(after.isolates_from_a_state - before.isolates_from_a_state, 1);
            // Not to the page: V8 collects when it likes.
            assert!(with.abs_diff(without) < 16 * MIB, "{with} and not {without}");
        }
    }

    /// Loading a state cannot be broken off, so it is not begun where a run could need the room meanwhile. An isolate without
    /// one still fits there.
    fn no_state_is_loaded_ahead_while_so_much_is_nobodys() {
        let state = state_of("globalThis.one = 1");
        fill_with_pages_of_ended_programs();
        isotape_core::keep_a_spare(|_| std::process::abort());
        let has_one = |state: Option<&Snapshot>| {
            for _ in 0..2 {
                let run = program(16 * MIB, "return 1");
                let run = Actor::of(match state {
                    Some(state) => run.snapshot(state),
                    None => run,
                });
                assert_eq!(run.end(), ended("1"));
                run.gone();
            }
            isotape_core::has_spare()
        };
        assert!(!has_one(Some(&state)));
        assert_eq!(isotape_core::counts().isolates_ahead, 0);
        assert!(has_one(None));
    }

    /// There is room enough in all. But in a range full of holes the isolate would sooner or later be in the only place for
    /// what a run needs, and V8 does not always ask before it gives up. So there is none.
    fn a_spare_isolate_has_no_part_in_holes() {
        let text = |mib: usize| {
            state_of(&format!("globalThis.text = 'ab'.repeat({mib} << 19); text.indexOf('c')"))
        };
        let (state, other) = (text(28), text(40));
        isotape_core::keep_a_spare(|_| std::process::abort());
        let run = |state: &Snapshot, mib: usize| {
            let run = Actor::of(program(128 * MIB, "return text.length").snapshot(state));
            assert_eq!(run.end(), ended(&(mib * MIB).to_string()));
            run.gone();
            isotape_core::has_spare()
        };
        let place = Actor::start(200 * MIB, "const it = new Array(56 * 262144 - 1000); await host.go()");
        let leave = place.waits().unwrap();
        let pins = Actor::start(600 * MIB, "const pins = [];
            for (;;) {
                await host.go();
                const it = new Array(24 * 262144 - 1000);
                it.length = 40_000;
                pins.push(it);
            }");
        let mut call = pins.waits().unwrap();
        run(&state, 28);
        assert!(run(&state, 28));
        // Each large array is cut short, and what stays of it pins its place. V8 gives back the rest when it collects
        // garbage.
        while largest_hole() >= 25 * MIB {
            pins.go(call);
            call = pins.waits().unwrap();
        }
        assert!(!isotape_core::has_spare());
        assert_eq!(isotape_core::counts().spares_dropped, 1);
        place.go(leave);
        place.end();
        place.gone();
        assert!(largest_hole() >= 50 * MIB);
        // One after the other, and then one that would not fit beside an isolate with the first state.
        for _ in 0..4 {
            assert!(!run(&state, 28));
        }
        assert!(!run(&other, 40));
        assert_eq!(isotape_core::counts().isolates_ahead, 1);
        // With the holes gone there is one again.
        pins.run.cancel();
        pins.end();
        pins.gone();
        run(&state, 28);
        assert!(run(&state, 28));
    }

    /// Else its pages would stay nobody's, and keep others from beginning, until the program collects garbage.
    fn a_run_is_charged_for_the_spare_isolate_it_gets() {
        isotape_core::keep_a_spare(|_| std::process::abort());
        while !isotape_core::has_spare() {
            let run = Actor::start(64 * MIB, "return 1");
            assert_eq!(run.end(), ended("1"));
            run.gone();
        }
        let (_, nobodys) = isotape_core::heap_sums();
        assert!(nobodys > MIB, "{nobodys}: an isolate that no run has");
        let before = isotape_core::counts();
        let run = Actor::start(64 * MIB, "await host.go(); return 1");
        let call = run.waits().unwrap();
        let after = isotape_core::counts();
        assert_eq!(after.isolates, before.isolates, "it got the one there was");
        assert_eq!(isotape_core::heap_sums().1, 0);
        run.go(call);
        assert_eq!(run.end(), ended("1"));
    }

    /// The same for the run that got it: it is better off with the room than with the isolate.
    fn a_run_lets_go_of_its_spare_isolate_if_it_needs_the_room() {
        isotape_core::keep_a_spare(|_| std::process::abort());
        fill_with_pages_of_ended_programs();
        let beside = Actor::start(512 * MIB, "await host.go(); return 1");
        let call = beside.waits().unwrap();
        assert!(isotape_core::has_spare());
        let before = isotape_core::counts();
        let next = Actor::start(THIRD, "return 1");
        assert_eq!(next.end(), ended("1"));
        next.gone();
        let after = isotape_core::counts();
        assert_eq!(after.spares_dropped - before.spares_dropped, 1);
        beside.go(call);
        assert_eq!(beside.end(), ended("1"));
    }

    /// V8 gives pages that one program has left to any that needs some, and asks nobody. So a program could take them
    /// on top of its share, and the one they were meant for would miss them. Whoever begins finds its share free.
    fn pages_v8_hands_on_are_no_neighbours_loss() {
        // 700 MiB in 1325 MiB of addresses, and the share has 1400.
        let wasteful = "const all = [];
            for (let i = 0; i < 5300; i++) all.push(new Array(16_800).fill(1.5));
            await host.go();
            for (let i = 0; i < 300_000; i++) all.push(new Array(1000).fill(1.5));
            return all.length";
        let wasteful = [(); 2].map(|()| Actor::start(1352 * MIB, wasteful));
        let calls = wasteful.each_ref().map(|program| program.waits().unwrap());
        // With the next one no address is left beyond the shares.
        let fill = "const all = [];
            for (let i = 0; i < 88_000; i++) all.push(new Array(1000).fill(1.5));
            return all.length";
        let before = Actor::start(736 * MIB, fill);
        assert_eq!(before.end(), ended("88000"));
        before.gone();
        let next = Actor::start(736 * MIB, &format!("await host.go(); {fill}"));
        let go = next.waits().unwrap();
        let open = isotape_core::heap_range().1;
        assert!(open + 736 * MIB <= 3968 * MIB, "{open} open");
        for (program, call) in wasteful.iter().zip(calls) {
            program.go(call);
        }
        next.go(go);
        assert_eq!(next.end(), ended("88000"));
        // The first may have what the other one gives back.
        for program in wasteful {
            let end = program.end();
            assert!(end == ended("memory") || end == ended("305300"), "{end:?}");
        }
    }

    /// An array of 132 KiB takes 256 KiB of addresses, and V8 counts 132 against the limit.
    fn who_wastes_addresses_leaves_the_others_theirs() {
        let neighbour = Actor::start(THIRD, &format!("await host.go(); {IN_PIECES} return all.length"));
        let call = neighbour.waits().unwrap();
        // 940 MiB each, and 1750 MiB of addresses.
        let wasteful = "const all = [];
            for (let i = 0; i < 7000; i++) all.push(new Array(16_800).fill(1.5));
            await host.go(); return all.length";
        let wasteful: Vec<_> = (0..2).map(|_| Actor::start(THIRD, wasteful)).collect();
        for program in &wasteful {
            if let Err(end) = program.waits() {
                assert_eq!(end, ended("memory"));
            }
        }
        neighbour.go(call);
        assert_eq!(neighbour.end(), ended("110"));
        assert_eq!(Actor::start(16 * MIB, "return 1").end(), ended("1"));
    }

    /// V8 gives back the memory of an array that is cut short, and keeps its 256 KiB of addresses. Then 4 KiB count
    /// against the limit.
    fn who_keeps_the_addresses_of_short_arrays_leaves_the_others_theirs() {
        let neighbour = Actor::start(THIRD, &format!("await host.go(); {IN_PIECES} return all.length"));
        let call = neighbour.waits().unwrap();
        let wasteful = "const all = [];
            for (let i = 0; i < 12_000; i++) {
                const array = new Array(16_800).fill(1.5);
                array.length = 1;
                all.push(array);
            }
            await host.go(); return all.length";
        let wasteful: Vec<_> = (0..2).map(|_| Actor::start(THIRD, wasteful)).collect();
        for program in &wasteful {
            if let Err(end) = program.waits() {
                assert_eq!(end, ended("memory"));
            }
        }
        neighbour.go(call);
        assert_eq!(neighbour.end(), ended("110"));
        assert_eq!(Actor::start(16 * MIB, "return 1").end(), ended("1"));
    }

    /// They take the addresses they have bytes, or little more. Shares take the whole range, and each program may use
    /// all its limit has room for.
    fn large_arrays_count_once() {
        let others = [2048, 1136].map(|heap| Actor::start(heap * MIB, "await host.go(); return 1"));
        let calls = others.each_ref().map(|other| other.waits().unwrap());
        // 220 MiB each time, in pieces of 1 MiB, 512 KiB and 256 KiB that are nearly full.
        for (count, length) in [(220, 130_000), (440, 64_500), (880, 32_000)] {
            let run = Actor::start(256 * MIB, &format!("const all = [];
                const large = new Array({length}).fill(1.5);
                for (let i = 0; i < {count}; i++) all.push(large.slice());
                return all.length"));
            assert_eq!(run.end(), ended(&count.to_string()), "{length}");
            run.gone();
        }
        for (other, call) in others.iter().zip(calls) {
            other.go(call);
            assert_eq!(other.end(), ended("1"));
        }
    }

    /// V8 could give the place of a large array that is garbage to another program, without a question to us. Then it
    /// still counted for the one that had dropped it, and the more the other one kept, the less was left for that.
    fn whoever_drops_large_arrays_does_not_pay_for_a_neighbour() {
        // With these and the two below no address is left beyond the shares.
        let others = [2048, 1056].map(|heap| Actor::start(heap * MIB, "await host.go(); return 1"));
        let calls = others.each_ref().map(|other| other.waits().unwrap());
        // A copy makes one large object. `fill` would make a second one that is dropped.
        let large = "const large = new Array(130_000).fill(1.5);";
        // V8 collects garbage after enough small objects. Then the large ones are gone.
        let drops = Actor::start(32 * MIB, &format!("{large} for (let round = 0; round < 44; round++) {{
                await host.go();
                for (let i = 0; i < 12; i++) large.slice();
                for (let i = 0; i < 200; i++) Array.from({{ length: 10_000 }}, (_, i) => ({{ i }}));
            }}
            // About half of its limit.
            return Array.from({{ length: 800_000 }}, (_, i) => ({{ i }})).length"));
        let keeps = Actor::start(256 * MIB, &format!("{large} const all = [];
            for (let round = 0; round < 44; round++) {{
                await host.go();
                for (let i = 0; i < 5; i++) all.push(large.slice());
            }}
            await host.go();
            return all.length"));
        let mut call = drops.waits().unwrap();
        for round in 0..44 {
            drops.go(call);
            match drops.waits() {
                Ok(next) => call = next,
                Err(end) => assert_eq!((round, end), (43, ended("800000"))),
            }
            keeps.go(keeps.waits().unwrap());
        }
        keeps.go(keeps.waits().unwrap());
        assert_eq!(keeps.end(), ended("220"));
        for (other, call) in others.iter().zip(calls) {
            other.go(call);
            assert_eq!(other.end(), ended("1"));
        }
    }

    /// V8 counts the machine code of regular expressions against the limit, though it is not in the range. Whoever
    /// fills the rest is stopped, and does not lose the thread.
    fn machine_code_counts_against_the_limit() {
        let neighbour = Actor::start(16 * MIB, "await host.go(); return 'still here'");
        let call = neighbour.waits().unwrap();
        let run = Actor::start(128 * MIB, "const expressions = [];
            const word = n => {
                let word = '';
                for (let k = 0; k < 6; k++) {
                    word += String.fromCharCode(97 + n % 26);
                    n = (n * 31 + 17) >>> 0;
                }
                return word;
            };
            for (let i = 0; i < 1000; i++) {
                const words = Array.from({ length: 400 }, (_, j) => word((i * 7919 + j * 104729 + 12345) >>> 0));
                const expression = new RegExp(words.join('|'));
                // The second time V8 makes machine code.
                expression.test('zzzz qqqq xxxx');
                expression.test('zzzz qqqq xxxy');
                expressions.push(expression);
            }
            const all = [];
            for (;;) {
                for (let i = 0; i < 20_000; i++) all.push({ i, some: [i, i + 0.5] });
                for (const expression of expressions) expression.test('zzzz qqqq xxxx');
            }");
        assert_eq!(run.end(), ended("memory"));
        neighbour.go(call);
        assert_eq!(neighbour.end(), ended("\"still here\""));
    }

    /// Alone there is room enough for that.
    fn a_program_alone_may_waste_addresses() {
        let program = Actor::start(256 * MIB, "const all = [];
            for (let i = 0; i < 1500; i++) all.push('x'.repeat(150_000 + i));
            for (const text of all) text.indexOf('y');
            return all.length");
        assert_eq!(program.end(), ended("1500"));
    }

    /// What is on the heap may be garbage. V8 collects it before a program is stopped for a large object.
    fn garbage_does_not_count_against_a_large_object() {
        let program = Actor::start(
            64 * MIB,
            "let all = Array.from({ length: 900_000 }, (_, i) => ({ i, next: i + 0.5 }));
            const length = all.length;
            all = undefined;
            const text = 'a'.repeat(90 << 20);
            text.indexOf('b');
            return length",
        );
        assert_eq!(program.end(), ended("900000"));
    }

    /// The others need the rest of the range, and most of what this program wastes is garbage. A small collection
    /// does not see that, so it is no reason to stop anybody.
    fn wasted_addresses_that_are_garbage_do_not_end_a_program() {
        let others = [2048, 892].map(|heap| Actor::start(heap * MIB, "await host.go(); return 1"));
        let calls = others.each_ref().map(|other| other.waits().unwrap());
        // At most 250 MiB in 500 MiB of addresses are in use. The share has 548.
        let run = Actor::start(500 * MIB, "let all = []; let count = 0;
            for (let i = 0; i < 20_000; i++) {
                if (all.length === 2000) all = [];
                all.push(new Array(16_800).fill(1.5));
                count += all.at(-1).length;
            }
            return count");
        assert_eq!(run.end(), ended("336000000"));
        for (other, call) in others.iter().zip(calls) {
            other.go(call);
            assert_eq!(other.end(), ended("1"));
        }
    }

    /// Each result has 130 KiB in 256 KiB of addresses, and the one call that makes them all does not look whether the
    /// program is stopped.
    fn addresses_wasted_in_one_call_are_the_loss_of_that_program() {
        let neighbour = "await host.go();
            const all = [];
            for (let i = 0; i < 25; i++) {
                const some = new Array(1024);
                for (let j = 0; j < 1024; j++) some[j] = { a: new Array(400).fill(1.5) };
                all.push(some);
            }
            return all.length";
        let hostile = "const text = 'a'.repeat(133_000); text.indexOf('b');
            const all = new Array(3_000_000).fill('b').fill(text, 0, 1000);
            await host.go();
            return all.map(Function.prototype.call, String.prototype.toUpperCase).length";
        let start = |code, count| {
            let runs: Vec<_> = (0..count).map(|_| Actor::start(128 * MIB, code)).collect();
            let calls: Vec<_> = runs.iter().map(|run| run.waits().unwrap()).collect();
            runs.into_iter().zip(calls).collect::<Vec<_>>()
        };
        let neighbours = start(neighbour, 3);
        let hostile = start(hostile, 17);
        for (run, call) in &hostile {
            run.go(*call);
        }
        // The neighbours need the room when it is gone.
        for (run, _) in &hostile {
            assert_eq!(run.end().outcome, "memory");
        }
        assert!(isotape_core::heap_range().1 <= 3584 * MIB);
        for (run, call) in &neighbours {
            run.go(*call);
        }
        for (run, _) in &neighbours {
            assert_eq!(run.end(), ended("25"));
        }
    }

    /// The table of an old `WeakMap` that grows to 131 KiB goes straight among the old objects. V8 collects no garbage
    /// for that, so nobody counts afterwards what it wastes.
    fn addresses_wasted_among_old_objects_are_counted() {
        let others = [2048, 892].map(|heap| Actor::start(heap * MIB, "await host.go(); return 1"));
        let calls = others.each_ref().map(|other| other.waits().unwrap());
        // 440 MiB in 875 MiB of addresses, and the share has 548.
        let run = Actor::start(500 * MIB, "const all = [];
            const keys = Array.from({ length: 5462 }, (_, i) => ({ i }));
            for (let i = 0; i < 3500; i++) {
                const map = new WeakMap();
                for (let k = 0; k < 5461; k++) map.set(keys[k], k);
                all.push(map);
            }
            for (const map of all) map.set(keys[5461], 0);
            await host.go()");
        assert_eq!(run.end(), ended("memory"));
        for (other, call) in others.iter().zip(calls) {
            other.go(call);
            assert_eq!(other.end(), ended("1"));
        }
    }

    /// Shares take the whole range, and each program may use all its limit has room for.
    fn all_programs_may_be_full_at_once() {
        let others = [2048, 1264].map(|heap| Actor::start(heap * MIB, "await host.go(); return 1"));
        let calls = others.each_ref().map(|other| other.waits().unwrap());
        let run = Actor::start(128 * MIB, "const all = [];
            for (let i = 0; i < 1_300_000; i++) all.push({ i, text: [i, i + 0.5] });
            return all.length");
        assert_eq!(run.end(), ended("1300000"));
        for (other, call) in others.iter().zip(calls) {
            other.go(call);
            assert_eq!(other.end(), ended("1"));
        }
    }

    /// 91 MiB in 182 MiB of addresses. What the state wastes is a part of the share: a program for whose limits alone
    /// there is room is refused, and one that has all of it begins at once.
    fn what_a_state_wastes_is_there_before_the_program_begins() {
        let state = "globalThis.all = [];
            for (let i = 0; i < 700; i++) all.push(new Array(16_800).fill(1.5));";
        let state = state_of(state);
        let from_state = || program(120 * MIB, "return all.length").snapshot(&state);
        assert_eq!(Actor::of(from_state()).end(), ended("700"));
        // With these two there is room for the limits of a third one, and for no more.
        let others = [2048, 1272].map(|heap| Actor::start(heap * MIB, "await host.go(); return 1"));
        let calls = others.each_ref().map(|other| other.waits().unwrap());
        let refused = isotape_core::start(from_state(), Line(mpsc::channel().0));
        let Err(Error::NoHeapLeft { asked, left }) = refused else {
            panic!("it was taken");
        };
        assert_eq!(left, 168 * MIB);
        // Less where the pages of the system are larger: 16 KiB on a Mac, and each array fills its last one.
        assert!((240 * MIB..270 * MIB).contains(&asked), "{asked}");
        let [large, small] = others;
        small.go(calls[1]);
        assert_eq!(small.end(), ended("1"));
        assert_eq!(Actor::of(from_state()).end(), ended("700"));
        large.go(calls[0]);
        assert_eq!(large.end(), ended("1"));
    }

    /// 500 MiB in 1000 MiB of addresses, twice, beside a program that has all but some of the rest and uses it.
    fn states_that_waste_addresses_load_beside_a_full_program() {
        let state = "globalThis.all = [];
            for (let i = 0; i < 3890; i++) all.push(new Array(16_800).fill(1.5));";
        let state = state_of(state);
        let neighbour = Actor::start(1160 * MIB, &format!("{IN_PIECES} {} await host.go(); return all.length",
            "for (let i = 0; i < 25; i++) all.push(new Array(1 << 20).fill(1.5));"));
        let call = neighbour.waits().unwrap();
        let runs = [(); 2].map(|()| Actor::of(program(620 * MIB, "return all.length").snapshot(&state)));
        for run in &runs {
            assert_eq!(run.end(), ended("3890"));
        }
        neighbour.go(call);
        assert_eq!(neighbour.end(), ended("135"));
    }

    /// 500 MiB in 1000 MiB of addresses is about the most a state can waste. It fits beside the largest heap there is.
    fn the_most_wasteful_state_starts_with_the_largest_heap() {
        let state = "globalThis.all = [];
            for (let i = 0; i < 3890; i++) all.push(new Array(16_800).fill(1.5));";
        let state = state_of(state);
        let run = Actor::of(program(Limits::MAX_HEAP_BYTES, "return all.length").snapshot(&state));
        assert_eq!(run.end(), ended("3890"));
    }

    /// The numbers that come with a state are not true: 182 MiB of addresses, and it says none, or fewer than
    /// bytes. That is the loss of whoever starts from it.
    fn a_state_that_says_too_little_takes_nothing_from_others() {
        let state = bytes_of("globalThis.all = [];
            for (let i = 0; i < 700; i++) all.push(new Array(16_800).fill(1.5));");
        // With these two and one of the runs below no address is left.
        let others = [2048, 1272].map(|heap| {
            Actor::start(heap * MIB, "await host.go(); return new Array(12 << 20).fill(1.5).length")
        });
        let calls = others.each_ref().map(|other| other.waits().unwrap());
        for (bytes, addresses) in [(0, 0), (100 * MIB, 0), (usize::MAX, 1), (usize::MAX, usize::MAX)] {
            let state = with_held(&state, bytes, addresses).unwrap();
            let run = "for (;;) globalThis.last = Array.from({ length: 1000 }, (_, i) => ({ i }))";
            let run = Actor::of(program(120 * MIB, run).snapshot(&state));
            assert_eq!(run.end(), ended("memory"));
            run.gone();
        }
        for (other, call) in others.iter().zip(calls) {
            other.go(call);
            assert_eq!(other.end(), ended("12582912"));
        }
        // No run would ever have that much.
        assert!(matches!(with_held(&state, 0, 3000 * MIB), Err(Error::ForeignState)));
    }

    /// Both states have 1000 MiB of addresses and say none. When the second is there the range is short, and what
    /// each has must be found out although neither collects garbage. There is room for one of them.
    ///
    /// The neighbour needs its part in single steps. The two states lie mixed in the range, so that what one leaves
    /// behind is full of holes, and V8 may find none for a larger piece: see `holes_cost_one_program_and_not_the_process`.
    fn programs_are_counted_when_the_range_is_short() {
        let state = bytes_of("globalThis.all = [];
            for (let i = 0; i < 3890; i++) all.push(new Array(16_800).fill(1.5));");
        let state = with_held(&state, 0, 0).unwrap();
        let neighbour = Actor::start(2000 * MIB, "await host.go(); const all = [];
            for (let i = 0; i < 7400; i++) all.push(new Array(30_000).fill(1.5));
            return all.length");
        let call = neighbour.waits().unwrap();
        let runs = [(); 2].map(|()| {
            Actor::of(program(620 * MIB, "for (;;);").snapshot(&state))
        });
        while !runs.iter().any(Actor::has_said_something) {
            std::thread::yield_now();
        }
        // Until its isolate is gone too, and with that its share. Not until the other one is counted: if that has loaded
        // only after that, there is room enough, and nobody asks it before someone needs the room.
        while isotape_core::heap_sums().0 >= (2048 + 668 + 668) * MIB {
            std::thread::yield_now();
        }
        neighbour.go(call);
        assert_eq!(neighbour.end(), ended("7400"));
        for run in &runs {
            run.run.cancel();
        }
    }

    /// The first state has 1000 MiB of addresses and says none. While it loads the second run begins to wait, and
    /// finds nobody to count. The first one never collects garbage, and has enough room itself.
    fn who_begins_while_a_run_waits_is_counted() {
        let state = bytes_of("globalThis.all = [];
            for (let i = 0; i < 3890; i++) all.push(new Array(16_800).fill(1.5));");
        let state = with_held(&state, 0, 0).unwrap();
        let neighbour = Actor::start(2000 * MIB, "await host.go(); return 1");
        let call = neighbour.waits().unwrap();
        let first = Actor::of(program(620 * MIB, "for (;;);").snapshot(&state));
        while isotape_core::heap_range().1 < 700 * MIB {
            std::thread::yield_now();
        }
        let second = Actor::start(620 * MIB, "return 2");
        assert_eq!(second.end(), ended("2"));
        // The first one has to end if the second one needs its room, and may go on if that was quicker. If it has come
        // to its time limit, the second one has waited for that.
        first.run.cancel();
        assert_ne!(first.end().outcome, "wall");
        neighbour.go(call);
        assert_eq!(neighbour.end(), ended("1"));
    }

    /// V8 finds no place for a long text of the state while it makes the isolate, and stumbles over that before
    /// anybody can tell it what to do then. That costs the run and not the process.
    fn a_state_that_finds_no_place_costs_one_run() {
        let state = state_of("globalThis.text = 'ab'.repeat(240 << 20); text.indexOf('c')");
        let holes = "const pins = []; let all = [];
            const add = size => {
                all.push(new Array(size).fill(1.5));
                pins.push(new Array(16_800).fill(1.5));
            };
            for (let i = 0; i < 720; i++) add(1 << 17);
            await host.go();
            all = [];
            for (;;) { add(1 << 19); await host.go(); }";
        let neighbour = Actor::start(16 * MIB, "await host.go(); return 'still here'");
        let call = neighbour.waits().unwrap();
        // One after another. Together they fill 3240 MiB.
        let mut programs = [(); 3].map(|()| {
            let program = Actor::start(920 * MIB, holes);
            let call = program.waits().unwrap();
            (program, call)
        });
        let mut all_go_on = || {
            for (program, call) in &mut programs {
                program.go(*call);
                *call = program.waits().unwrap();
            }
        };
        // Where V8 puts the next arrays is its own affair, and so is when it collects the first ones. So until those are
        // gone, and no hole is left for the 480 MiB of the text. V8 may still be closing pieces, so with some to spare.
        while isotape_core::heap_range().1 > 2000 * MIB || largest_hole() > 440 * MIB {
            all_go_on();
        }
        let run = Actor::of(program(560 * MIB, "return text.length").snapshot(&state)).end();
        // Nothing of the program ran.
        let lost = Some(Lost::OutOfMemory);
        assert_eq!(run, End { outcome: "InputTooLarge".to_owned(), lost });
        all_go_on();
        neighbour.go(call);
        assert_eq!(neighbour.end(), ended("\"still here\""));
    }

    /// V8 lets one object through whatever the limit is.
    fn one_large_object_past_the_limit_ends_the_program_and_nothing_else() {
        let neighbour = Actor::start(64 * MIB, "await host.go(); return 'still here'");
        let call = neighbour.waits().unwrap();
        for code in [
            "const text = 'a'.repeat(2 ** 28); text.indexOf('b'); await host.go()",
            "const map = new Map(); for (let i = 0;; i++) map.set(i, i)",
        ] {
            assert_eq!(Actor::start(64 * MIB, code).end(), ended("memory"), "{code}");
        }
        neighbour.go(call);
        assert_eq!(neighbour.end(), ended("\"still here\""));
    }

    fn an_answer_larger_than_the_heap_ends_the_program() {
        let program = Actor::start(16 * MIB, "return (await host.go()).length");
        let call = program.waits().unwrap();
        let text = "a".repeat(17 * MIB);
        program.run.answer(call, Answer::Value(common::input(&string(&text))));
        assert_eq!(program.end(), ended("memory"));
    }

    /// Four strings of 1 GiB. Without a count they fill the range, and whoever starts next ends the process.
    fn strings_of_a_gib_leave_room_for_others() {
        let neighbour = Actor::start(64 * MIB, "await host.go(); return 'still here'");
        let call = neighbour.waits().unwrap();
        let text = "const text = '\\u1234'.repeat(2 ** 29 - 30); text.indexOf('b'); await host.go()";
        let programs: Vec<_> = (0..4).map(|_| Actor::start(64 * MIB, text)).collect();
        for program in &programs {
            // Lost or not: that long a copy may take more than the second a program has to stop.
            assert_eq!(program.waits().unwrap_err().outcome, "memory");
        }
        neighbour.go(call);
        assert_eq!(neighbour.end(), ended("\"still here\""));
    }

    /// Nothing can be refused to an isolate that is being made. One program uses all it may, and another has left
    /// more pages than the next ones leave room for.
    fn isolates_begin_while_the_range_is_full() {
        // 240 MiB in pieces of 8 MiB, which V8 cannot take from the pages it keeps.
        let state = "globalThis.all = [];
            for (let i = 0; i < 30; i++) all.push(new Array(1 << 20).fill(1.5));";
        let state = state_of(state);
        let before = [(); 2].map(|()| Actor::start(700 * MIB, "const all = [];
            for (let i = 0; i < 80_000; i++) all.push(new Array(1000).fill(1.5));
            await host.go(); return all.length"));
        let calls = before.each_ref().map(|program| program.waits().unwrap());
        let filler = Actor::start(
            2000 * MIB,
            "const all = [];
            for (let i = 0; i < 240; i++) all.push(new Array(1 << 20).fill(1.5));
            for (;;) await host.go()",
        );
        let call = filler.waits().unwrap();
        for (program, call) in before.into_iter().zip(calls) {
            program.go(call);
            assert_eq!(program.end(), ended("80000"));
            program.gone();
        }
        // 1920 MiB of the filler, and 620 that each of the others has left.
        assert!(isotape_core::heap_range().1 >= 3160 * MIB);
        let plain: Vec<_> = (0..8).map(|_| Actor::start(16 * MIB, "return 1")).collect();
        for program in plain {
            assert_eq!(program.end(), ended("1"));
        }
        let large: Vec<_> = (0..2)
            .map(|_| {
                let program = program(600 * MIB, "return all.length + all[29][7]").snapshot(&state);
                Actor::of(program)
            })
            .collect();
        for program in large {
            assert_eq!(program.end(), ended("31.5"));
        }
        filler.go(call);
        filler.waits().unwrap();
    }

    /// Programs leave the range full of holes, none of them large enough. That costs a neighbour who needs more
    /// in one piece, but not the process.
    fn holes_cost_one_program_and_not_the_process() {
        let holes = "const pins = [];
            for (let size = 1 << 19; size <= 1 << 23; size *= 2) {
                let all = [];
                for (let i = 0; i < 800 / (size >> 17); i++) {
                    all.push(new Array(size).fill(1.5));
                    pins.push(new Array(16_800).fill(1.5));
                }
            }
            await host.go(); return pins.length";
        // Both begin before: nothing does any more once a program is lost.
        let waits = |code: &str| {
            let program = Actor::start(100 * MIB, &format!("await host.go(); {code}"));
            let call = program.waits().unwrap();
            (program, call)
        };
        let (large, go_large) = waits("return new Array(12 << 20).fill(1.5).length");
        let (small, go_small) = waits("return Array.from({ length: 1e6 }, (_, i) => ({ i })).length");
        let programs: Vec<_> = (0..3).map(|_| Actor::start(1000 * MIB, holes)).collect();
        for program in &programs {
            // They may well meet the holes themselves.
            let _ = program.waits();
        }
        assert!(isotape_core::heap_range().1 < 3 << 30);
        assert!(largest_hole() < 96 * MIB);
        large.go(go_large);
        assert_eq!(large.end().outcome, "memory");
        small.go(go_small);
        assert_eq!(small.end(), ended("1000000"));
    }

    /// Programs make and drop objects of every shape, one program at a time, and after each step the sums are right.
    /// Shares take the whole range. Nothing the others do may cost the two that keep to small objects.
    ///
    /// `ISOTAPE_SEED` takes another way through it. The one we take sees it if what large objects waste is not counted.
    fn random_programs_keep_to_their_shares() {
        let seed = std::env::var("ISOTAPE_SEED").map_or(2, |it| it.parse().unwrap());
        let mut random = Random(seed);
        // Its state wastes 91 MiB.
        let state = "globalThis.kept = [];
            for (let i = 0; i < 700; i++) kept.push(new Array(16_800).fill(1.5));";
        let state = state_of(state);
        let modest = |heap: usize, seed| {
            // Half of the limit.
            let most = heap / 2 * 1024;
            Actor::start(heap * MIB, &format!("{RANDOM} let s = {seed}, size = 0;
                const all = [];
                for (;;) {{
                    await host.go();
                    all.length = r(all.length + 1);
                    size = all.reduce((sum, it) => sum + it.length / 128, 0);
                    while (size < {most}) {{
                        const some = new Array(128 * (1 + r(60))).fill(1.5);
                        size += some.length / 128;
                        all.push(some);
                    }}
                }}"))
        };
        let wild = |heap: usize, seed| {
            let program = program(heap * MIB, &format!("{RANDOM} let s = {seed}; {WILD}"));
            Actor::of(if heap == FROM_STATE { program.snapshot(&state) } else { program })
        };
        const MODEST: [usize; 2] = [500, 612];
        const FROM_STATE: usize = 125;
        const HEAPS: [usize; 4] = [900, 700, 360, FROM_STATE];
        let mut programs: Vec<_> = MODEST.map(|heap| modest(heap, random.below(1000))).into();
        programs.extend(HEAPS.map(|heap| wild(heap, random.below(1000))));
        // `None`: it begins, or waits for its share. The others may have more than theirs.
        let mut calls: Vec<_> = programs.iter().map(|program| program.waits().ok()).collect();
        let (mut checked, mut is_lost) = (0, false);
        'steps: for step in 0..200 {
            let at = random.below(programs.len() as u64) as usize;
            if let Some(call) = calls[at] {
                programs[at].go(call);
                calls[at] = match programs[at].waits() {
                    Ok(call) => Some(call),
                    Err(end) => {
                        assert!(at >= MODEST.len(), "step {step}: {end:?}");
                        assert_eq!(end.outcome, "memory", "step {step}");
                        if end.lost.is_some() {
                            // <https://github.com/rifty-labs/isotape/issues/6>. Now nothing begins any more.
                            is_lost = true;
                            break 'steps;
                        }
                        let next = wild(HEAPS[at - MODEST.len()], random.below(1000));
                        std::mem::replace(&mut programs[at], next).gone();
                        None
                    }
                };
            }
            for (program, call) in programs.iter().zip(&mut calls) {
                *call = call.or_else(|| program.has_called());
            }
            if calls.contains(&None) {
                continue;
            }
            checked += 1;
            let (shares, nobodys) = isotape_core::heap_sums();
            assert!(shares + nobodys <= 3968 * MIB, "step {step}: {shares} and {nobodys}");
            assert!(isotape_core::heap_range().1 <= shares + nobodys, "step {step}");
            check_the_count(0);
        }
        eprintln!("checked {checked} steps, a thread was lost: {is_lost}");
        assert!(checked >= if is_lost { 1 } else { 100 }, "{checked}");
        for (program, call) in programs.iter().zip(calls).take(MODEST.len()) {
            program.go(call.unwrap());
            program.waits().unwrap();
        }
    }

    /// V8 closes them on a thread of its own, but not always by itself. The test looks in place of our thread.
    fn pages_of_ended_programs_go_while_a_program_goes_on() {
        with_v8s_timer();
        // It keeps what it has.
        let beside = Actor::start(100 * MIB, "const all = Array.from({ length: 1000 }, (_, i) => ({ i }));
            await host.go(); return all.reduce((sum, { i }) => sum + i, 0)");
        let call = beside.waits().unwrap();
        fill_with_pages_of_ended_programs();
        look_until_they_are_gone(|| ());
        check_the_count(0);
        beside.go(call);
        assert_eq!(beside.end(), ended("499500"));
        assert_eq!(Actor::start(THIRD, &format!("{IN_PAGES} return all.length")).end(), ended("118"));
    }

    fn a_tenant_with_a_run_now_and_then_does_not_keep_the_pages_of_another() {
        with_v8s_timer();
        fill_with_pages_of_ended_programs();
        look_until_they_are_gone(|| {
            let small = Actor::of(program(16 * MIB, "return 1").tenant(2));
            assert_eq!(small.end(), ended("1"));
            small.gone();
        });
    }

    /// Nor one that collects garbage all the time.
    fn a_tenant_that_collects_garbage_does_not_keep_the_pages_of_another() {
        with_v8s_timer();
        let busy = "for (;;) { for (let i = 0; i < 5000; i++) new Array(1000).fill(1.5); await host.go(); }";
        let busy = Actor::of(program(64 * MIB, busy).tenant(2));
        let mut call = busy.waits().unwrap();
        fill_with_pages_of_ended_programs();
        look_until_they_are_gone(|| {
            busy.go(call);
            call = busy.waits().unwrap();
        });
    }

    /// Each of those that wait is charged for more than it has opened, so the sum of what is nobody's is too small.
    fn programs_that_wait_do_not_hide_the_pages_of_another() {
        isotape_core::look_after_kept_pages_every(Duration::MAX);
        // One after another: one that begins while the next is waiting for its share is counted, and then charged for what
        // it has. So many that they are charged for more than all has open here, whatever `large` leaves.
        let _waiting: Vec<_> = (0..12)
            .map(|_| {
                let program = Actor::of(program(16 * MIB, "await host.go()").tenant(2));
                program.waits().unwrap();
                program
            })
            .collect();
        let large = Actor::start(128 * MIB, "const all = []; for (let i = 0; i < 6000; i++) all.push(new Array(1000).fill(1.5)); return all.length");
        assert_eq!(large.end(), ended("6000"));
        large.gone();
        assert_eq!(isotape_core::heap_sums().1, 0, "bytes that are seen to be nobody's");
        assert!(isotape_core::heap_range().1 > 48 * MIB, "{} MiB open", isotape_core::heap_range().1 / MIB);
        assert!(isotape_core::is_looking_after_kept_pages());
    }

    /// As in a service, but all times are shorter. The thread's is the longer one, as there: see [`with_v8s_timer`].
    fn a_thread_looks_after_the_pages_and_sleeps_and_does_so_again() {
        with_v8s_timer();
        isotape_core::look_after_kept_pages_every(Duration::from_millis(5500));
        for _ in 0..2 {
            let large = Actor::start(THIRD, &format!("{IN_PAGES} return all.length"));
            assert_eq!(large.end(), ended("118"));
            large.gone();
            while isotape_core::heap_range().1 > 16 * MIB || isotape_core::is_looking_after_kept_pages() {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    fn small_programs_wake_no_thread() {
        for _ in 0..3 {
            let programs: Vec<_> = (0..8).map(|_| Actor::start(128 * MIB, "return 1")).collect();
            for program in programs {
                assert_eq!(program.end(), ended("1"));
                program.gone();
            }
        }
        assert!(!isotape_core::is_looking_after_kept_pages());
    }

    /// V8 ends the process if an isolate finds no room. Here programs have almost all that is there for them, and V8 keeps
    /// pages in most of the rest. That a look is left out when there is no room, a test in `heap.rs` shows.
    fn a_look_at_a_full_range_harms_nobody() {
        isotape_core::look_after_kept_pages_every(Duration::MAX);
        let before = Actor::start(400 * MIB, "const all = []; for (let i = 0; i < 44_000; i++) all.push(new Array(1000).fill(1.5)); return all.length");
        assert_eq!(before.end(), ended("44000"));
        before.gone();
        // Large objects, for which V8 has no use for these pages. Almost all of the share.
        let grows = "const all = [];
            while (all.length < 4600) { for (let i = 0; i < 20; i++) all.push(new Array(16_800).fill(1.5)); await host.go(); }
            return all.length";
        let mut programs: Vec<_> = (0..3).map(|_| Actor::start(THIRD, grows)).collect();
        let mut most = 0;
        while !programs.is_empty() {
            programs.retain(|program| match program.waits() {
                Ok(call) => {
                    program.go(call);
                    true
                }
                Err(end) => {
                    assert_eq!(end, ended("4600"));
                    false
                }
            });
            most = most.max(isotape_core::heap_range().1);
            isotape_core::look_after_kept_pages();
        }
        assert!(most > 3700 * MIB, "{} MiB", most / MIB);
    }

    /// What we count is what the system has open.
    fn the_count_is_right() {
        // V8 makes the piece of an array longer in place if it can.
        let growing = "const all = Array.from({ length: 20 }, () => []);
            for (const some of all) for (let i = 0; i < 1e6; i++) some.push(i + 0.5);";
        let programs: Vec<_> = [IN_PIECES, IN_PAGES, growing]
            .iter()
            .map(|code| Actor::start(1000 * MIB, &format!("{code} await host.go(); return 1")))
            .collect();
        let calls: Vec<_> = programs.iter().map(|program| program.waits().unwrap()).collect();
        check_the_count(1800 * MIB);
        for (program, call) in programs.into_iter().zip(calls) {
            program.go(call);
            assert_eq!(program.end(), ended("1"));
            program.gone();
        }
        check_the_count(0);
    }
}

/// `least`: that much has to be open.
fn check_the_count(least: usize) {
    let look = || (open_steps().len() * STEP, isotape_core::heap_range().1);
    let is_right = |(open, counted): (usize, usize)| open >= least && counted.abs_diff(open) <= MIB;
    // V8 closes pieces on other threads too, and they are counted a moment before.
    let seen = std::iter::repeat_with(look).take(100);
    let mut wrong = seen.take_while(|seen| !is_right(*seen)).collect::<Vec<_>>();
    assert!(wrong.len() < 100, "open, counted: {:?}", wrong.pop());
}

const STEP: usize = 256 << 10;

/// The steps of the range that the system has open.
fn open_steps() -> BTreeSet<usize> {
    let (start, _) = isotape_core::heap_range();
    let mut steps = BTreeSet::new();
    for open in readable() {
        if open.start >= start && open.start < start + (4 << 30) {
            // A piece starts with a step. V8 can leave the end of one readable that it has given back.
            steps.extend((open.start - start).div_ceil(STEP)..(open.end - start).div_ceil(STEP));
        }
    }
    steps
}

/// The largest piece that is free in one, in bytes.
fn largest_hole() -> usize {
    let mut free_from = 0;
    let mut largest = 0;
    for step in open_steps().into_iter().chain([(4 << 30) / STEP]) {
        largest = largest.max(step.saturating_sub(free_from));
        free_from = step + 1;
    }
    largest * STEP
}

/// The addresses of this process that may be read.
#[cfg(target_os = "linux")]
fn readable() -> Vec<Range<usize>> {
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
    let address = |hex| usize::from_str_radix(hex, 16).unwrap();
    maps.lines()
        .filter_map(|line| {
            let (addresses, rest) = line.split_once(' ').unwrap();
            let (from, to) = addresses.split_once('-').unwrap();
            rest.starts_with('r').then(|| address(from)..address(to))
        })
        .collect()
}

/// The addresses of this process that may be read.
#[cfg(target_os = "macos")]
fn readable() -> Vec<Range<usize>> {
    use mach2::vm_region::{VM_REGION_BASIC_INFO_64, vm_region_basic_info_64};
    let mut all = Vec::new();
    let (mut from, mut len) = (0, 0);
    loop {
        let mut info = vm_region_basic_info_64::default();
        let mut count = vm_region_basic_info_64::count();
        let mut object = 0;
        // SAFETY: all of these are ours, and `count` is the size of `info`, as this kind of question asks for.
        let code = unsafe {
            mach2::vm::mach_vm_region(
                mach2::traps::mach_task_self(),
                &raw mut from,
                &raw mut len,
                VM_REGION_BASIC_INFO_64,
                (&raw mut info).cast(),
                &raw mut count,
                &raw mut object,
            )
        };
        if code != mach2::kern_return::KERN_SUCCESS {
            // There is none behind the last one.
            assert_eq!(code, mach2::kern_return::KERN_INVALID_ADDRESS);
            return all;
        }
        if info.protection & mach2::vm_prot::VM_PROT_READ != 0 {
            all.push(from as usize..(from + len) as usize);
        }
        from += len;
    }
}
