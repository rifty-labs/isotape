//! All heaps of a process share 4 GiB of addresses. V8 ends the process when it finds no room there at
//! a bad moment, so each test here runs in a process of its own, one after another: they take gigabytes.
#![cfg(feature = "ptrcomp")]

mod common;

use std::collections::BTreeSet;
use std::ops::Range;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;

use common::{Ended, Outcome, show, string};
use isotape_core::{Answer, Error, Limits, Lost, Outlet, Program, Run, Setup, Snapshot};
use isotape_protocol::{KeepReady, Violation};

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
        let end = std::iter::repeat_with(|| self.waits())
            .find_map(Result::err)
            .unwrap();
        self.for_good(end)
    }

    /// The same if it has said its `end`.
    fn for_good(self, mut end: End) -> End {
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

    /// The isolate is gone too. A program that did not stop at once can still lose its thread after its end was said, and
    /// that thread never comes back.
    fn gone(self) {
        drop(self.run);
        while let Ok(said) = self.says.recv() {
            if let Said::Leaving(why) = said {
                panic!("its thread is lost after its end: {why:?}");
            }
        }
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

/// Three programs are stopped inside `JSON.parse`, which goes on. What it makes there moves to new pages while V8
/// collects garbage, and V8 takes no limit below what is on the heap and a quarter more. Their neighbour stays within
/// its share and opens pages all the time, until the thread of each of the three is lost or done, and long after that.
fn beside_large_programs_that_do_not_stop(with: fn(Program) -> Program) {
    let fill = |mib: usize| {
        format!(
            "for (let i = 0; i < {mib} * 32; i++) {{
                const some = new Array(1000);
                for (let j = 0; j < 4; j++) some[j] = new Array(990).fill(1.5);
                all.push(some);
            }}"
        )
    };
    let neighbour = Actor::start(
        100 * MIB,
        &format!(
            "const all = []; {} for (let round = 0; await host.go(); round++) {{
                for (let i = 0; i < 500; i++) {{
                    const some = new Array(1000);
                    for (let j = 0; j < 4; j++) some[j] = new Array(990).fill(1.5);
                    all[(round * 500 + i) % all.length] = some;
                }}
            }}",
            fill(70),
        ),
    );
    let mut call = neighbour.waits().unwrap();
    let hostile = format!(
        "const text = '[' + '[],'.repeat(25_000_000) + '[]]'; text.indexOf('z');
        const all = []; {} return JSON.parse(text).length + all.length",
        fill(960)
    );
    let mut hostile: Vec<_> = (0..3)
        .map(|_| {
            let Actor { run, says } = Actor::of(with(program(1090 * MIB, &hostile)));
            (Some(run), says)
        })
        .collect();
    // A thread that is said to be lost may still be at work. What it takes then shows only later.
    let mut rounds_after = 0;
    while rounds_after < 400 {
        neighbour.go(call);
        call = neighbour.waits().unwrap();
        hostile.retain_mut(|(run, says)| {
            loop {
                match says.try_recv() {
                    // Its end is said first, and its thread may go on.
                    Ok(Said::Ended(_)) => *run = None,
                    Ok(Said::Call(_)) => panic!("it waits for the test"),
                    Ok(Said::Leaving(_)) | Err(mpsc::TryRecvError::Disconnected) => return false,
                    Err(mpsc::TryRecvError::Empty) => return true,
                }
            }
        });
        if hostile.is_empty() {
            rounds_after += 1;
        }
    }
}

/// V8 comes to its limit of `mib` for a table that is still granted, so the program goes on, and V8 takes no limit then
/// below what is on the heap and a quarter more. After `then` one call of V8's own code makes `texts` texts of 4 KB and
/// goes on to there, and no interrupt comes in it.
fn long_call(mib: usize, texts: usize, then: &str) -> String {
    // Each has 35 KiB.
    let kept = (mib - 73) * 10_000 / 349;
    format!(
        "const table = {{}};
        let i = 0;
        for (; i < 1_300_000; i++) table[i * 1_000_003 % 4_294_967_291] = i;
        const text = 'a'.repeat(4000); text.indexOf('b');
        const all = new Array({texts}).fill(text);
        const kept = [];
        for (let k = 0; k < {kept}; k++) {{
            const some = new Array(1000);
            for (let j = 0; j < 4; j++) some[j] = new Array(990).fill(1.5);
            kept.push(some);
        }}
        for (; i < 1_600_000; i++) table[i * 1_000_003 % 4_294_967_291] = i;
        {then};
        await host.go();
        return [all.map(Function.prototype.call, String.prototype.toUpperCase), kept, table].length"
    )
}

/// 54 of the 56 MiB that a program with a `heapMiB` of 8 can have, and next to nothing on the heap: the end of an array
/// that was cut short stays open.
const FILLS_ITS_SHARE: &str = "await host.go(); const all = [];
    for (let i = 0; i < 215; i++) {
        all.push(new Array(16_800).fill(1.5));
        all[i].length = 1;
    }
    await host.go(); return all.length";

/// The threads of these programs are lost, and keep what they have.
fn lose_in_a_long_call<const N: usize>(mib: [usize; N]) {
    let programs = mib.map(|mib| Actor::start(mib * MIB, &long_call(mib, 1_000_000, "")));
    let calls = programs.each_ref().map(|it| it.waits().unwrap());
    for (program, call) in programs.iter().zip(calls) {
        program.go(call);
    }
    for program in programs {
        assert_eq!(program.end_for_good().outcome, "memory");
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

/// Each of the arrays has 256 KiB of addresses and one page of the system of the limit: 4 KiB, or 16 on a Mac.
const CUT_SHORT: &str = "const all = [];
    const cutShort = count => {
        for (let i = 0; i < count; i++) {
            const array = new Array(16_800).fill(1.5);
            array.length = 1;
            all.push(array);
        }
    };";

/// 2.6 GiB that belong to nobody.
fn fill_with_pages_of_ended_programs() {
    end_large_programs();
    assert!(isotape_core::heap_range().1 > 2000 * MIB);
}

/// They leave their pages. With [`with_v8s_timer`] V8 may have closed some already, if this took long.
fn end_large_programs() {
    end_programs_with("118", THIRD);
}

/// Three, with so many lists of [`IN_PAGES`] in each.
fn end_programs_with(lists: &str, heap_bytes: usize) {
    let code = IN_PAGES.replace("118", lists);
    let programs: Vec<_> = (0..3)
        .map(|_| {
            Actor::start(
                heap_bytes,
                &format!("{code} await host.go(); return all.length"),
            )
        })
        .collect();
    // None ends before all have theirs. One that begins later would get the pages that another has left.
    let calls: Vec<_> = programs.iter().map(|it| it.waits().unwrap()).collect();
    for (program, call) in programs.iter().zip(calls) {
        program.go(call);
        assert_eq!(program.end(), ended(lists));
    }
    for program in programs {
        program.gone();
    }
}

/// After two runs from it, as always. `leave_pages`: programs of others have ended before.
fn a_large_state_is_loaded_ahead(leave_pages: fn()) {
    let state = state_of(
        "globalThis.all = Array.from({ length: 19 }, () => new Array(4 << 20).fill(null))",
    );
    leave_pages();
    assert!(isotape_core::heap_range().1 > 2500 * MIB);
    isotape_core::keep_a_spare(|_| std::process::abort());
    let run = || {
        let run = program(600 * MIB, "return all.length").snapshot(&state);
        let run = Actor::of(run.keep_ready(KeepReady::Everything));
        assert_eq!(run.end(), ended("19"));
        run.gone();
        isotape_core::has_spare()
    };
    run();
    assert!(run());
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

/// What a program with the usual limits is guaranteed of the range for machine code: see docs/memory.md, "Who gets the room for machine code?"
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

/// Takes `steps` of the range and goes on using them.
fn hold(steps: usize) -> String {
    format!(
        "for (let i = 0; i < {steps}; i++) {{ all.push(make(i)); if (i % 20 === 0) all.forEach(use) }}"
    )
}

/// Takes about 100 MiB of the range, and keeps them until the test lets it end.
fn fill() -> String {
    hold_and_wait(400)
}

/// The same with so many `steps`.
fn hold_and_wait(steps: usize) -> String {
    format!("{}; await host.go(); return 'whole'", hold(steps))
}

/// So many expressions are nearly all that a program with the usual limits is guaranteed. V8 has pages for small
/// functions too.
const WITHIN: usize = GUARANTEED / STEP - 6;

/// V8 cannot stop a program that is here. It says so to the test, which has to wait for that: before it, the program can still be stopped, and
/// all it has is free again.
const ENDLESS: &str = "[].indexOf.call({ length: 2 ** 53 - 1, get 0() { host.go() } }, 1)";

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
    let ends = end_together(fillers);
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

/// Whoever waits for the test once it has all it wants keeps that until each of the others has it too, or has ended. So these need the room at
/// the same time, however the machine runs them.
fn end_together(programs: Vec<Actor>) -> Vec<End> {
    let said: Vec<_> = programs.iter().map(Actor::waits).collect();
    let programs = programs.into_iter().zip(said);
    programs
        .map(|(program, said)| match said {
            Ok(call) => {
                program.go(call);
                program.end_for_good()
            }
            Err(end) => program.for_good(end),
        })
        .collect()
}

/// A program that has more than each of the others, but has dropped it, does `then` while they fill the range. Returns it
/// once it has collected that. The others wait for that: else the speed of the machine decides who comes first, and
/// it can have to go before it is ready.
#[track_caller]
fn collects_dropped_code(then: &str) -> Actor {
    let dropped = with_code(
        1,
        &format!(
            "{}; all = []; await host.go(); {then}; return 'whole'",
            hold(400)
        ),
    );
    let call = dropped.waits().unwrap();
    let has = isotape_core::javascript_code();
    assert!(has > 3 * GUARANTEED, "{has}");
    dropped.go(call);

    let steps =
        "for (;;) { await host.go(); for (let i = 0; i < 4; i++) all.push(make(all.length)) }";
    let mut fillers: Vec<_> = (0..8)
        .map(|_| with_code(1, steps))
        .map(|filler| (filler.waits().unwrap(), filler))
        .collect();
    let collected = isotape_core::counts().collected_when_asked;
    let mark = isotape_core::javascript_code_reserved() / 8 * 7;
    let mut most = 0;
    let has_gone = |most: usize| most > isotape_core::javascript_code() + 2 * GUARANTEED;
    for at in (0..fillers.len()).cycle() {
        most = most.max(isotape_core::javascript_code());
        if most > mark || has_gone(most) {
            break;
        }
        let (call, filler) = &mut fillers[at];
        filler.go(*call);
        *call = filler.waits().unwrap();
    }
    // If nobody asks it, it is stopped or comes to the end of its time.
    while !has_gone(most) {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(isotape_core::counts().collected_when_asked > collected);
    for (_, filler) in fillers {
        filler.stop();
    }
    dropped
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

/// So much is promised to programs that only wait. With this and the shares of a test nothing is left for anybody past its share.
fn all_others(mib: usize) -> Vec<Actor> {
    let halves = [mib / 2, mib - mib / 2];
    let others = halves.map(|share| Actor::start((share - 48) * MIB, "await host.go()"));
    others
        .iter()
        .for_each(|other| assert!(other.waits().is_ok()));
    others.into()
}

/// Makes so many arrays of so many numbers, cuts each to a few and keeps them. V8 gives back the end of each, and what follows an array does not
/// always fit there.
fn cuts(many: &str, numbers: usize, and: &str) -> String {
    format!(
        "const all = [], grows = [];
        for (let i = 0; i < {many}; i++) {{
            const it = new Array({numbers}).fill(1.5);
            it.length = 10;
            all.push(it);
            {and}
        }}
        return all.length"
    )
}

/// Programs that grow without end, each with a `heapMiB` at which its next piece is far more than what is left of its share.
const GROWS_FAR: [(&str, &str, &[usize]); 7] = [
    (
        "array",
        "const all = []; for (;;) all.push(1.5)",
        &[256, 512],
    ),
    (
        "Map",
        "const all = new Map(); for (let i = 0;; i++) all.set(i, i)",
        &[64, 128, 256],
    ),
    (
        "Set",
        "const all = new Set(); for (let i = 0;; i++) all.add(i)",
        &[128],
    ),
    (
        "object",
        "const all = {}; for (let i = 0;; i++) all['k' + i] = i",
        &[128],
    ),
    // V8 does not look for a stop between the turns of the loop, and each of the arrays grows in one of them.
    (
        "fifty arrays",
        "const all = Array.from({ length: 50 }, () => []); for (let i = 0;; i++) all[i % 50].push(i + 0.5)",
        &[256, 512],
    ),
    // V8 gives one ten million places at the most, so then the next one begins.
    (
        "table of functions",
        "for (const all = [];;) {
            const it = new WebAssembly.Table({ element: 'anyfunc', initial: 1000 });
            all.push(it);
            while (it.length <= 9_800_000) it.grow(200_000);
        }",
        &[16, 32, 128],
    ),
    (
        "table of values",
        "for (const all = [];;) {
            const it = new WebAssembly.Table({ element: 'externref', initial: 1000 });
            all.push(it);
            while (it.length <= 9_800_000) it.grow(200_000);
        }",
        &[16, 32, 128],
    ),
];

/// The program keeps arrays of so many numbers for ever, in a loop where V8 does not look for a stop.
fn grows_no_further_than_its_turn(heap: usize, numbers: usize) {
    let before = isotape_core::heap_range().1;
    let (end, most) = most_open_until_the_end_of(|| {
        Actor::of(program(heap * MIB, &format!("const all = [];
        const take = turns => {{ for (let i = 0; i < turns; i++) all.push(new Array({numbers}).fill(1.5)) }};
        for (let i = 0; i < 20; i++) {{ take(50); all.length = 0 }}
        take(1e9)")).among_strangers())
    });
    assert_eq!(end.outcome, "memory");
    let (took, share) = ((most - before) / MIB, heap + 48);
    assert!(took > share, "it had no turn: {took} MiB");
    // With what V8 opens for itself.
    assert!(took <= share + 256 + 32, "{took} MiB");
}

/// How the program ended, and the most that was open in the range meanwhile. It starts, or goes on, once somebody watches.
fn most_open_until_the_end_of(goes: impl FnOnce() -> Actor) -> (End, usize) {
    let [watches, is_over] = [(); 2].map(|()| AtomicBool::new(false));
    let most = AtomicUsize::new(0);
    let end = std::thread::scope(|threads| {
        threads.spawn(|| {
            while !is_over.load(Ordering::Relaxed) {
                most.fetch_max(isotape_core::heap_range().1, Ordering::Relaxed);
                watches.store(true, Ordering::Relaxed);
                std::thread::yield_now();
            }
        });
        while !watches.load(Ordering::Relaxed) {
            std::thread::yield_now();
        }
        let end = goes().end_for_good();
        is_over.store(true, Ordering::Relaxed);
        end
    });
    (end, most.into_inner())
}

/// Each of them alone at the end of its share, beside programs that have been promised all the rest.
fn grows_far_beside_full_shares(what: &str) {
    let (_, code, heaps) = GROWS_FAR.iter().find(|it| it.0 == what).unwrap();
    for heap in *heaps {
        let others = all_others(3584 - heap - 48);
        let end = Actor::start(heap * MIB, code).end_for_good();
        assert_eq!(end, ended("memory"), "{what} with {heap} MiB");
        others.into_iter().for_each(Actor::stop);
    }
    assert_eq!(Actor::start(16 * MIB, "return 1").end(), ended("1"));
}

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

    /// V8 needs more than 20 MiB in one piece for each of these, and hears nothing while it compiles one. All begin with
    /// the last below the mark, so they need more than there is before anybody can be told to stop. Without the wait of
    /// `code.rs` a thread is lost in one round of three. The tests there hold the wait itself: this one takes long, so it is one round.
    fn large_expressions_at_the_same_moment_cost_no_thread() {
        let with_large = |count: usize| {
            with_code(1, &format!("const large = i => {{
                    const it = new RegExp('\\\\p{{L}}'.repeat(3550) + i, 'u');
                    const text = '\\u{{44f}}'.repeat(3600) + i;
                    for (let k = 0; k < 3; k++) it.test(text);
                    all.push(it);
                }};
                for (let i = 0; i < {count}; i++) large(i);
                await host.go();
                large({count});
                return 'whole'"))
        };
        let alone = with_large(1);
        alone.waits().unwrap();
        // How much one is differs between processors.
        let one = isotape_core::javascript_code();
        alone.stop();
        let mark = isotape_core::javascript_code_reserved() / 8 * 7;
        let fit = mark / one;
        let programs: Vec<_> = (0..5).map(|at| with_large((fit + at) / 5)).collect();
        let calls: Vec<_> = programs.iter().map(|it| it.waits().unwrap()).collect();
        let open = isotape_core::javascript_code();
        assert!(open <= mark && open > mark - 2 * one, "{open} of {mark}, {one} each");
        for (program, call) in programs.iter().zip(calls) {
            program.go(call);
        }
        end_filling(programs);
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
        let dropped = collects_dropped_code("for (let sum = 0, i = 0;; i++) sum += i % 7");
        dropped.run.cancel();
        assert_eq!(dropped.end_for_good(), ended("Cancelled"));
    }

    /// The same for one that waits for the host meanwhile.
    fn whoever_waits_is_asked_too() {
        let dropped = collects_dropped_code("await host.go()");
        let call = dropped.waits().unwrap();
        dropped.go(call);
        assert_eq!(dropped.end_for_good(), ended("\"whole\""));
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

    /// V8 collects garbage a last time for it too, and does not say what for. If it waited for room as others do, its time to stop could
    /// be over before it comes to that.
    fn whoever_fills_its_heap_while_others_fill_the_range_for_code_keeps_its_thread() {
        let mark = if cfg!(target_arch = "aarch64") { 256 } else { 512 } * MIB / 8 * 7;
        // Nothing begins any more in a process that has lost a thread.
        let fills = "await host.go(); const all = []; for (;;) all.push(new Array(1000).fill(1.5))";
        let neighbour = Actor::of(program(16 * MIB, fills).tenant(2).among_strangers());
        let call = neighbour.waits().unwrap();
        // Up to the mark nobody is asked or stopped. Beyond it these can be, and do not hear it: each says so from inside a call
        // of V8's own code that does not end. So all they have stays.
        let deaf = format!("{}; {ENDLESS}", hold((mark / 3 - 2 * MIB) / STEP));
        let deaf: Vec<_> = (0..3).map(|_| with_code_and_heap(1, 512, &deaf)).collect();
        for it in &deaf {
            it.waits().unwrap();
        }
        assert!(isotape_core::javascript_code() < mark);
        // This one passes the mark, but not its own part. So it is never stopped, however slow it is.
        let last = with_code_and_heap(1, 256, "for (;;) { await host.go(); all.push(make(all.length)); all.forEach(use) }");
        while isotape_core::javascript_code() <= mark {
            last.go(last.waits().unwrap());
        }
        last.waits().unwrap();
        let waits = isotape_core::counts().waits_for_code;
        neighbour.go(call);
        assert_eq!(neighbour.end_for_good(), ended("memory"));
        assert_eq!(isotape_core::counts().waits_for_code, waits);
        assert!(isotape_core::javascript_code() > mark);
        for it in &deaf {
            it.run.cancel();
        }
        for it in deaf {
            assert_eq!(it.end_for_good().lost, Some(Lost::DidNotStop));
        }
    }

    /// How long an isolate takes to go is up to its program. What it has of the range is not free before, and others open more meanwhile.
    fn programs_that_go_slowly_cost_no_neighbour_its_thread() {
        let reserved = if cfg!(target_arch = "aarch64") { 256 } else { 512 } * MIB;
        // Within their part, and each with many buffers to give back.
        let steps = reserved * 3 / 10 / 5 / STEP;
        let slow = format!("{}; const buffers = [];
            for (let i = 0; i < 1.2e6; i++) buffers.push(new ArrayBuffer(1));
            await host.go(); all.forEach(use); return buffers.length", hold(steps));
        let slow: Vec<_> = (0..5).map(|_| with_code_and_heap(1, 230, &slow)).collect();
        let slow_calls: Vec<_> = slow.iter().map(|it| it.waits().unwrap()).collect();
        let steps = (reserved * 43 / 50 - isotape_core::javascript_code()) / 6 / STEP;
        // V8 keeps the code of an expression for the next one with the same words.
        let body = format!("{}; await host.go();
            for (let i = 0; i < 160; i++) all.push(make(1000 + i));
            await host.go(); return 'whole'", hold(steps));
        let others: Vec<_> = (0..6).map(|i| with_code_and_heap(2 + i, 200, &body)).collect();
        let calls: Vec<_> = others.iter().map(|it| it.waits().unwrap()).collect();
        for (program, call) in slow.iter().zip(slow_calls) {
            program.go(call);
        }
        for program in &slow {
            assert_eq!(program.waits().unwrap_err(), ended("1200000"));
        }
        for (program, call) in others.iter().zip(calls) {
            program.go(call);
        }
        assert!(end_filling(others) > 0);
        for program in slow {
            program.gone();
        }
    }

    /// V8 cannot stop this one. Its code stays until the process ends, so others have to go instead.
    fn a_program_that_does_not_stop_is_not_taken_for_gone() {
        // Nothing begins any more in a process that has lost a thread.
        let fill = format!("await host.go(); {}", fill());
        let [first, later] = [8, 5].map(|count| {
            let ready = std::iter::repeat_with(|| with_code(1, &fill)).take(count);
            ready.map(|filler| (filler.waits().unwrap(), filler)).collect::<Vec<_>>()
        });
        let go = |fillers: Vec<(u32, Actor)>| {
            fillers.iter().for_each(|(call, filler)| filler.go(*call));
            end_filling(fillers.into_iter().map(|(_, filler)| filler).collect())
        };
        // More than any of the others, so it is the first that has to go.
        let stuck = with_code(1, &format!("{}; await host.go(); {ENDLESS}", hold(500)));
        let call = stuck.waits().unwrap();
        stuck.go(call);
        stuck.waits().unwrap();
        assert!(go(first) > 0);
        assert_eq!(stuck.end_for_good(), End { outcome: "process-memory".to_owned(), lost: Some(Lost::DidNotStop) });
        // The same when nobody watches it any more.
        assert!(go(later) > 0);
    }

    /// The gap: next to all that such a program keeps, the parts of the others do not fit at the same time. V8 cannot do without the code of
    /// an expression, so whoever comes too late is lost, and the process with it. Those that come one after the other go on.
    fn without_room_for_code_a_program_is_lost() {
        let body = format!("await host.go(); {}", hold_and_wait(WITHIN));
        let small: Vec<_> = (0..13).map(|_| with_code(1, &body)).collect();
        let calls: Vec<_> = small.iter().map(|it| it.waits().unwrap()).collect();
        let reserved = if cfg!(target_arch = "aarch64") { 256 } else { 512 } * MIB;
        let steps = (reserved * 27 / 32) / STEP;
        let stuck = with_code_and_heap(1, 1024, &format!("{}; await host.go(); {ENDLESS}", hold(steps)));
        let call = stuck.waits().unwrap();
        stuck.go(call);
        stuck.waits().unwrap();
        let mut small = small.into_iter().zip(calls);
        // More than there is room for, but each has gone before the next one comes.
        for (program, call) in small.by_ref().take(5) {
            program.go(call);
            assert_eq!(end_together(vec![program]), [ended("\"whole\"")]);
        }
        let small = small.map(|(program, call)| {
            program.go(call);
            program
        });
        let ends = end_together(small.collect());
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
        let body = hold_and_wait(700);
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

    /// V8 gives a program pages that it had kept, and does not ask us. While it sleeps nobody can ask it what it has.
    fn a_program_is_counted_before_it_sleeps() {
        isotape_core::look_after_kept_pages_every(Duration::MAX);
        // V8 makes these arrays among the old objects once it has seen that they stay, and collects nothing for that.
        let takes = Actor::start(
            1000 * MIB,
            "const make = () => new Array(1000).fill(1.5);
            const live = new Array(65_000);
            let n = 0;
            while (n < 40_000) live[n++] = make();
            for (let i = 0; i < 1_500_000; i++) { const it = { i }; }
            await host.go();
            while (n < 44_000) live[n++] = make();
            await new Promise((resolve) => setTimeout(resolve, 1));
            await host.go();
            return live.length;",
        );
        let call = takes.waits().unwrap();
        let ends = Actor::start(
            440 * MIB,
            "const all = [];
            for (let i = 0; i < 45_000; i++) all.push(new Array(1000).fill(1.5));
            return all.length",
        );
        assert_eq!(ends.end_for_good(), ended("45000"));
        let (_, before) = isotape_core::heap_sums();
        takes.go(call);
        takes.waits().unwrap();
        let (_, after) = isotape_core::heap_sums();
        assert!(after + 30 * MIB < before, "{} MiB, then {}", before / MIB, after / MIB);
    }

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

    /// The same for the one that a process makes at its start. These are its first runs, and none of them has ended. Nor are two
    /// of them the same, so it does not go for one that fits either: only the room can make it go.
    fn the_isolate_of_the_warm_up_goes_when_runs_need_the_room() {
        isotape_core::keep_a_spare(|_| std::process::abort());
        isotape_core::warm_up().unwrap();
        assert!(isotape_core::has_spare());
        let start = |heap_bytes, pieces| {
            let code = IN_PIECES.replace("110", pieces);
            let program = Actor::start(heap_bytes, &format!("{code} await host.go(); return all.length"));
            let call = program.waits().unwrap();
            (program, call)
        };
        let first = start(2048 * MIB, "220");
        assert!(isotape_core::has_spare());
        // Both together leave no piece of 1 GiB.
        let second = start(1440 * MIB, "170");
        assert!(!isotape_core::has_spare());
        assert_eq!(isotape_core::counts().spares_dropped, 1);
        for ((program, call), all) in [(first, "220"), (second, "170")] {
            program.go(call);
            assert_eq!(program.end(), ended(all));
        }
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
    fn there_is_no_spare_isolate_in_a_range_full_of_holes() {
        let text = |mib: usize| {
            state_of(&format!("globalThis.text = 'ab'.repeat({mib} << 19); text.indexOf('c')"))
        };
        let (state, other) = (text(30), text(40));
        isotape_core::keep_a_spare(|_| std::process::abort());
        let run = |state: &Snapshot, mib: usize| {
            let run = Actor::of(program(64 * MIB, "return text.length").snapshot(state));
            assert_eq!(run.end(), ended(&(mib * MIB).to_string()));
            run.gone();
            isotape_core::has_spare()
        };
        // One piece that a run can begin in: it is as large as its limit. Two states do not fit into it.
        let place = Actor::start(200 * MIB, "const it = new Array(66 * 262144 - 1000); await host.go()");
        let leave = place.waits().unwrap();
        let pins = Actor::start(600 * MIB, "const pins = [];
            for (;;) {
                await host.go();
                const it = new Array(24 * 262144 - 1000);
                it.length = 40_000;
                pins.push(it);
            }");
        let mut call = pins.waits().unwrap();
        run(&state, 30);
        assert!(run(&state, 30));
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
        assert!(largest_hole() >= 65 * MIB);
        // One after the other, and then one that would not fit beside an isolate with the first state.
        for _ in 0..4 {
            assert!(!run(&state, 30));
        }
        assert!(!run(&other, 40));
        assert_eq!(isotape_core::counts().isolates_ahead, 1);
        // With the holes gone there is one again.
        pins.run.cancel();
        pins.end();
        pins.gone();
        run(&state, 30);
        assert!(run(&state, 30));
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
        // An isolate has 512 KiB of its own at least. What V8 has open once for all of them stays nobody's.
        let (_, left) = isotape_core::heap_sums();
        assert!(left + MIB / 2 <= nobodys, "{left} of {nobodys}");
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
        // 700 MiB in 1325 MiB of addresses, and the share has 1418.
        let wasteful = "const all = [];
            for (let i = 0; i < 5300; i++) all.push(new Array(16_800).fill(1.5));
            await host.go();
            for (let i = 0; i < 300_000; i++) all.push(new Array(1000).fill(1.5));
            return all.length";
        let wasteful = [(); 2].map(|()| Actor::start(1370 * MIB, wasteful));
        let calls = wasteful.each_ref().map(|program| program.waits().unwrap());
        // With the next one no address is left beyond the shares. Its limit is less than half of what is free beside these two, or it
        // would not begin: V8 keeps some pages of the one before, and they can lie in the middle of that.
        let fill = "const all = [];
            for (let i = 0; i < 83_600; i++) all.push(new Array(1000).fill(1.5));
            return all.length";
        let before = Actor::start(700 * MIB, fill);
        assert_eq!(before.end(), ended("83600"));
        before.gone();
        let next = Actor::start(700 * MIB, &format!("await host.go(); {fill}"));
        let go = next.waits().unwrap();
        let open = isotape_core::heap_range().1;
        assert!(open + 700 * MIB <= 3968 * MIB, "{open} open");
        for (program, call) in wasteful.iter().zip(calls) {
            program.go(call);
        }
        next.go(go);
        assert_eq!(next.end(), ended("83600"));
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

    /// 846 MiB each, and 1650 MiB of addresses, within their limits. Whoever has no room beside them has to go elsewhere, and
    /// not wait for as long as they live.
    fn a_run_is_sent_away_from_programs_that_waste_addresses() {
        let wasteful = "const all = [];
            for (let i = 0; i < 6600; i++) all.push(new Array(16_800).fill(1.5));
            await host.go(); return all.length";
        let wasteful = [(); 2].map(|()| Actor::start(1100 * MIB, wasteful));
        let calls = wasteful.each_ref().map(|program| program.waits().unwrap());
        let large = || Actor::start(500 * MIB, "return 1").end();
        assert_eq!(large(), ended("NoRoom"));
        assert_eq!(Actor::start(100 * MIB, "return 1").end(), ended("1"));
        // It was seen at once that no wait would help.
        assert_eq!(isotape_core::counts().waits_in_vain, 0);
        wasteful[0].go(calls[0]);
        assert_eq!(wasteful[0].end(), ended("6600"));
        assert_eq!(large(), ended("1"));
        wasteful[1].go(calls[1]);
        assert_eq!(wasteful[1].end(), ended("6600"));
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

    /// Texts of 135,000 characters fill half of their pieces, and those of 4000 move to new pages. Each program makes such
    /// texts inside of one call that does not end when it is told to: more than its heap has room for.
    fn stopped_programs_that_take_in_their_shares_again_and_again_leave_a_neighbour_its_room() {
        let fill = |mib: usize| format!("for (let i = 0; i < {mib} * 32; i++) {{
            const some = new Array(1000);
            for (let j = 0; j < 4; j++) some[j] = new Array(990).fill(1.5);
            all.push(some);
        }}");
        let neighbour = Actor::start(144 * MIB, &format!("const all = []; {}
            for (let round = 0; await host.go(); round++) {{
                for (let i = 0; i < 500; i++) {{
                    const some = new Array(1000);
                    for (let j = 0; j < 4; j++) some[j] = new Array(990).fill(1.5);
                    all[(round * 500 + i) % all.length] = some;
                }}
            }}", fill(100)));
        let mut call = neighbour.waits().unwrap();
        let code = format!("const all = []; {}
            const {{ map }} = Array.prototype, {{ call }} = Function.prototype;
            const texts = (size, count) => new Array(count).fill('a'.repeat(size));
            const wave = texts(135_000, 150).concat(texts(4000, 20_000));
            for (const text of new Set(wave)) text.indexOf('b');
            // Each of these makes all texts of a wave again. V8 looks for no stop from the first text of a wave to its last.
            const upper = call.bind(String.prototype.toUpperCase);
            const waves = new Array(10_000).fill(upper);
            // V8 asks for this text inside of the first wave.
            wave[0] = {{ toString() {{ host.go(); return 'a' }} }};
            await host.go(); return waves.forEach(call.bind(map, wave))", fill(85));
        let hostile: Vec<_> = (0..19).map(|_| Actor::start(128 * MIB, &code)).collect();
        let calls: Vec<_> = hostile.iter().map(|it| it.waits().unwrap()).collect();
        for (program, call) in hostile.iter().zip(calls) {
            program.go(call);
        }
        for program in &hostile {
            program.waits().unwrap();
        }
        for program in &hostile {
            program.run.cancel();
        }
        let mut hostile: Vec<_> = hostile.into_iter().map(|it| (Some(it.run), it.says)).collect();
        let all = hostile.len();
        // A thread that is said to be lost may still be at work.
        let (mut lost, mut rounds_after) = (0, 0);
        while rounds_after < 100 {
            neighbour.go(call);
            call = neighbour.waits().unwrap();
            hostile.retain_mut(|(run, says)| loop {
                match says.try_recv() {
                    Ok(Said::Ended(_)) => *run = None,
                    Ok(Said::Call(_)) => panic!("it waits for the test"),
                    Ok(Said::Leaving(_)) => {
                        lost += 1;
                        return false;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => return false,
                    Err(mpsc::TryRecvError::Empty) => return true,
                }
            });
            if hostile.is_empty() {
                rounds_after += 1;
            }
        }
        assert_eq!(lost, all, "not all are lost");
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

    fn large_programs_of_one_tenant_that_do_not_stop_leave_a_neighbour_its_room() {
        beside_large_programs_that_do_not_stop(|program| program);
    }

    fn large_programs_of_strangers_that_do_not_stop_leave_a_neighbour_its_room() {
        beside_large_programs_that_do_not_stop(Program::among_strangers);
    }

    /// Most of what they have is garbage, and only a collection of all of it shows that.
    fn stopped_programs_are_not_lost_for_their_garbage() {
        let neighbour = Actor::start(100 * MIB, "const all = [];
            for (let round = 0; await host.go(); round++) {
                for (let i = 0; i < 500; i++) {
                    const some = new Array(1000);
                    for (let j = 0; j < 4; j++) some[j] = new Array(990).fill(1.5);
                    all[(round * 500 + i) % 2240] = some;
                }
            }");
        let mut call = neighbour.waits().unwrap();
        let code = long_call(1090, 50_000, "kept.length = 0");
        let programs = [(); 3].map(|()| Actor::start(1090 * MIB, &code));
        let calls = programs.each_ref().map(|it| it.waits().unwrap());
        for (program, call) in programs.iter().zip(calls) {
            program.go(call);
        }
        // Until they are inside of that call.
        for _ in 0..3 {
            neighbour.go(call);
            call = neighbour.waits().unwrap();
        }
        for program in &programs {
            program.run.cancel();
        }
        for program in programs {
            assert_eq!(program.end_for_good().lost, None);
        }
        neighbour.go(call);
        neighbour.waits().unwrap();
    }

    /// The neighbour needs nearly all of its share.
    fn large_programs_in_a_long_call_that_nobody_has_stopped_leave_a_neighbour_its_room() {
        let neighbour = Actor::start(122 * MIB, "await host.go(); const all = [];
            for (let i = 0; i < 620; i++) all.push(new Array(16_800).fill(1.5));
            return all.length");
        let call = neighbour.waits().unwrap();
        lose_in_a_long_call([1090; 3]);
        neighbour.go(call);
        assert_eq!(neighbour.end(), ended("620"));
    }

    /// Each has far less open than its share, and waits. That must not hide what the large ones take.
    fn small_programs_that_wait_do_not_hide_what_large_ones_take() {
        let small: Vec<_> = (0..26).map(|_| Actor::start(8 * MIB, FILLS_ITS_SHARE)).collect();
        let calls: Vec<_> = small.iter().map(|it| it.waits().unwrap()).collect();
        let neighbour = Actor::start(176 * MIB, "await host.go(); const all = [];
            for (let i = 0; i < 18; i++) all.push(new Array(1 << 20).fill(1.5));
            return all.length");
        let call = neighbour.waits().unwrap();
        lose_in_a_long_call([904; 2]);
        for (program, call) in small.iter().zip(calls) {
            program.go(call);
        }
        for program in &small {
            program.waits().unwrap();
        }
        neighbour.go(call);
        assert_eq!(neighbour.end(), ended("18"));
    }

    /// The same, and then four programs do not stop when told. V8 ends the process if the range is full.
    fn small_programs_that_wait_do_not_hide_what_ends_the_process() {
        let small: Vec<_> = (0..18).map(|_| Actor::start(8 * MIB, FILLS_ITS_SHARE)).collect();
        let calls: Vec<_> = small.iter().map(|it| it.waits().unwrap()).collect();
        let parses = "await host.go(); const all = [];
            const text = '[' + '[],'.repeat(10_000_000) + '[]]'; text.indexOf('z');
            for (let i = 0; i < 460; i++) {
                all.push(new Array(16_800).fill(1.5));
                all[i].length = 1;
            }
            await host.go(); return JSON.parse(text).length + all.length";
        let hostile = [(); 4].map(|()| Actor::start(128 * MIB, parses));
        let hostile = hostile.map(|it| (it.waits().unwrap(), it));
        lose_in_a_long_call([888; 2]);
        let calls: Vec<_> = small
            .iter()
            .zip(calls)
            .map(|(program, call)| {
                program.go(call);
                program.waits().unwrap()
            })
            .collect();
        let hostile = hostile.map(|(call, it)| {
            it.go(call);
            (it.waits(), it)
        });
        for (call, it) in &hostile {
            if let Ok(call) = call {
                it.go(*call);
            }
        }
        for (call, it) in hostile {
            if call.is_ok() {
                assert_eq!(it.end_for_good().outcome, "memory");
            }
        }
        for (program, call) in small.iter().zip(calls) {
            program.go(call);
            assert_eq!(program.end(), ended("215"));
        }
    }

    /// The same with one large program. Its arrays have two steps each, and pages beside them. V8 counts all that once the
    /// space for new objects is full.
    fn arrays_of_two_steps_do_not_hide_what_others_take() {
        let waits = Actor::start(1000 * MIB, "let large = Array.from({ length: 1020 }, () => new Array(63_500).fill(1.5));
            let small = Array.from({ length: 31_500 }, () => new Array(1000).fill(1.5));
            for (let i = 0; i < 1_500_000; i++) small[0] = { i };
            await host.go(); large = small = null; const all = [];
            for (let i = 0; i < 110; i++) all.push(new Array(1 << 20).fill(1.5));
            for (let i = 0; i < 450; i++) {
                all.push(new Array(16_800).fill(1.5));
                all.at(-1).length = 1;
            }
            await host.go(); return all.length");
        let first = waits.waits().unwrap();
        let neighbour = Actor::start(184 * MIB, "await host.go(); const all = [];
            for (let i = 0; i < 19; i++) all.push(new Array(1 << 20).fill(1.5));
            return all.length");
        let call = neighbour.waits().unwrap();
        lose_in_a_long_call([1104; 2]);
        waits.go(first);
        waits.waits().unwrap();
        neighbour.go(call);
        assert_eq!(neighbour.end(), ended("19"));
    }

    /// We cannot tell their arrays of 132 KiB, which take 256 each, from half as many full ones. They keep to their shares,
    /// and nobody may pay for what we do not know. The last one needs more than its share for a moment.
    fn a_program_beside_arrays_of_132_kib_keeps_its_thread() {
        let waiting = [(); 4].map(|()| Actor::start(686 * MIB, "
            const large = Array.from({ length: 1300 }, () => new Array(16_800).fill(1.5));
            const small = Array.from({ length: 27_000 }, () => new Array(1000).fill(1.5));
            for (let i = 0; i < 1_500_000; i++) small[0] = { i };
            await host.go(); return large.length + small.length"));
        let calls = waiting.each_ref().map(|it| it.waits().unwrap());
        let grows = Actor::start(600 * MIB, "const table = {}; let i = 0;
            for (; i < 1_300_000; i++) table[i * 1_000_003 % 4_294_967_291] = i;
            const large = Array.from({ length: 1000 }, () => new Array(16_800).fill(1.5));
            const small = Array.from({ length: 6800 }, () => {
                const some = new Array(1000);
                for (let j = 0; j < 4; j++) some[j] = new Array(990).fill(1.5);
                return some;
            });
            for (; i < 1_600_000; i++) table[i * 1_000_003 % 4_294_967_291] = i;
            const text = 'a'.repeat(4000); text.indexOf('b');
            const texts = new Array(32_000).fill(text);
            await host.go();
            const capitals = texts.map(Function.prototype.call, String.prototype.toUpperCase);
            return capitals.length + large.length + small.length + table[0]");
        let call = grows.waits().unwrap();
        grows.go(call);
        assert_eq!(grows.end(), ended("39800"));
        for (program, call) in waiting.iter().zip(calls) {
            program.go(call);
            assert_eq!(program.end(), ended("28300"));
        }
    }

    /// One text takes 430 MiB, and as much again in capitals. V8 makes both while the program is being stopped, but not
    /// one after the other for as long as there is room.
    fn a_stopped_program_gets_large_objects_up_to_1_gib() {
        let is_over = AtomicBool::new(false);
        let most = std::thread::scope(|threads| {
            let watches = threads.spawn(|| {
                let mut most = 0;
                while !is_over.load(Ordering::Relaxed) {
                    most = most.max(isotape_core::heap_range().1);
                    std::thread::yield_now();
                }
                most
            });
            let program = Actor::start(8 * MIB, "
                const all = Array.from({ length: 3 }, (_, i) => String.fromCharCode(97 + i).repeat(450_000_000));
                return all.map(Function.prototype.call, String.prototype.toUpperCase).length");
            let end = program.end_for_good();
            is_over.store(true, Ordering::Relaxed);
            assert_eq!(end.outcome, "memory");
            watches.join().unwrap()
        });
        // Its limit, what V8 can pass that by, and that. The rest is for other isolates.
        assert!(most < (8 + 48 + 1024 + 32) * MIB, "{} MiB", most / MIB);
    }

    /// The others have what is free for all, and their threads are lost. Half of what this one has is garbage, and it is
    /// inside one long call when V8 has to collect that.
    fn a_program_whose_garbage_makes_room_is_not_stopped_in_a_long_call() {
        let honest = Actor::start(1090 * MIB, &long_call(1090, 76_300, "kept.length /= 2"));
        let call = honest.waits().unwrap();
        lose_in_a_long_call([1160; 2]);
        honest.go(call);
        assert_eq!(honest.end(), ended("3"));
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

    /// Nor is it loaded ahead.
    fn a_state_that_says_too_much_is_not_loaded_ahead() {
        let state = bytes_of("globalThis.buffer = new ArrayBuffer(1 << 20)");
        let state = with_held(&state, usize::MAX, usize::MAX).unwrap();
        isotape_core::keep_a_spare(|_| std::process::abort());
        for _ in 0..2 {
            let run = program(120 * MIB, "return buffer.byteLength").snapshot(&state);
            let run = Actor::of(run);
            assert_eq!(run.end(), ended("1048576"));
            run.gone();
        }
        assert!(!isotape_core::has_spare());
    }

    /// Every run that can still be accepted has room beside it: all together have 3584 of 3968 MiB. An isolate
    /// has 8 of its own, and V8 up to 16 that are nobody's.
    fn the_largest_state_that_is_loaded_ahead_leaves_room_for_all_runs() {
        let state = bytes_of("globalThis.one = 1");
        let that_takes = |addresses| with_held(&state, usize::MAX, addresses).unwrap();
        let largest = that_takes(360 * MIB);
        isotape_core::keep_a_spare(|_| std::process::abort());
        let run = |state: &Snapshot| {
            let run = program(120 * MIB, "return one").snapshot(state);
            let run = Actor::of(run.keep_ready(KeepReady::Everything));
            assert_eq!(run.end(), ended("1"));
            run.gone();
            isotape_core::has_spare()
        };
        // They change nothing for others either.
        for too_much in [360 * MIB + 1, usize::MAX].map(that_takes) {
            assert!(!run(&too_much));
            assert!(!run(&too_much));
        }
        run(&largest);
        assert!(run(&largest));
        for too_much in [360 * MIB + 1, usize::MAX].map(that_takes) {
            assert!(run(&too_much));
            assert!(run(&too_much));
        }
        assert_eq!(isotape_core::counts().spares_dropped, 0);
    }

    /// V8 keeps the pages of a run that has ended for the next one. Two such states do not fit beside all runs.
    fn a_large_state_is_loaded_ahead_although_v8_keeps_the_pages_of_the_run_before() {
        // 1024 lists of 1000 numbers for each of these, in pages for small objects.
        let state = state_of("globalThis.all = Array.from({ length: 28 }, () =>
            Array.from({ length: 1024 }, () => new Array(1000).fill(1.5)));");
        isotape_core::keep_a_spare(|_| std::process::abort());
        let run = |what| {
            let run = program(600 * MIB, "return all.length").snapshot(&state);
            let run = Actor::of(run.keep_ready(what));
            assert_eq!(run.end(), ended("28"));
            run.gone();
            isotape_core::has_spare()
        };
        run(KeepReady::Everything);
        for _ in 0..3 {
            assert!(run(KeepReady::Everything));
        }
        assert!(isotape_core::heap_range().1 > 200 * MIB);
    }

    /// There is room for it in all, but no piece that is large enough.
    fn a_large_state_is_loaded_ahead_although_v8_keeps_the_pages_of_others() {
        a_large_state_is_loaded_ahead(|| {
            end_large_programs();
            assert!(largest_hole() > 1100 * MIB);
        });
    }

    /// Nor a piece for any isolate made ahead. The one that has V8 close the pages takes a new place before it does.
    fn a_large_state_is_loaded_ahead_although_the_pages_of_others_leave_no_place() {
        a_large_state_is_loaded_ahead(|| {
            end_programs_with("131", 1146 * MIB);
            assert!(largest_hole() < 1000 * MIB);
        });
    }

    /// One tenant's runs have 300 MiB loaded ahead, which stay also if no run comes. The programs of others then have
    /// all shares that there are, and fill them, once while it is being loaded and once when it is there. None is lost for it.
    fn a_large_state_that_is_kept_costs_no_neighbour_its_run() {
        let long = Duration::from_secs(120);
        let limits = Limits { heap_bytes: 600 * MIB, wall_time: long, cpu_time: long, ..Limits::default() };
        let code = "globalThis.all = Array.from({ length: 19 }, () => new Array(4 << 20).fill(null))";
        let state = common::state_of(Setup::new(code).limits(limits));
        isotape_core::keep_a_spare(|_| std::process::abort());
        // 1024 MiB of 1146: with all three there is no piece of 1 GiB left. None would begin then, so all begin before.
        let more = "await host.go(); const all = [];
            for (let i = 0; i < 128; i++) all.push(new Array(1 << 20).fill(1.5));";
        for is_loading in [true, false] {
            for _ in 0..2 {
                let run = program(600 * MIB, "return all.length").snapshot(&state).tenant(1);
                let run = Actor::of(run.keep_ready(KeepReady::Everything));
                assert_eq!(run.end(), ended("19"));
                run.gone();
            }
            if !is_loading {
                assert!(isotape_core::has_spare());
            }
            let before = isotape_core::counts();
            // Nothing is made for more of them, or that would be there in the end.
            let others = [(); 3].map(|()| {
                Actor::of(program(1146 * MIB, &format!("{more} await host.go(); return all.length")).tenant(2).keep_ready(KeepReady::Nothing))
            });
            let calls = others.each_ref().map(|other| other.waits().unwrap());
            for (other, call) in others.iter().zip(calls) {
                other.go(call);
            }
            let calls = others.each_ref().map(|other| other.waits().unwrap());
            for (other, call) in others.into_iter().zip(calls) {
                other.go(call);
                assert_eq!(other.end(), ended("128"));
                other.gone();
            }
            assert!(!isotape_core::has_spare());
            if !is_loading {
                assert_eq!(isotape_core::counts().spares_dropped, before.spares_dropped + 1);
            }
        }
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
        // It is sent away if the first one needs longer than a moment to load and to be counted.
        let second = loop {
            let end = Actor::start(620 * MIB, "return 2").end();
            if end != ended("NoRoom") {
                break end;
            }
        };
        assert_eq!(second, ended("2"));
        // The first one has to end if the second one needs its room, and may go on if that was quicker. If it has come
        // to its time limit, nobody has counted it.
        first.run.cancel();
        assert_ne!(first.end().outcome, "wall");
        neighbour.go(call);
        assert_eq!(neighbour.end(), ended("1"));
    }

    /// V8 would find no place for a long text of the state while it makes the isolate, and stumble over that before
    /// anybody can tell it what to do then. So the run is sent away, and costs nobody anything.
    fn a_state_that_finds_no_place_goes_elsewhere() {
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
        let run = Actor::of(program(560 * MIB, "return text.length").snapshot(&state).tenant(2)).end();
        assert_eq!(run, ended("NoRoom"));
        // This one has a place for all that it may need.
        assert_eq!(Actor::start(8 * MIB, "return 1").end(), ended("1"));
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
        end_large_programs();
        look_until_they_are_gone(|| {
            busy.go(call);
            call = busy.waits().unwrap();
        });
    }

    /// Whoever closes them works for that. A program that is asked to collect its garbage pays for its own only.
    fn a_program_that_is_asked_to_collect_does_not_close_the_pages_of_another() {
        // V8's own task leaves them alone meanwhile.
        v8::V8::set_flags_from_string("--memory-pool-timeout=100000");
        isotape_core::look_after_kept_pages_every(Duration::MAX);
        fill_with_pages_of_ended_programs();
        let kept = isotape_core::heap_range().1;
        let drops = "let all = Array.from({ length: 80 }, () => new ArrayBuffer(1e6)); all = null; await host.go(); return 1";
        let asked = Actor::of(program(16 * MIB, drops).tenant(2));
        let call = asked.waits().unwrap();
        while isotape_core::counts().collected_when_asked == 0 {
            assert!(asked.has_called().is_none());
            std::thread::yield_now();
        }
        asked.go(call);
        assert_eq!(asked.end(), ended("1"));
        let left = isotape_core::heap_range().1;
        assert!(left + 16 * MIB > kept, "{} MiB of {}", left / MIB, kept / MIB);
    }

    /// Each of those that wait is charged for more than it may have opened, so the sum of what is nobody's is too small.
    fn programs_that_wait_do_not_hide_the_pages_of_another() {
        isotape_core::look_after_kept_pages_every(Duration::MAX);
        // One after another: one that begins while the next is waiting for its share is counted, and then charged for what
        // it has. Objects of 250 KiB have a step each, and we may take the pages beside them for more of these. So many that
        // they are charged for more than all has open here, whatever `large` leaves.
        let waits = "const large = Array.from({ length: 100 }, () => new Array(32_000).fill(1.5));
            const small = Array.from({ length: 2500 }, () => new Array(1000).fill(1.5));
            for (let i = 0; i < 1e6; i++) small[0] = { i };
            await host.go(); return large.length + small.length";
        let _waiting: Vec<_> = (0..12)
            .map(|_| {
                let program = Actor::of(program(64 * MIB, waits).tenant(2));
                program.waits().unwrap();
                program
            })
            .collect();
        let before = isotape_core::heap_range().1;
        let large = Actor::start(128 * MIB, "const all = []; for (let i = 0; i < 6000; i++) all.push(new Array(1000).fill(1.5)); return all.length");
        assert_eq!(large.end(), ended("6000"));
        large.gone();
        assert_eq!(isotape_core::heap_sums().1, 0, "bytes that are seen to be nobody's");
        let left = isotape_core::heap_range().1 - before;
        assert!(left > 48 * MIB, "{} MiB open", left / MIB);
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

    /// Arrays that were cut short keep 256 KiB of addresses each and hold next to nothing. They have nearly used up what
    /// the program may take when it asks for larger pieces. It is stopped at one of these, and V8 needs that one first.
    fn who_has_used_up_the_addresses_keeps_the_thread() {
        let others = [2048, 1264].map(|heap| Actor::start(heap * MIB, "await host.go(); return 1"));
        let calls = others.each_ref().map(|other| other.waits().unwrap());
        // 256 KiB, 512 KiB and 4 MiB, and what V8 puts before them: 2, 3 and 17 steps.
        for length in [1 << 16, 1 << 17, 1 << 20] {
            let run = Actor::start(128 * MIB, &format!("{CUT_SHORT} cutShort(620);
                for (;;) all.push(new Array({length}));"));
            assert_eq!(run.end(), ended("memory"), "{length}");
            run.gone();
        }
        for (other, call) in others.iter().zip(calls) {
            other.go(call);
            assert_eq!(other.end(), ended("1"));
        }
        assert_eq!(Actor::start(16 * MIB, "return 1").end(), ended("1"));
    }

    /// V8 does not look for a stop between the turns of a short loop, and this one takes a piece in each: more than is
    /// left of the share by then.
    fn who_does_not_see_the_stop_at_once_keeps_the_thread() {
        let others = [2048, 1264].map(|heap| Actor::start(heap * MIB, "await host.go(); return 1"));
        let calls = others.each_ref().map(|other| other.waits().unwrap());
        let run = Actor::start(128 * MIB, &format!("{CUT_SHORT} cutShort(20); for (;;) cutShort(100);"));
        assert_eq!(run.end(), ended("memory"));
        run.gone();
        for (other, call) in others.iter().zip(calls) {
            other.go(call);
            assert_eq!(other.end(), ended("1"));
        }
    }

    /// Like that one, but every 50 turns it drops what it has taken in the loop and begins again. Both times it needs about
    /// 10 MiB past its share. The first is what any program gets to stop in, and what it frees of that does not come back. The second time
    /// it has its turn to take more.
    fn who_goes_on_after_the_stop_gets_room_again_in_its_turn() {
        let _others = [2048, 1264].map(|heap| {
            let other = Actor::start(heap * MIB, "await host.go()");
            other.waits().unwrap();
            other
        });
        let takes = |turns: usize| Actor::start(128 * MIB, &format!("{CUT_SHORT}
            let some;
            const take = turns => {{
                for (let i = 0; i < turns; i++) {{
                    if (i % 50 === 0) some = [];
                    const array = new Array(16_800).fill(1.5);
                    array.length = 1;
                    some.push(array);
                }}
            }};
            // V8 compiles it, and leaves out the look for a stop.
            for (let i = 0; i < 20; i++) take(100);
            some = []; cutShort(680); take({turns}); return some.length"));
        let once = takes(50);
        assert_eq!(once.end(), ended("memory"));
        once.gone();
        assert_eq!(takes(100).end_for_good(), ended("memory"));
    }

    /// Like that one, but it never comes to the end of its loop. In its turn it takes room, drops it and takes it again, until its time to
    /// stop is over: then its thread is lost. All that time it has no more than one turn may take, and a neighbour gets all of its share.
    fn who_takes_room_again_and_again_in_its_turn_is_lost_and_costs_no_neighbour_its_room() {
        let neighbour = Actor::of(program(100 * MIB, "await host.go(); const all = [];
            for (let i = 0; i < 540; i++) all.push(new Array(16_800).fill(1.5));
            return all.length").tenant(2).among_strangers());
        let neighbours_call = neighbour.waits().unwrap();
        let _others = all_others(3584 - 148 - 176);
        let before = isotape_core::heap_range().1;
        let hostile = Actor::of(program(128 * MIB, &format!("{CUT_SHORT}
            let some;
            const take = turns => {{
                for (let i = 0; i < turns; i++) {{
                    if (i % 200 === 0) some = [];
                    const array = new Array(16_800).fill(1.5);
                    array.length = 1;
                    some.push(array);
                }}
            }};
            // V8 compiles it, and leaves out the look for a stop.
            for (let i = 0; i < 20; i++) take(100);
            some = []; cutShort(680); await host.go(); take(1e9)")).tenant(1).among_strangers());
        let call = hostile.waits().unwrap();
        let (end, most) = most_open_until_the_end_of(|| {
            hostile.go(call);
            hostile
        });
        assert_eq!((&*end.outcome, end.lost), ("memory", Some(Lost::DidNotStop)));
        let took = most - before;
        assert!(took > (176 + 16) * MIB, "it had no turn: {} MiB", took / MIB);
        assert!(took <= (176 + 256) * MIB, "{} MiB", took / MIB);
        neighbour.go(neighbours_call);
        assert_eq!(neighbour.end_for_good(), ended("540"));
    }

    /// V8 does not look for a stop in this loop, and all the rest is free. The program keeps what it takes, and gets no more of it than its turn
    /// gives.
    fn who_goes_on_growing_after_the_stop_gets_no_more_than_its_turn_gives() {
        grows_no_further_than_its_turn(64, 35_000);
    }

    /// The same with arrays that fill their steps.
    fn who_goes_on_growing_with_full_steps_gets_no_more_than_its_turn_gives() {
        grows_no_further_than_its_turn(128, 65_500);
    }

    fn who_goes_on_growing_in_a_large_heap_gets_no_more_than_its_turn_gives() {
        grows_no_further_than_its_turn(512, 65_500);
    }

    /// An array that grows needs its next size in one piece while the old one is there: 113 MiB beside 76 here, and the
    /// share has 176.
    fn an_array_that_grows_past_the_share_keeps_the_thread() {
        let others = [2048, 1264].map(|heap| Actor::start(heap * MIB, "await host.go(); return 1"));
        let calls = others.each_ref().map(|other| other.waits().unwrap());
        let run = Actor::start(128 * MIB, "const all = []; for (;;) all.push(1.5);");
        assert_eq!(run.end(), ended("memory"));
        run.gone();
        for (other, call) in others.iter().zip(calls) {
            other.go(call);
            assert_eq!(other.end(), ended("1"));
        }
    }

    /// The arrays leave the end of their last steps empty. So the share is full before the heap is.
    fn a_map_that_grows_beside_arrays_with_gaps_keeps_the_thread() {
        let others = all_others(3584 - 128 - 48);
        let end = Actor::start(128 * MIB, "const kept = [];
            for (let i = 0; i < 590; i++) kept.push(new Array(16_800).fill(1.5));
            const all = new Map(); for (let i = 0;; i++) all.set(i, i)").end_for_good();
        assert_eq!(end, ended("memory"));
        others.into_iter().for_each(Actor::stop);
    }

    /// V8 copies one of the texts in a module to the heap in one piece while it makes the module.
    fn a_module_that_needs_far_more_than_its_share_keeps_the_thread() {
        let others = all_others(3584 - 128 - 48);
        let end = Actor::start(128 * MIB, "const leb = n => { const all = [];
                do { all.push(n & 127 | (n > 127 ? 128 : 0)); n >>>= 7 } while (n); return all };
            const name = [...'sourceMappingURL'].map(c => c.charCodeAt());
            const text = 99_999_000;
            const head = [0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0, 3, 2, 1, 0, 10, 4, 1, 2, 0, 11,
                0, ...leb(1 + name.length + 4 + text), name.length, ...name, ...leb(text)];
            const bytes = new Uint8Array(head.length + text).fill(97);
            bytes.set(head);
            const kept = [];
            for (let i = 0; i < 90 * 32; i++) {
                const some = new Array(1000);
                for (let j = 0; j < 4; j++) some[j] = new Array(990).fill(1.5);
                kept.push(some);
            }
            new WebAssembly.Module(bytes); return kept.length").end_for_good();
        assert_eq!(end, ended("memory"));
        others.into_iter().for_each(Actor::stop);
    }

    /// Nobody else needs the rest of the range, so a program can go on there past its share. It stops while there is a place for what it needs to stop.
    /// So the process goes on, and with it the neighbour.
    fn a_program_that_leaves_holes_past_its_share_keeps_its_thread() {
        let neighbour = Actor::start(256 * MIB, "for (;;) { await host.go(); new Array(25 << 20).fill(1.5) }");
        let mut call = neighbour.waits().unwrap();
        for (heap, numbers, and) in [
            (128, 40_000, ""),
            (64, 40_000, ""),
            (128, 60_000, ""),
            (256, 2 << 17, ""),
            // Its next size can be the piece that is refused. That is a large one.
            (128, 40_000, "for (let j = 0; j < 1000; j++) grows.push(1.5);"),
        ] {
            let program = Actor::start(heap * MIB, &cuts("1e9", numbers, and));
            assert_eq!(program.end_for_good(), ended("memory"), "{numbers} with {heap} MiB {and}");
            neighbour.go(call);
            call = neighbour.waits().unwrap();
        }
        neighbour.stop();
    }

    fn two_that_leave_holes_past_their_shares_keep_their_threads() {
        let two = [(); 2].map(|()| Actor::start(128 * MIB, &cuts("1e9", 40_000, "")));
        for program in two {
            assert_eq!(program.end_for_good(), ended("memory"));
        }
        assert_eq!(Actor::start(16 * MIB, "return 1").end(), ended("1"));
    }

    /// What they keep is within their shares, whatever they had before.
    fn whoever_cuts_arrays_within_its_share_finishes() {
        for (many, mib) in [("600", 6), ("60", 100)] {
            let program = Actor::start(256 * MIB, &cuts(many, mib << 17, ""));
            assert_eq!(program.end_for_good(), ended(many));
        }
        let some_left = "all[i] = new Array(1 << 17).fill(1.5); all[i].length = 50_000;";
        let program = || Actor::start(128 * MIB, &cuts("150", 10, some_left));
        assert_eq!(program().end_for_good(), ended("150"));
        let others = all_others(3584 - 128 - 48);
        assert_eq!(program().end_for_good(), ended("150"), "beside full shares");
        others.into_iter().for_each(Actor::stop);
    }

    fn an_array_that_needs_far_more_than_its_share_keeps_the_thread() {
        grows_far_beside_full_shares("array");
    }

    fn a_map_that_needs_far_more_than_its_share_keeps_the_thread() {
        grows_far_beside_full_shares("Map");
    }

    fn a_set_that_needs_far_more_than_its_share_keeps_the_thread() {
        grows_far_beside_full_shares("Set");
    }

    fn an_object_that_needs_far_more_than_its_share_keeps_the_thread() {
        grows_far_beside_full_shares("object");
    }

    /// V8 needs two pieces for one, 4 and 12 bytes for each place, and has both of the old size and of the next one for a moment.
    fn a_table_of_functions_that_needs_far_more_than_its_share_keeps_the_thread() {
        grows_far_beside_full_shares("table of functions");
    }

    /// The gap: V8 makes all tables of an instance in one step, and three of the largest take 458 MiB. Fewer cost no thread.
    fn an_instance_with_several_of_the_largest_tables_is_lost() {
        let ends = |tables: usize| {
            Actor::start(128 * MIB, &format!("const leb = n => {{ const all = [];
                    do {{ all.push(n & 127 | (n > 127 ? 128 : 0)); n >>>= 7 }} while (n); return all }};
                const table = [0x70, 0, ...leb(10_000_000)], all = Array.from({{ length: {tables} }}, () => table).flat();
                const module = new WebAssembly.Module(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0, 4, 1 + all.length, {tables}, ...all]));
                const kept = new WebAssembly.Instance(module);
                return 'made'")).end_for_good()
        };
        for few in [ends(1), ends(2)] {
            assert!([ended("memory"), ended("\"made\"")].contains(&few), "{few:?}");
        }
        let end = ends(3);
        assert_eq!(end.outcome, "memory");
        // It depends on the machine what is over first: its pages, or its time to stop.
        assert!(matches!(end.lost, Some(Lost::OutOfMemory | Lost::DidNotStop)), "{end:?}");
    }

    fn a_table_of_values_that_needs_far_more_than_its_share_keeps_the_thread() {
        grows_far_beside_full_shares("table of values");
    }

    fn many_arrays_that_need_far_more_than_their_share_keep_the_thread() {
        grows_far_beside_full_shares("fifty arrays");
    }

    /// What V8 compiles of them is not in this range, and what it keeps for them there is.
    fn many_regular_expressions_cost_no_thread() {
        for heap in [128, 512] {
            let others = all_others(3584 - heap - 48);
            let end = Actor::start(heap * MIB, "const all = [];
                for (let n = 0;; n++) {
                    const it = new RegExp(n + 'ab'.repeat(8000) + '|x' + n);
                    for (let i = 0; i < 3; i++) it.exec('q');
                    all.push(it);
                }").end_for_good();
            assert_eq!(end.lost, None, "{heap}");
            assert!(["memory", "process-memory"].contains(&&*end.outcome), "{end:?}");
            others.into_iter().for_each(Actor::stop);
        }
    }

    /// No run waits for the isolate made ahead, and its state has 120 MiB of what the program needs. So it goes.
    fn a_state_loaded_ahead_is_not_in_the_way_of_a_program_that_stops() {
        let state = state_of("globalThis.all = Array.from({ length: 15 }, () => new Array(2 << 20).fill(null))");
        isotape_core::keep_a_spare(|_| std::process::abort());
        for _ in 0..2 {
            let run = program(200 * MIB, "return all.length").snapshot(&state);
            let run = Actor::of(run.keep_ready(KeepReady::Everything));
            assert_eq!(run.end(), ended("15"));
            run.gone();
        }
        assert!(isotape_core::has_spare());
        let nothing = |heap: usize, code: &str| Actor::of(program(heap * MIB, code).keep_ready(KeepReady::Nothing));
        let others = [1656, 1656].map(|heap| nothing(heap, "await host.go()"));
        others.iter().for_each(|other| assert!(other.waits().is_ok()));
        assert!(isotape_core::has_spare());
        let end = nothing(128, GROWS_FAR[1].1).end_for_good();
        assert_eq!(end, ended("memory"));
        assert!(!isotape_core::has_spare());
    }

    /// There is room for one of them at a time to be so far past its share, so the other one waits. A neighbour takes all but a
    /// little of its share meanwhile, and is refused nothing.
    fn programs_that_need_far_more_than_their_shares_at_once_keep_their_threads() {
        let neighbour = Actor::of(program(100 * MIB, "await host.go(); const all = [];
            for (let i = 0; i < 540; i++) all.push(new Array(16_800).fill(1.5));
            return all.length").tenant(9));
        let call = neighbour.waits().unwrap();
        let others = all_others(3584 - 148 - 2 * 304);
        // Its turn takes a few hundredths of a second, so the wait is long enough on a slow machine too.
        let array = GROWS_FAR[0].1;
        let grow = [1, 2].map(|tenant| Actor::of(program(256 * MIB, array).tenant(tenant)));
        neighbour.go(call);
        for program in grow {
            assert_eq!(program.end_for_good(), ended("memory"));
        }
        assert_eq!(neighbour.end_for_good(), ended("540"));
        others.into_iter().for_each(Actor::stop);
        assert_eq!(Actor::start(16 * MIB, "return 1").end(), ended("1"));
    }

    /// What the shares leave is enough for one of them, and it is still free while V8 collects the garbage of that one. So the
    /// others wait all the same.
    ///
    /// Not among strangers, where each has a second on the wall to stop in: V8 needs a quarter of that here on a fast machine.
    fn what_the_shares_leave_is_not_promised_to_all_that_stop() {
        let others = all_others(3584 - 256 - 3 * 176);
        let grows = format!("await host.go(); {}", GROWS_FAR[1].1);
        let maps = [1, 2, 3].map(|tenant| Actor::of(program(128 * MIB, &grows).tenant(tenant)));
        let calls = maps.each_ref().map(|map| map.waits().unwrap());
        for (map, call) in maps.iter().zip(calls) {
            map.go(call);
        }
        for map in maps {
            assert_eq!(map.end_for_good(), ended("memory"));
        }
        others.into_iter().for_each(Actor::stop);
    }

    /// The first one gets what it needs to stop, and does not stop: V8 goes on inside a call of its own code for ever. So its thread is
    /// lost, and it keeps what it has, and the turn. The next one waits in vain, finds no room, and its thread is lost too. Their
    /// neighbour still gets all of its share.
    fn whoever_does_not_stop_with_what_it_got_costs_the_next_one_its_thread_and_no_neighbour() {
        let neighbour = Actor::of(program(100 * MIB, "await host.go(); const all = [];
            for (let i = 0; i < 540; i++) all.push(new Array(16_800).fill(1.5));
            return all.length").tenant(9).among_strangers());
        let call = neighbour.waits().unwrap();
        let grows = format!("await host.go(); {}", GROWS_FAR[1].1);
        let next = Actor::of(program(128 * MIB, &grows).tenant(2).among_strangers());
        let next_call = next.waits().unwrap();
        let _others = all_others(3584 - 148 - 2 * 176);
        // The table is full, and the next number makes it grow.
        let hostile = Actor::of(program(128 * MIB, "const map = new Map();
            for (let i = 1; i <= 8_388_608; i++) map.set(-i, i);
            const endless = { length: 2 ** 53 - 1, get 0() { host.go(); return map } };
            [].forEach.call(endless, Function.prototype.call, Map.prototype.set)").tenant(1).among_strangers());
        hostile.waits().unwrap();
        // Until it has the larger table too. On a slow machine its time to stop can be over by then: it goes on all the same.
        let begun = std::time::Instant::now();
        while isotape_core::heap_range().1 < 300 * MIB {
            assert!(begun.elapsed() < Duration::from_secs(60), "it has not got the larger table");
            std::thread::yield_now();
        }
        next.go(next_call);
        neighbour.go(call);
        let lost = |why| End { outcome: "memory".to_owned(), lost: Some(why) };
        assert_eq!(next.end_for_good(), lost(Lost::OutOfMemory));
        assert_eq!(hostile.end_for_good(), lost(Lost::DidNotStop));
        assert_eq!(neighbour.end_for_good(), ended("540"));
    }

    /// What a program may need to stop is not taken from its share. These need nearly all of theirs while the others have
    /// the rest: arrays of 132 KiB, which take twice that of addresses, arrays cut short with the smallest heap, and a
    /// `Map` that has 112 MiB in the end and needs its old table of 56 beside that while it grows.
    fn who_stays_within_a_full_share_is_not_stopped() {
        for (heap, code, result) in [
            (122, "for (let i = 0; i < 620; i++) all.push(new Array(16_800).fill(1.5)); return all.length", "620"),
            (8, "cutShort(200); return all.length", "200"),
            (128, "const map = new Map(); for (let i = 0; i < 7_900_000; i++) map.set(i, i); return map.size", "7900000"),
        ] {
            let rest = 3584 - heap - 48;
            let others = [rest / 2 - 48, rest - rest / 2 - 48].map(|heap| Actor::start(heap * MIB, "await host.go()"));
            for other in &others {
                other.waits().unwrap();
            }
            let program = Actor::start(heap * MIB, &format!("{CUT_SHORT} {code}"));
            assert_eq!(program.end(), ended(result), "{heap}");
            program.gone();
            for other in others {
                other.run.cancel();
                other.gone();
            }
        }
    }

    /// Nor is a run of another tenant sent away for that.
    fn who_comes_to_the_end_of_a_share_keeps_no_run_out() {
        let _others = [2048, 1200].map(|heap| {
            let other = Actor::start(heap * MIB, "await host.go()");
            other.waits().unwrap();
            other
        });
        // 163 MiB of the 176 that its share has.
        let code = format!("{CUT_SHORT} cutShort(650); await host.go(); return 1");
        let first = Actor::of(program(128 * MIB, &code).tenant(1));
        let call = first.waits().unwrap();
        // The shares leave just enough for this one.
        assert_eq!(Actor::of(program(16 * MIB, "return 2").tenant(2)).end(), ended("2"));
        first.go(call);
        assert_eq!(first.end(), ended("1"));
    }

    /// The shares take the whole range. All programs but one use up theirs at the same time, and what they need to stop
    /// is not taken from that one.
    fn many_programs_stop_at_once_beside_a_neighbour() {
        let neighbour = Actor::start(100 * MIB, "await host.go(); const all = [];
            for (let i = 0; i < 540; i++) all.push(new Array(16_800).fill(1.5));
            return all.length");
        let call = neighbour.waits().unwrap();
        let hostile = format!("{CUT_SHORT} await host.go(); cutShort(620); for (;;) all.push(new Array(1 << 16));");
        // The neighbour takes 135 of its 148 MiB. The shares are that, 19 times 176, and 92 for the one that only waits: 3584 in all.
        let hostile = [(); 19].map(|()| Actor::start(128 * MIB, &hostile));
        let calls = hostile.each_ref().map(|program| program.waits().unwrap());
        let filler = Actor::start(44 * MIB, "await host.go()");
        filler.waits().unwrap();
        for (program, call) in hostile.iter().zip(calls) {
            program.go(call);
        }
        neighbour.go(call);
        for program in hostile {
            assert_eq!(program.end(), ended("memory"));
            program.gone();
        }
        assert_eq!(neighbour.end(), ended("540"));
        assert_eq!(Actor::start(16 * MIB, "return 1").end(), ended("1"));
    }

    /// Each array takes twice its bytes of addresses. The shares of the three take 3414 MiB, and they use up the other 170 too.
    fn programs_that_use_up_the_range_together_keep_their_threads() {
        let code = "const all = [];
            for (;;) {
                for (let i = 0; i < 20; i++) all.push(new Array(16_800).fill(1.5));
                await host.go();
            }";
        let programs = [(); 3].map(|()| Actor::start(1090 * MIB, code));
        let mut ends = [const { None }; 3];
        while ends.iter().any(Option::is_none) {
            for (program, end) in programs.iter().zip(&mut ends) {
                if end.is_none() {
                    match program.waits() {
                        Ok(call) => program.go(call),
                        Err(how) => *end = Some(how),
                    }
                }
            }
        }
        assert!(ends.iter().flatten().all(|end| *end == ended("memory")), "{ends:?}");
        programs.into_iter().for_each(Actor::gone);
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
    // The same for the largest piece that is free.
    let is_right = |largest| {
        isotape_core::heap_has_a_piece(largest) && !isotape_core::heap_has_a_piece(largest + STEP)
    };
    let seen = std::iter::repeat_with(largest_hole).take(100);
    let mut wrong = seen.take_while(|seen| !is_right(*seen)).collect::<Vec<_>>();
    assert!(wrong.len() < 100, "the largest: {:?}", wrong.pop());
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
    // V8 keeps the first 16 MiB for itself, whether they are open or not.
    let mut free_from = 16 * MIB / STEP;
    let mut largest = 0;
    for step in open_steps().into_iter().chain([(4 << 30) / STEP]) {
        largest = largest.max(step.saturating_sub(free_from));
        free_from = free_from.max(step + 1);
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
