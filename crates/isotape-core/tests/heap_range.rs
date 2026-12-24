//! All heaps of a process share 4 GiB of addresses. V8 ends the process when it finds no room there at
//! a bad moment, so each test here runs in a process of its own, one after another: they take gigabytes.
#![cfg(feature = "ptrcomp")]

mod common;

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

    /// The same, however often it calls before. A thread that does not come back is known to be lost only a while
    /// after the end is said, so this waits for one or the other.
    fn end_for_good(self) -> End {
        let mut end = std::iter::repeat_with(|| self.waits())
            .find_map(Result::err)
            .unwrap();
        drop(self.run);
        while end.lost.is_none()
            && let Ok(said) = self.says.recv()
        {
            if let Said::Leaving(why) = said {
                end.lost = Some(why);
            }
        }
        end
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

    /// The same for one that waits for the test.
    fn stop(self) {
        self.run.cancel();
        self.gone();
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

/// The end of a program with a heap of 64 MiB, in which V8 comes to its own limit before `body` begins. To make the
/// table of this object larger it needs the old one and one of twice the size, and that is granted. Then all of it
/// is garbage.
fn after_the_limit(body: &str) -> End {
    let code = format!(
        "const fill = (n) => Array.from({{ length: n }}, () => new Array(1000).fill(1.5));
        let table = {{}};
        for (let i = 0; i < 1_600_000; i++) table[i * 1_000_003 % 4_294_967_291] = i;
        table = null;
        {body}"
    );
    Actor::start(64 * MIB, &code).end()
}

/// What a program with the usual limits is guaranteed of the range for machine code: see docs/api.md, Placement.
const GUARANTEED: usize = if cfg!(target_arch = "aarch64") {
    11 * MIB
} else {
    22 * MIB
};

/// `make(i)` is an expression with nearly 200 KiB of machine code, `use(it)` keeps V8 from dropping that.
const EXPRESSIONS: &str = "const word = n => {
        let w = '';
        for (let k = 0; k < 6; k++) { w += String.fromCharCode(97 + n % 26); n = (n * 31 + 17) >>> 0 }
        return w;
    };
    const use = it => { if (it.test('zzzz qqqq xxxx')) throw new Error('found') };
    const make = i => {
        const words = Array.from({ length: 2000 }, (_, j) => word((i * 7919 + j * 104729 + 12345) >>> 0));
        const it = new RegExp(words.join('|'));
        use(it); use(it);
        return it;
    };
    let all = [];";

/// Of `tenant`, with the usual limit for the heap.
fn with_code(tenant: u32, body: &str) -> Actor {
    with_code_and_heap(tenant, 128, body)
}

fn with_code_and_heap(tenant: u32, heap_mib: usize, body: &str) -> Actor {
    Actor::of(program(heap_mib * MIB, &format!("{EXPRESSIONS} {body}")).tenant(tenant))
}

/// A step of the range. Each expression takes one.
const STEP: usize = 256 << 10;

/// Takes `steps` of the range and goes on using them.
fn hold(steps: usize) -> String {
    format!(
        "for (let i = 0; i < {steps}; i++) {{ all.push(make(i)); if (i % 20 === 0) all.forEach(use) }}"
    )
}

/// Takes about 100 MiB of the range.
fn fill() -> String {
    format!("{}; return 'whole'", hold(400))
}

/// So many expressions are nearly all that a program with the usual limits is guaranteed. V8 has pages for small
/// functions too.
const WITHIN: usize = GUARANTEED / STEP - 6;

/// V8 cannot stop a program that is here.
const ENDLESS: &str = "[].indexOf.call({ length: 2 ** 53 - 1 }, 1)";

/// Takes up to `most` of the range, a piece at a time, while nobody else takes any. Then it waits for the test.
fn takes(actor: &Actor, most: usize) -> u32 {
    let before = isotape_core::javascript_code();
    loop {
        let call = actor.waits().unwrap();
        // One piece can take two steps.
        if isotape_core::javascript_code() - before + MIB > most {
            return call;
        }
        actor.go(call);
    }
}

/// Runs eight programs of tenant 1 that fill the range together. Returns how many were stopped for that; the others
/// have come to their own end.
fn fill_the_range_for_code() -> usize {
    let fillers = (0..8).map(|_| with_code(1, &fill())).collect();
    end_filling(fillers)
}

/// The same for programs that have begun.
fn end_filling(fillers: Vec<Actor>) -> usize {
    let ends: Vec<_> = fillers.into_iter().map(Actor::end_for_good).collect();
    for end in &ends {
        assert!(
            *end == ended("\"whole\"") || *end == ended("process-memory"),
            "{ends:?}"
        );
    }
    ends.iter()
        .filter(|end| end.outcome == "process-memory")
        .count()
}

/// A program that has more than each of the others, but has dropped it, does `then` while they fill the range.
#[track_caller]
fn assert_dropped_code_is_collected(then: &str) {
    let fill = fill().replace("return 'whole'", "all = []");
    let dropped = with_code(
        1,
        &format!("{fill}; await host.go(); {then}; return 'whole'"),
    );
    let call = dropped.waits().unwrap();
    let before = isotape_core::javascript_code();
    assert!(before > 3 * GUARANTEED, "{before}");
    dropped.go(call);
    assert!(fill_the_range_for_code() > 0);
    let end = match dropped.waits() {
        Ok(call) => {
            dropped.go(call);
            dropped.end_for_good()
        }
        Err(end) => end,
    };
    assert_eq!(end, ended("\"whole\""));
}

/// Expressions with 250 MiB of machine code and hardly anything on the heap. Few new objects are made, so V8 collects
/// no garbage for them. V8 comes to its own limit before.
const CODE: &str = "let table = {};
    for (let i = 0; i < 1_600_000; i++) table[i * 1_000_003 % 4_294_967_291] = i;
    table = null;
    const word = n => {
        let word = '';
        for (let k = 0; k < 6; k++) {
            word += String.fromCharCode(97 + n % 26);
            n = (n * 31 + 17) >>> 0;
        }
        return word;
    };
    const expressions = [];
    for (let i = 0; i < 20; i++) {
        const text = Array.from({ length: 5000 }, (_, j) => word((i * 7919 + j * 104729 + 12345) >>> 0)).join('|');
        for (let flags = 0; flags < 32; flags++) {
            const expression = new RegExp(text, [...'dgmsy'].filter((_, k) => flags >> k & 1).join(''));
            for (let k = 0; k < 3; k++) {
                expression.lastIndex = 0;
                expression.test('zzzz qqqq xxxx');
            }
            expressions.push(expression);
        }
    }
    return expressions.length";

scenes! {
    /// If the range for machine code is full, V8 loses the next program that needs any, and the process with it.
    fn programs_that_fill_the_range_for_code_cost_no_thread() {
        let neighbour = with_code(2, "for (;;) { await host.go(); all.push(make(all.length)); all.forEach(use) }");
        let call = takes(&neighbour, GUARANTEED);
        let reserved = isotape_core::javascript_code_reserved();
        assert_eq!(reserved, if cfg!(target_arch = "aarch64") { 256 } else { 512 } * MIB);
        let stopped = fill_the_range_for_code();
        assert!((1..8).contains(&stopped), "{stopped}");
        // The neighbour is as it was.
        neighbour.go(call);
        neighbour.waits().unwrap();
        neighbour.stop();
        assert_eq!(isotape_core::javascript_code(), 0);
    }

    /// Also if it is of the same tenant, and had more before.
    fn a_program_within_its_part_of_the_range_for_code_goes_on() {
        let small = with_code(1, &format!("for (let i = 0; i < 150; i++) make(i);
            await host.go();
            {};
            for (;;) {{ await host.go(); all.forEach(use) }}", hold(WITHIN)));
        let call = small.waits().unwrap();
        // V8 has not collected the 150.
        assert!(isotape_core::javascript_code() > GUARANTEED);
        small.go(call);
        let call = small.waits().unwrap();
        assert!(fill_the_range_for_code() > 0);
        small.go(call);
        small.waits().unwrap();
        small.stop();
    }

    /// V8 does not collect the code that a program has dropped because the range is short. It does when asked.
    fn whoever_has_dropped_its_code_is_asked_to_collect_it_and_goes_on() {
        assert_dropped_code_is_collected("let sum = 0; for (let i = 0; i < 3e9; i++) sum += i % 7");
    }

    /// The same for one that waits for the host meanwhile.
    fn whoever_waits_is_asked_too() {
        assert_dropped_code_is_collected("await host.go()");
    }

    /// The tenant that fills the range pays for it, and not a neighbour whose program has more than each of its own.
    fn an_honest_program_beyond_its_part_goes_on_beside_a_tenant_that_fills_the_range() {
        let honest = with_code(2, "for (;;) { await host.go(); all.push(make(all.length)); all.forEach(use) }");
        let call = takes(&honest, 3 * GUARANTEED);
        assert!(isotape_core::javascript_code() > 2 * GUARANTEED);
        assert!(fill_the_range_for_code() > 0);
        honest.go(call);
        honest.waits().unwrap();
        honest.stop();
    }

    /// V8 cannot stop this one. Its code stays until the process ends, so others have to go instead.
    fn a_program_that_does_not_stop_is_not_taken_for_gone() {
        // Nothing begins any more in a process that has lost a thread.
        let fill = format!("await host.go(); {}", fill());
        let later: Vec<_> = (0..8).map(|_| with_code(1, &fill)).collect();
        let calls: Vec<_> = later.iter().map(|filler| filler.waits().unwrap()).collect();
        let stuck = with_code(1, &format!("{}; await host.go(); {ENDLESS}", hold(400)));
        let call = stuck.waits().unwrap();
        stuck.go(call);
        assert!(fill_the_range_for_code() > 0);
        assert_eq!(stuck.end_for_good(), End { outcome: "process-memory".to_owned(), lost: Some(Lost::DidNotStop) });
        // The same when nobody watches it any more.
        for (filler, call) in later.iter().zip(calls) {
            filler.go(call);
        }
        assert!(end_filling(later) > 0);
    }

    /// The gap: next to all that such a program keeps, the parts of the others do not fit. V8 cannot do without the code of
    /// an expression, so whoever comes too late is lost, and the process with it.
    fn without_room_for_code_a_program_is_lost() {
        let body = format!("await host.go(); {}; return 'whole'", hold(WITHIN));
        let small: Vec<_> = (0..8).map(|_| with_code(1, &body)).collect();
        let calls: Vec<_> = small.iter().map(|it| it.waits().unwrap()).collect();
        let reserved = if cfg!(target_arch = "aarch64") { 256 } else { 512 } * MIB;
        let steps = (reserved * 27 / 32) / STEP;
        let stuck = with_code_and_heap(1, 1024, &format!("{}; await host.go(); {ENDLESS}", hold(steps)));
        let call = stuck.waits().unwrap();
        stuck.go(call);
        for (program, call) in small.iter().zip(calls) {
            program.go(call);
        }
        let ends: Vec<_> = small.into_iter().map(Actor::end_for_good).collect();
        let lost = End { outcome: "memory".to_owned(), lost: Some(Lost::OutOfMemory) };
        assert!(ends.iter().all(|end| *end == ended("\"whole\"") || *end == lost), "{ends:?}");
        assert!(ends.contains(&lost), "{ends:?}");
        assert_eq!(stuck.end_for_good(), End { outcome: "process-memory".to_owned(), lost: Some(Lost::DidNotStop) });
    }

    /// Its own limit is far beyond the range.
    fn one_program_with_the_largest_heap_cannot_fill_the_range_for_code() {
        let program = with_code_and_heap(1, 2048, &format!("{}; return 'whole'", hold(2400)));
        assert_eq!(program.end_for_good(), ended("process-memory"));
        assert_eq!(Actor::start(16 * MIB, "return 1").end(), ended("1"));
    }

    /// Two of them could.
    fn few_programs_with_large_heaps_cannot_fill_the_range_for_code() {
        let body = format!("{}; return 'whole'", hold(700));
        let programs: Vec<_> = (0..4).map(|i| with_code_and_heap(i % 2, 512, &body)).collect();
        let stopped = end_filling(programs);
        assert!((1..4).contains(&stopped), "{stopped}");
    }

    /// The smallest ones there are, and so many of them that they have a good part of the range together.
    fn many_small_programs_within_their_parts_go_on() {
        let body = format!("{}; for (;;) {{ await host.go(); all.forEach(use) }}", hold(10));
        let small: Vec<_> = (0..36).map(|i| with_code_and_heap(i % 3, 8, &body)).collect();
        let calls: Vec<_> = small.iter().map(|it| it.waits().unwrap()).collect();
        assert!(isotape_core::javascript_code() > 36 * 10 * STEP);
        assert!(fill_the_range_for_code() > 0);
        for (program, call) in small.into_iter().zip(calls) {
            program.go(call);
            program.waits().unwrap();
            program.stop();
        }
    }

    /// V8 keeps the pages of programs that have ended for up to 16 s. They are nobody's.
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

    /// These expressions have 140 MiB of machine code and 20 MiB on the heap. They are used again and again, or V8
    /// would drop the code of those that are not when it collects all garbage.
    fn machine_code_counts_when_v8_has_no_limit() {
        let end = after_the_limit("const word = n => {
                let word = '';
                for (let k = 0; k < 6; k++) {
                    word += String.fromCharCode(97 + n % 26);
                    n = (n * 31 + 17) >>> 0;
                }
                return word;
            };
            const expressions = [];
            for (let i = 0; i < 800; i++) {
                const words = Array.from({ length: 2000 }, (_, j) => word((i * 7919 + j * 104729 + 12345) >>> 0));
                const expression = new RegExp(words.join('|'));
                expression.test('zzzz qqqq xxxx');
                expression.test('zzzz qqqq xxxy');
                expressions.push(expression);
                if (i % 20 === 0) for (const it of expressions) it.test('zzzz qqqq xxxx');
            }
            return 1");
        assert_eq!(end, ended("memory"));
        assert_eq!(Actor::start(16 * MIB, "return 1").end(), ended("1"));
    }

    /// All programs share 512 MiB for it, or 256 on arm64. V8 looks at it only when it comes to its limit or collects
    /// garbage, so it has to have a limit again. With one, each of these has 112 MiB at most, and all of them fit.
    fn machine_code_of_several_programs_costs_no_thread() {
        let count = if cfg!(target_arch = "aarch64") { 2 } else { 4 };
        let programs: Vec<_> = (0..count).map(|_| Actor::start(64 * MIB, CODE)).collect();
        for program in programs {
            let end = program.end_for_good();
            // Or the range is nearly full before: on arm64 it has half as much room.
            assert!(end == ended("memory") || end == ended("process-memory"), "{end:?}");
        }
        assert_eq!(Actor::start(16 * MIB, "return 1").end(), ended("1"));
    }

    /// V8 makes these pairs without a look at the order to stop. They are new objects first, in pages it has. It opens
    /// the pages they move to while it collects garbage, and that cannot be refused.
    fn what_moves_to_new_pages_after_the_stop_is_bounded() {
        let code = "return Object.entries(new Array(1e7).fill(0)).length";
        let end = Actor::start(64 * MIB, code).end_for_good();
        assert_eq!((&*end.outcome, end.lost.is_some()), ("memory", true));
        // A lost thread closes nothing.
        let open = isotape_core::heap_range().1;
        assert!(open < (64 + 48 + 24 + 8) * MIB, "{} MiB", open / MIB);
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

    /// 91 MiB in 182 MiB of addresses. The program waits until the range has room for what its state wastes, on
    /// top of its share. One that was cancelled does not keep it waiting.
    fn what_a_state_wastes_is_there_before_the_program_begins() {
        let state = "globalThis.all = [];
            for (let i = 0; i < 700; i++) all.push(new Array(16_800).fill(1.5));";
        let state = state_of(state);
        let start = || Actor::of(program(120 * MIB, "return all.length").snapshot(&state));
        assert_eq!(start().end(), ended("700"));
        // With these two no address is left beyond the shares.
        let others = [2048, 1272].map(|heap| {
            Actor::start(heap * MIB, "await host.go(); await host.go(); return 1")
        });
        let calls = others.each_ref().map(|other| other.waits().unwrap());
        let cancelled = start();
        cancelled.run.cancel();
        assert_eq!(cancelled.end(), ended("Cancelled"));
        let waits = start();
        for (other, call) in others.iter().zip(calls) {
            other.go(call);
        }
        let calls = others.each_ref().map(|other| other.waits().unwrap());
        assert!(!waits.has_said_something());
        for (other, call) in others.iter().zip(calls) {
            other.go(call);
            assert_eq!(other.end(), ended("1"));
        }
        assert_eq!(waits.end(), ended("700"));
    }

    /// 500 MiB in 1000 MiB of addresses, twice, beside a program with 1800 MiB. The limits fit, and the addresses
    /// do not.
    fn states_that_waste_addresses_load_one_after_another() {
        let state = "globalThis.all = [];
            for (let i = 0; i < 3890; i++) all.push(new Array(16_800).fill(1.5));";
        let state = state_of(state);
        let neighbour = Actor::start(1900 * MIB, &format!("{IN_PIECES} {} await host.go(); return all.length",
            "for (let i = 0; i < 115; i++) all.push(new Array(1 << 20).fill(1.5));"));
        let call = neighbour.waits().unwrap();
        let runs = [(); 2].map(|()| Actor::of(program(620 * MIB, "return all.length").snapshot(&state)));
        for run in &runs {
            assert_eq!(run.end(), ended("3890"));
        }
        neighbour.go(call);
        assert_eq!(neighbour.end(), ended("225"));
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
        // Enough of it is gone now.
        while isotape_core::heap_sums().1 > 384 * MIB {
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
        // At first 3240 MiB, then 405 of the 856 left. So 480 in one piece are nowhere.
        let holes = "const pins = []; let all = [];
            const fill = (count, size) => {
                for (let i = 0; i < count; i++) {
                    all.push(new Array(size).fill(1.5));
                    pins.push(new Array(16_800).fill(1.5));
                }
            };
            fill(720, 1 << 17); await host.go();
            all = []; fill(30, 1 << 19); await host.go();
            return pins.length";
        let neighbour = Actor::start(16 * MIB, "await host.go(); return 'still here'");
        let call = neighbour.waits().unwrap();
        let programs: Vec<_> = (0..3).map(|_| Actor::start(920 * MIB, holes)).collect();
        let calls: Vec<_> = programs.iter().map(|program| program.waits().unwrap()).collect();
        for (program, call) in programs.iter().zip(calls) {
            program.go(call);
        }
        let calls: Vec<_> = programs.iter().map(|program| program.waits().unwrap()).collect();
        let run = Actor::of(program(560 * MIB, "return text.length").snapshot(&state)).end();
        // Nothing of the program ran.
        let lost = Some(Lost::OutOfMemory);
        assert_eq!(run, End { outcome: "InputTooLarge".to_owned(), lost });
        for (program, call) in programs.iter().zip(calls) {
            program.go(call);
            assert_eq!(program.end(), ended("750"));
        }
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

    /// An ordinary mistake in a program: it ends that program and leaves the process to the next one. V8 needs the
    /// old table and one of twice the size at the same time, which is far more than the limit. V8 may collect all
    /// garbage twice after the stop, and a thread that takes too long for that is lost. So the heaps here are small,
    /// and the object has numbers: V8 is slower with keys that are texts.
    fn what_grows_without_end_costs_no_thread() {
        for code in [
            "const all = {}; for (let i = 0;; i++) all[i * 1_000_003 % 4_294_967_291] = i",
            "const all = new Map(); for (let i = 0;; i++) all.set(i, i)",
            "const all = []; for (;;) all.push([])",
            "const all = []; for (let i = 0;; i++) all.push(i)",
            // Calls beyond the 64 in flight wait on the heap.
            "for (;;) host.go(1)",
        ] {
            let end = Actor::start(128 * MIB, code).end_for_good();
            assert_eq!(end, ended("memory"), "{code}");
            assert_eq!(Actor::start(16 * MIB, "return 1").end(), ended("1"));
        }
    }

    /// What is garbage does not count.
    fn the_limit_is_the_one_that_was_set() {
        let run = |body: &str| {
            let fill = "const fill = (n) => Array.from({ length: n }, () => new Array(1000).fill(1.5));";
            Actor::start(64 * MIB, &format!("{fill} {body}; return 1")).end()
        };
        let keep = |arrays| run(&format!("const all = fill({arrays}); for (let i = 0; i < 100; i++) fill(100); all.at(0)"));
        // The limit leaves 56 MiB for what survives. A page of 256 KiB has 31 of these arrays, so this is 52 and 65.
        assert_eq!(keep(6500), ended("1"));
        assert_eq!(keep(8100), ended("memory"));
        // 47 MiB that stay and 2 that change. Until V8 collects all garbage, more than 56 survive.
        let garbage = "const all = fill(5800); let some; for (let i = 0; i < 300; i++) some = fill(300); all.at(0)";
        assert_eq!(run(garbage), ended("1"));
    }

    /// It is kept here from then on. What is left after a collection of all garbage counts, and nothing else does.
    fn the_limit_stays_when_v8_has_none() {
        let keeps = |arrays| {
            after_the_limit(&format!("const all = fill({arrays});
                let some; for (let i = 0; i < 60; i++) some = fill(1000);
                return all.length"))
        };
        // 36 MiB that stay and 8 that change: V8 opens more than 64 before it collects all garbage.
        assert_eq!(keeps(4500), ended("4500"));
        // 75 MiB.
        assert_eq!(keeps(9300), ended("memory"));
    }

    /// 55 MiB of small objects, of which one in eight stays. Then the program holds under 10 MiB, most of its pages are
    /// nearly empty, and V8's first collection of all garbage does not close enough of them. So one collection is not enough
    /// to stop a program. V8 ends this one from 57 MiB on.
    fn a_program_with_nearly_empty_pages_is_not_ended() {
        let count = 55 * MIB / 128;
        let code = format!("const all = [];
            for (let i = 0; i < {count}; i++) all.push(new Array(12).fill(1.5));
            for (let i = 0; i < {count}; i++) if (i % 8) all[i] = null;
            let some;
            for (let i = 0; i < 20; i++) some = Array.from({{ length: 20_000 }}, () => new Array(12).fill(1.5));
            return all.length + some.length");
        let end = Actor::start(64 * MIB, &code).end();
        assert_eq!(end, ended(&(count + 20_000).to_string()));
    }

    /// `JSON.parse` does not stop when told. The 25 million arrays here would take more than 1 GiB.
    fn what_does_not_stop_does_not_go_on_growing() {
        let neighbour = Actor::start(64 * MIB, "await host.go(); return 'still here'");
        let call = neighbour.waits().unwrap();
        let code = "JSON.parse('[' + '[],'.repeat(25_000_000) + '[]]')";
        let end = Actor::start(128 * MIB, code).end_for_good();
        // It depends on the machine what is over first: its pages, or its time to stop.
        assert_eq!((&*end.outcome, end.lost.is_some()), ("memory", true));
        assert!(isotape_core::heap_range().1 < 500 * MIB);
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
#[cfg(target_os = "linux")]
fn check_the_count(least: usize) {
    let look = || {
        let (start, counted) = isotape_core::heap_range();
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        let mut steps = std::collections::HashSet::new();
        for line in maps.lines() {
            let (addresses, rest) = line.split_once(' ').unwrap();
            let (from, to) = addresses.split_once('-').unwrap();
            let address = |hex| usize::from_str_radix(hex, 16).unwrap();
            let (from, to) = (address(from), address(to));
            if rest.starts_with("r") && from >= start && from < start + (1 << 32) {
                // A piece starts with a step. V8 can leave the end of one readable that it has given back.
                steps.extend(from.div_ceil(1 << 18)..to.div_ceil(1 << 18));
            }
        }
        (steps.len() << 18, counted)
    };
    let is_right = |(open, counted): (usize, usize)| open >= least && counted.abs_diff(open) <= MIB;
    // V8 closes pieces on other threads too, and they are counted a moment before.
    let seen = std::iter::repeat_with(look).take(100);
    let mut wrong = seen.take_while(|seen| !is_right(*seen)).collect::<Vec<_>>();
    assert!(wrong.len() < 100, "open, counted: {:?}", wrong.pop());
}

#[cfg(not(target_os = "linux"))]
fn check_the_count(least: usize) {
    assert!(isotape_core::heap_range().1 >= least);
}

/// TEMPORARY: figures from macOS, for the PR. Goes before the review.
#[cfg(target_os = "macos")]
#[test]
fn zz_probe() {
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

    const CHILD: &str = "ISOTAPE_PROBE";
    if std::env::var_os(CHILD).is_none() {
        for _ in 0..3 {
            let ended = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "zz_probe", "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            // Not through `print`, which the harness keeps to itself.
            let _ = std::io::stderr().write_all(&ended.stdout);
        }
        return;
    }
    fn footprint() -> u64 {
        let mut about = std::mem::MaybeUninit::<libc::rusage_info_v0>::zeroed();
        // SAFETY: the system fills in what this version of the structure has, about this process.
        unsafe {
            libc::proc_pid_rusage(
                std::process::id() as i32,
                libc::RUSAGE_INFO_V0,
                about.as_mut_ptr().cast(),
            );
            about.assume_init().ri_phys_footprint >> 20
        }
    }
    let mib = || isotape_core::javascript_code() / MIB;
    let one = with_code(
        1,
        &format!("{}; await host.go(); all = []; await host.go()", hold(400)),
    );
    println!("PROBE start: {} footprint", footprint());
    let call = one.waits().unwrap();
    println!(
        "PROBE one has code: {} counted, {} footprint",
        mib(),
        footprint()
    );
    one.go(call);
    one.waits().unwrap();
    one.stop();
    println!(
        "PROBE one is gone: {} counted, {} footprint",
        mib(),
        footprint()
    );

    static PEAK: AtomicUsize = AtomicUsize::new(0);
    static DONE: AtomicBool = AtomicBool::new(false);
    let watch = std::thread::spawn(|| {
        while !DONE.load(Relaxed) {
            PEAK.fetch_max(isotape_core::javascript_code(), Relaxed);
            std::thread::yield_now();
        }
    });
    let fillers: Vec<_> = (0..8).map(|_| with_code(1, &fill())).collect();
    let ends: Vec<_> = fillers.into_iter().map(Actor::end_for_good).collect();
    DONE.store(true, Relaxed);
    watch.join().unwrap();
    println!(
        "PROBE race: peak {} KiB of {} MiB, {} stopped, {} lost, {} cores",
        PEAK.load(Relaxed) >> 10,
        isotape_core::javascript_code_reserved() / MIB,
        ends.iter()
            .filter(|end| end.outcome == "process-memory")
            .count(),
        ends.iter().filter(|end| end.lost.is_some()).count(),
        std::thread::available_parallelism().unwrap()
    );
}
