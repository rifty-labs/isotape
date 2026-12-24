//! Setups in the real worker process, each in one of its own as the protocol asks, and programs that
//! start from what they left in another.

mod service;

use service::{Job, Outcome, Service, show};

/// Runs a setup in a process of its own.
fn prepare(setup: &Job) -> service::Ended {
    let mut service = Service::new();
    let run = service.prepare(setup);
    let ended = service.end_of(run);
    service.close().assert_quiet();
    ended
}

#[track_caller]
fn state_of(setup: &Job) -> Vec<u8> {
    match prepare(setup).outcome {
        Outcome::Environment(state) => state,
        other => panic!("{}: {other:?}", setup.code),
    }
}

#[track_caller]
fn state(code: &str) -> Vec<u8> {
    state_of(&Job::new(code))
}

/// The value of a program that starts from this state in another process.
#[track_caller]
fn value_from(state: &[u8], code: &str) -> String {
    let mut service = Service::new();
    let environment = service.environment(state);
    let ended = service.run(&Job {
        environment,
        ..Job::new(code)
    });
    service.close().assert_quiet();
    match ended.outcome {
        Outcome::Ok(value) => show(&value),
        other => panic!("{code}: {other:?}"),
    }
}

#[track_caller]
fn assert_cannot_be_kept(source: &str, expected: &str) {
    match prepare(&Job::new(source)).outcome {
        Outcome::CannotBeKept(why) => assert!(why.starts_with(expected), "{source}: {why}"),
        other => panic!("{source}: {other:?}"),
    }
}

/// A setup is trusted, but it can go wrong like a program: it has the same bound outside the heap.
#[test]
fn a_setup_that_holds_too_much_outside_the_heap_is_stopped() {
    let ended = prepare(&Job {
        heap_mib: 1024,
        ..Job::new(
            "const kept = [], text = 'a b '.repeat(1 << 20), words = new Intl.Segmenter('en');
             while (true) kept.push(words.segment(text))",
        )
    });
    ended.assert_limit("memory");
}

/// V8 writes this state into a buffer that doubles, to 512 MiB, and needs about as much again as the
/// objects to load them. Neither is an act of the setup or of a program.
#[test]
fn what_storing_and_loading_a_state_takes_counts_for_nobody() {
    let large = |code, environment| Job {
        environment,
        heap_mib: 1024,
        buffers_mib: 1000,
        ..Job::new(code)
    };
    for (code, left) in [
        ("globalThis.left = new Uint8Array(300 << 20)", "314572800"),
        (
            "globalThis.left = []; for (let i = 0; i < 6e6; i++) left.push({ a: i, b: { c: i } })",
            "6000000",
        ),
    ] {
        let state = state_of(&large(code, 0));
        let mut service = Service::new();
        let environment = service.environment(&state);
        drop(state);
        let ended = service.run(&large("export default left.length", environment));
        ended.assert_value(left);
        service.close().assert_quiet();
    }
}

/// Not counting ends with the loading, before the first line of the program: what it makes V8 take then is
/// its own, also through a function and into an array that the setup left.
#[test]
fn a_program_pays_for_what_it_does_with_a_state() {
    let state = state(
        "globalThis.kept = []
         globalThis.hold = (text, words) => { while (true) kept.push(words.segment(text)) }",
    );
    let mut service = Service::new();
    let environment = service.environment(&state);
    let ended = service.run(&Job {
        environment,
        heap_mib: 1024,
        ..Job::new("hold('a b '.repeat(1 << 20), new Intl.Segmenter('en'))")
    });
    ended.assert_limit("memory");
    // It was stopped, not lost: the process goes on.
    let next = service.run(&Job {
        environment,
        ..Job::new("export default kept.length")
    });
    next.assert_value("0");
    service.close().assert_quiet();
}

#[test]
fn programs_in_other_processes_start_from_a_state() {
    let state = state_of(&Job {
        modules: &[("math", "export const double = (n) => n * 2")],
        ..Job::new(
            "import { double } from 'math'; globalThis.six = double(3); globalThis.count = 0",
        )
    });
    let mut service = Service::new();
    let environment = service.environment(&state);
    let job = |code| Job {
        environment,
        ..Job::new(code)
    };
    for _ in 0..3 {
        let ended = service.run(&job("export default [six, ++count]"));
        ended.assert_value("[6,1]");
    }
    // Another state, and none, beside it.
    let other = service.environment(&self::state("globalThis.six = 'other'"));
    let run = service.start(&job("export default six"));
    let beside = service.start(&Job {
        environment: other,
        ..Job::new("export default six")
    });
    let without = service.start(&Job::new("export default typeof six"));
    service.end_of(run).assert_value("6");
    service.end_of(beside).assert_value("\"other\"");
    service.end_of(without).assert_value("\"undefined\"");
    // A run that has started keeps its own.
    let run = service.start(&job("await 0; export default six"));
    service.release(environment);
    service.end_of(run).assert_value("6");
    service.close().assert_quiet();
}

#[test]
fn a_state_is_gone_once_it_is_released() {
    let mut service = Service::new();
    let environment = service.environment(&state(""));
    service.release(environment);
    service.start(&Job {
        environment,
        ..Job::new("export default 1")
    });
    service.end().assert_said(1, "unknown-object");
}

#[test]
fn what_is_not_a_state_ends_the_process_before_v8_sees_it() {
    let mut damaged = state("");
    damaged[8] ^= 1;
    for bytes in [&damaged[..], &damaged[..40], b"isotape", b""] {
        let mut service = Service::new();
        service.environment(bytes);
        service
            .end()
            .assert_said(1, "not stored by this build of isotape");
    }
}

/// Otherwise something of a program could get into the state every later program starts from.
#[test]
fn a_setup_shares_its_process_with_nothing() {
    let why = "out-of-order: a setup shares its process with nothing";
    let long = Job::new("await new Promise((resolve) => setTimeout(resolve, 1e6))");
    let before: [&dyn Fn(&mut Service); 3] = [
        &|service| _ = service.text("export default 1"),
        &|service| _ = service.start(&Job::new("export default 1")),
        &|service| _ = service.prepare(&long),
    ];
    for before in before {
        let mut service = Service::new();
        before(&mut service);
        service.prepare(&long);
        service.end().assert_said(1, why);
    }
    // Nor does anything come after it.
    let mut service = Service::new();
    service.prepare(&long);
    service.text("export default 1");
    service.end().assert_said(1, why);
    // One that comes in several parts is still one.
    let mut service = Service::new();
    let modules = [("large", &*" ".repeat(200_000))];
    let run = service.prepare(&Job {
        modules: &modules,
        ..Job::new("")
    });
    let ended = service.end_of(run);
    assert!(
        matches!(ended.outcome, Outcome::Environment(_)),
        "{ended:?}"
    );
}

#[test]
fn a_setup_that_does_not_end_can_be_cancelled() {
    for code in [
        "for (;;);",
        "await new Promise((resolve) => setTimeout(resolve, 1e6))",
        "for (;;) isotape.write('stdout', 'x'.repeat(1000))",
    ] {
        let mut service = Service::new();
        let run = service.prepare(&Job::new(code));
        service.cancel(run);
        assert_eq!(service.end_of(run).outcome, Outcome::Cancelled);
        service.close().assert_quiet();
    }
}

#[test]
fn a_setup_that_prints_without_end_reaches_its_time_and_its_output_is_cut() {
    let ended = prepare(&Job {
        // Not wall time: on a busy machine that could be over before all of this is printed.
        cpu_ms: 300,
        ..Job::new("for (;;) isotape.write('stdout', 'x'.repeat(100_000))")
    });
    ended.assert_limit("cpu");
    assert!(ended.truncated);
    assert_eq!(ended.stdout.len(), 1 << 20);
}

/// V8 stores these without a word, and a program that uses one would end its process.
#[test]
fn objects_that_v8_would_store_empty_are_refused() {
    for source in [
        "new Intl.PluralRules('en')",
        "new Intl.DisplayNames('en', { type: 'region' })",
        "new Intl.Segmenter('en').segment('a b')",
        "new Intl.Segmenter('en').segment('a b')[Symbol.iterator]()",
        // Out of reach of any walk from the globals.
        "((hidden) => () => hidden.select(1))(new (class Mine extends Intl.PluralRules {})())",
    ] {
        assert_cannot_be_kept(
            &format!("globalThis.kept = {source}"),
            "It looks as if the setup left an `Intl.PluralRules`, an `Intl.DisplayNames` or segments",
        );
        // Used and dropped, they do no harm.
        state(&format!("(() => {{ {source} }})()"));
    }
}

/// The check errs on the safe side, and its text says that it may.
#[test]
fn data_with_the_bytes_of_an_empty_object_is_refused_and_named() {
    for source in [
        r"'\x01\x07\x39\x10\x60\0\0\0\0'.repeat(2)",
        "new Uint8Array([1, 7, 0x39, 0x10, 0x60, 0, 0, 0, 0])",
    ] {
        match prepare(&Job::new(&format!("globalThis.kept = {source}"))).outcome {
            Outcome::CannotBeKept(why) => assert!(
                why.starts_with("It looks as if ")
                    && why.contains("such as a string or an `ArrayBuffer`"),
                "{source}: {why}"
            ),
            other => panic!("{source}: {other:?}"),
        }
    }
    // One byte less is no reason.
    state("globalThis.kept = new Uint8Array([1, 7, 0x39, 0x10, 0x60, 0, 0, 0, 1])");
}

#[test]
fn when_v8_ends_the_process_its_last_line_says_what_the_cause_may_be() {
    for source in [
        "globalThis.kept = new Intl.NumberFormat('en')",
        "globalThis.kept = new Intl.DateTimeFormat('en')",
        "globalThis.kept = new Intl.Collator('en')",
        "globalThis.kept = new Intl.Locale('en')",
        "globalThis.kept = new Intl.ListFormat('en')",
        "globalThis.kept = new Intl.RelativeTimeFormat('en')",
        "globalThis.kept = new Intl.DurationFormat('en')",
        "globalThis.kept = new Intl.Segmenter('en')",
        "globalThis.kept = new FinalizationRegistry(() => {}); kept.register({}, 1)",
        "globalThis.kept = new ArrayBuffer(0, { maxByteLength: 2 ** 32 })",
    ] {
        let mut service = Service::new();
        let run = service.prepare(&Job::new(source));
        assert!(service.end_of_if_alive(run).is_none(), "{source}");
        service.end().assert_said(
            1,
            "V8 cannot keep what the setup left. The usual cause is an `Intl` object",
        );
    }
}

const RESIZABLE: &str = "The setup left a resizable `ArrayBuffer`. ";

/// V8 forgets where the memory of a view is that is out of bounds when it stores it. Once a program made the buffer
/// larger again, the view was at address 0, and the program chose where it wrote.
#[test]
fn a_resizable_buffer_that_the_setup_left_is_refused_by_name() {
    for source in [
        "globalThis.b = new ArrayBuffer(8192, { maxByteLength: 1 << 20 }); globalThis.t = new Uint8Array(b, 4096); b.resize(1024)",
        "globalThis.b = new ArrayBuffer(8192, { maxByteLength: 1 << 30 }); globalThis.f = new Uint8Array(b, 4096, 100); b.resize(1024)",
        "globalThis.b = new ArrayBuffer(65536, { maxByteLength: 2 ** 32 - 1 }); globalThis.t = new Uint8Array(b, 4); b.resize(0)",
        "const b = new ArrayBuffer(4, { maxByteLength: 8 }), t = new Uint8Array(b, 2); b.resize(0);
         globalThis.put = () => { b.resize(8); t[0] = 1 }",
        // Also where V8 does it right: nobody could tell the one from the other for sure.
        "globalThis.d = new DataView(new ArrayBuffer(8, { maxByteLength: 16 }), 4)",
        "globalThis.b = new ArrayBuffer(8, { maxByteLength: 16 })",
        "globalThis.b = new ArrayBuffer(0, { maxByteLength: 0 })",
        "globalThis.b = new (class extends ArrayBuffer {})(0, { maxByteLength: 1 })",
        "globalThis.b = new ArrayBuffer(8, { maxByteLength: 16 }).transfer(4)",
        "globalThis.w = new WeakMap(); globalThis.o = {}; w.set(o, new ArrayBuffer(8, { maxByteLength: 16 }))",
    ] {
        assert_cannot_be_kept(source, RESIZABLE);
    }
}

/// Only what is left counts: a setup may use them.
#[test]
fn a_setup_may_use_resizable_buffers() {
    for (setup, program, expected) in [
        (
            "for (let i = 0; i < 300; i++) new Uint8Array(new ArrayBuffer(8, { maxByteLength: 16 }), 4).buffer.resize(1)",
            "1",
            "1",
        ),
        (
            "const b = new ArrayBuffer(4, { maxByteLength: 8 }); new Uint8Array(b).fill(7); b.resize(6);
             globalThis.b = b.transferToFixedLength()",
            "[b.resizable, ...new Uint8Array(b)]",
            "[false,7,7,7,7,0,0]",
        ),
        // This one is empty for good.
        (
            "globalThis.b = new ArrayBuffer(8, { maxByteLength: 16 }); globalThis.t = new Uint8Array(b, 4); b.transfer()",
            "[b.detached, t.length, t.byteOffset, t[0] ?? 'none', (() => { try { b.resize(8) } catch (e) { return e.name } })()]",
            r#"[true,0,0,"none","TypeError"]"#,
        ),
    ] {
        let from = state(setup);
        assert_eq!(
            value_from(&from, &format!("export default {program}")),
            expected,
            "{setup}"
        );
    }
}

/// Buffers and views of all kinds, and steps with them that chance picks. `left` says what they are now.
const BUFFERS: &str = r#"
const KINDS = [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Float16Array, Int32Array, Uint32Array,
  Float32Array, Float64Array, BigInt64Array, BigUint64Array, DataView];
let seed = SEED;
const below = (most) => {
  seed = (seed + 0x6d2b79f5) | 0;
  let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
  t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
  return ((t ^ (t >>> 14)) >>> 0) % most;
};
const pick = (all) => all[below(all.length)];
let buffers = [new ArrayBuffer(64)], views = [new Uint8Array(buffers[0])];
const errors = [];
const steps = [
  () => buffers.push(new ArrayBuffer(below(20) * 8)),
  () => buffers.push(new ArrayBuffer(below(100), { maxByteLength: 100 + below(9000) })),
  () => pick(buffers).resize(below(9000)),
  () => pick(buffers).resize(below(60)),
  () => buffers.push(below(2) ? pick(buffers).transfer() : pick(buffers).transfer(below(200))),
  () => buffers.push(pick(buffers).transferToFixedLength()),
  () => buffers.push(pick(buffers).slice(below(20))),
  () => views.push(pick(views).subarray(below(4), below(30))),
  () => pick(views).fill(below(256)),
  () => pick(views).set(pick(views)),
  ...Array(5).fill(() => {
    const kind = pick(KINDS), at = below(9) * 8;
    views.push(below(2) ? new kind(pick(buffers), at) : new kind(pick(buffers), at, below(9)));
  }),
  ...Array(5).fill(() => {
    const view = pick(views), value = below(1 << 30), at = below(40);
    if (view instanceof DataView) view.setUint8(at, value);
    else view[at] = typeof (view[0] ?? 0) === "bigint" ? BigInt(value) : value;
  }),
];
const go = (count) => {
  for (let i = 0; i < count; i++) try { pick(steps)() } catch (error) { errors.push(`${i} ${error.name}`) }
};
const look = (get) => { try { return String(get()) } catch (error) { return error.name } };
const left = () => [errors.join(), ...buffers.map((buffer) => look(() =>
  [buffer.byteLength, buffer.maxByteLength, buffer.resizable, buffer.detached, buffer.detached || new Uint8Array(buffer)],
)), ...views.map((view) => [view.constructor.name, buffers.indexOf(view.buffer), look(() => view.byteOffset),
  look(() => view.byteLength), look(() => view.length), look(() => view.getUint8?.(3) ?? view.join())].join())].join("\n");
const canStay = (buffer) => !buffer.resizable || buffer.detached;
const forget = () => {
  buffers = buffers.filter(canStay);
  views = views.filter((view) => canStay(view.buffer));
};
"#;

/// What a program finds of buffers and views, and can do with them, is what it would have found without a state.
#[test]
fn buffers_and_views_in_a_state_are_as_in_a_program_that_made_them_itself() {
    for seed in 1..=12 {
        let common = BUFFERS.replace("SEED", &seed.to_string());
        let setup = format!("{common} go(600); forget();");
        let program = "go(600); export default left()";
        let from = state(&format!(
            "{setup} globalThis.go = go; globalThis.left = left;"
        ));
        let mut service = Service::new();
        let alone = service.run(&Job::new(&format!("{setup} {program}")));
        service.close().assert_quiet();
        let Outcome::Ok(alone) = alone.outcome else {
            panic!("{seed}: {alone:?}");
        };
        let alone = show(&alone);
        // It is about something: there are views of all kinds, some of them with bytes.
        assert!(
            alone.contains("BigUint64Array,") && alone.len() > 10_000,
            "{seed}: {alone}"
        );
        assert_eq!(value_from(&from, program), alone, "seed {seed}");

        // Whatever the views, one buffer that can still change its size is too much.
        let one = "do { go(1); forget(); buffers.push(new ArrayBuffer(100, { maxByteLength: 9000 })); go(40) }
                   while (buffers.every(canStay)); globalThis.kept = [buffers, views]";
        assert_cannot_be_kept(&format!("{setup} {one}"), RESIZABLE);
    }
}

/// V8 would end the process without a word.
#[test]
fn a_state_too_large_to_be_stored_is_refused() {
    let large = |code| Job {
        heap_mib: 1024,
        buffers_mib: 3000,
        ..Job::new(code)
    };
    for (code, expected) in [
        (
            "globalThis.b = new Uint8Array(1030 << 20)",
            "The setup left 0 MiB of objects and 1030 MiB in ArrayBuffers. ",
        ),
        (
            "globalThis.s = Array.from({ length: 9 }, (_, i) => new Array(8 << 20).fill(i + 0.5))",
            "The setup left 576 MiB of objects and 0 MiB in ArrayBuffers. ",
        ),
    ] {
        let ended = prepare(&large(code));
        match ended.outcome {
            Outcome::CannotBeKept(why) => assert!(why.starts_with(expected), "{why}"),
            other => panic!("{other:?}"),
        }
    }
    // What is garbage does not count.
    state_of(&large(
        "for (let i = 0; i < 3; i++) new Uint8Array(500 << 20)",
    ));
}

/// What the documentation says a state keeps.
#[test]
fn what_a_state_keeps() {
    for (setup, program, expected) in [
        (
            "globalThis.f = (1234.5).toLocaleString('de')",
            "[f, (1234.5).toLocaleString('de')]",
            r#"["1.234,5","1.234,5"]"#,
        ),
        (
            "globalThis.o = {}; globalThis.w = new WeakMap([[o, 1]]); globalThis.r = new WeakRef(o)",
            "[w.get(o), r.deref() === o]",
            "[1,true]",
        ),
        (
            "globalThis.o = {}; globalThis.f = new FinalizationRegistry(() => {}); f.register(o, 1, o)",
            "f.unregister(o)",
            "true",
        ),
        (
            "globalThis.p = new Promise((resolve) => { globalThis.r = resolve }); globalThis.f = (async () => (await p) + 1)()",
            "(r(5), await f)",
            "6",
        ),
        (
            "globalThis.f = Promise.reject(new Error('x')); f.catch(() => {})",
            "await f.catch((error) => error.message)",
            r#""x""#,
        ),
        (
            "globalThis.f = (function* () { yield 1; yield 2 })(); f.next()",
            "f.next().value",
            "2",
        ),
        ("globalThis.f = new Proxy({}, { get: () => 7 })", "f.x", "7"),
        (
            "globalThis.f = new (class { #x = 4; get x() { return this.#x } })()",
            "f.x",
            "4",
        ),
        (
            "globalThis.s = Symbol.for('q')",
            "s === Symbol.for('q')",
            "true",
        ),
        (
            "globalThis.b = new Uint8Array([1, 2, 3]); globalThis.d = new DataView(b.buffer)",
            "(b[1] = 9, d.getUint8(1))",
            "9",
        ),
        (
            "globalThis.f = /(?<n>b)/d; for (let i = 0; i < 1e5; i++) f.test('ab')",
            "f.exec('ab').groups.n",
            r#""b""#,
        ),
        (
            "globalThis.f = new Function('stdlib', '\"use asm\"; function add(a, b) { a = a | 0; b = b | 0; return (a + b) | 0 } return add')(globalThis)",
            "f(1, 2)",
            "3",
        ),
        (
            "globalThis.f = function where() { return new Error('x') }(); ",
            "[f.message, f.stack.includes('where (setup.js')]",
            r#"["x",true]"#,
        ),
        (
            "Object.freeze(Object.prototype); Object.freeze(Array.prototype); Object.freeze(Promise.prototype)",
            "Object.isFrozen(Object.prototype)",
            "true",
        ),
    ] {
        let from = state(setup);
        assert_eq!(
            value_from(&from, &format!("export default {program}")),
            expected,
            "{setup}"
        );
    }
}

const LATE: [(&str, &str); 10] = [
    ("globalThis", "SharedArrayBuffer"),
    ("globalThis", "Temporal"),
    ("globalThis", "WebAssembly"),
    ("Date.prototype", "toTemporalInstant"),
    ("Error", "stackTraceLimit"),
    ("Iterator", "concat"),
    ("Iterator", "zip"),
    ("Iterator", "zipKeyed"),
    ("Iterator.prototype", "includes"),
    ("Iterator.prototype", "join"),
];

/// V8 works out the address of a `DataView` when it loads it, also if it has not got the address of its buffer yet.
/// Cold code looks into the buffer and works. Hot code and `TextDecoder` go by the address.
#[test]
fn a_data_view_points_into_its_buffer_however_they_are_kept() {
    let make = "const buffer = new ArrayBuffer(64), view = new DataView(buffer, 8); view.setUint32(0, 0x61626364);";
    for keep in [
        "globalThis.at = { buffer, view }",
        "globalThis.at = { view, buffer }",
        "globalThis.buffer = buffer; globalThis.at = { get view() { return buffer.byteLength && view } }",
        "class Reader { constructor() { this.buffer = buffer; this.view = view } } globalThis.at = new Reader()",
        "globalThis.at = { buffer, view, other: new DataView(buffer, 4), bytes: new Uint8Array(buffer) }",
        "globalThis.at = new Map([['buffer', buffer], ['view', view]]); at.view = view",
        "globalThis.at = { list: [buffer, [buffer, view]], get view() { return this.list[1][1] } }",
    ] {
        let state = state(&format!("{make} {keep}"));
        let hot = "const read = (view) => { let sum = 0; for (let i = 0; i < 1000; i++) sum += view.getUint8(i & 3); return sum };
             let sum = 0;
             for (let i = 0; i < 3000; i++) sum += read(at.view);
             export default sum";
        assert_eq!(value_from(&state, hot), "295500000", "{keep}");
        let whole = "const text = new TextDecoder().decode(at.view); export default [text.slice(0, 4), text.length]";
        assert_eq!(value_from(&state, whole), "[\"abcd\",56]", "{keep}");
    }
}

/// All kinds of views at once, each kept in several ways. Every byte says where in its buffer it is, and the buffers
/// do not have what the views point to in common: `slice` goes by the buffer.
#[test]
fn every_kind_of_view_reads_and_writes_its_own_buffer() {
    let state = state(
        "const kinds = [DataView, Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array,
           Uint32Array, Float16Array, Float32Array, Float64Array, BigInt64Array, BigUint64Array];
         // A copy, which no view has seen: V8 treats the only view of a buffer in its own way.
         const fresh = () => Uint8Array.from({ length: 64 }, (_, at) => at + 1).buffer.slice(0);
         const views = [], byBuffer = new WeakMap(), readers = [];
         for (const Kind of kinds) for (const [offset, bytes] of [[0, 64], [8, 56], [16, 8], [64, 0]]) {
           const make = (buffer) => new Kind(buffer, offset, bytes / (Kind.BYTES_PER_ELEMENT ?? 1));
           const only = make(fresh()), first = make(fresh()), kept = fresh(), closed = make(fresh());
           byBuffer.set(kept, make(kept));
           views.push(only, first, make(first.buffer), { buffer: kept });
           readers.push(() => closed);
           if (Kind !== DataView) {
             const buffer = fresh();
             buffer.view = make(buffer);
             views.push({ owner: buffer });
           }
         }
         // These have a buffer that nobody has asked for.
         const small = kinds.slice(1).map((Kind) => new Kind(8 / Kind.BYTES_PER_ELEMENT));
         globalThis.all = () => [...views.map((view) => view.owner?.view ??
           (ArrayBuffer.isView(view) ? view : byBuffer.get(view.buffer))), ...readers.map((read) => read())];
         globalThis.small = small;",
    );
    let program = "const wrong = [];
         const hot = (view, body) => { for (let i = 0; i < 3000; i++) body(view) };
         const accessors = () => [(view) => view.getUint8(0), (view) => view.setUint8(0, 77)];
         const elements = () => [(view) => view[0], (view) => { view[0] = view[1] ?? view[0] }];
         const views = all();
         for (const [at, view] of views.entries()) {
           const name = `${at} ${view.constructor.name} ${view.byteOffset} ${view.byteLength}`;
           // The decoder goes by the address in the view.
           const seen = new TextDecoder().decode(view);
           const due = Array.from({ length: view.byteLength }, (_, i) => String.fromCharCode(view.byteOffset + i + 1));
           if (seen !== due.join('')) wrong.push(`${name} decodes`);
         }
         for (const [at, view] of views.entries()) {
           if (!view.byteLength) continue;
           const name = `${at} ${view.constructor.name} ${view.byteOffset} ${view.byteLength}`;
           const size = view.BYTES_PER_ELEMENT ?? 1;
           const from = () => new Uint8Array(view.buffer.slice(view.byteOffset, view.byteOffset + 2 * size)).join();
           const [read, write] = view instanceof DataView ? accessors() : elements();
           hot(view, read);
           const before = from();
           hot(view, write);
           const second = before.split(',').slice(size);
           const due = view instanceof DataView ? `77,${second}` : view.length > 1 ? `${second},${second}` : before;
           if (from() !== due) wrong.push(`${name} writes ${before} ${from()}`);
         }
         for (const view of small) {
           const one = typeof view[0] === 'bigint' ? 1n : 1;
           hot(view, (view) => { view[0] = one });
           if (!new Uint8Array(view.buffer.slice(0)).some(Boolean)) wrong.push(`small ${view.constructor.name}`);
         }
         export default [views.length, wrong]";
    // 13 kinds in 4 places, each in 5 ways, and but for `DataView` in a sixth.
    assert_eq!(value_from(&state, program), "[308,[]]");
}

/// V8 compiles code that does not look whether the buffer is still there, and has to throw it away when a program
/// transfers one. That goes for views it loaded, and for those a program makes, also for the only view of a buffer.
#[test]
fn hot_code_notices_that_a_buffer_was_transferred() {
    for (view, bytes) in [
        ("buffer", "buffer"),
        ("buffer", "other"),
        ("other", "buffer"),
    ] {
        let make = format!(
            "const buffer = new ArrayBuffer(64), other = new ArrayBuffer(64);
             globalThis.at = {{ buffer, other, view: new DataView({view}, 8), bytes: new Uint8Array({bytes}, 8) }}"
        );
        let hot = "const read = ({ view }) => { let sum = 0; for (let i = 0; i < 1000; i++) sum += view.getUint8(i & 3); return sum };
             const write = ({ bytes }) => { for (let i = 0; i < 1000; i++) bytes[i & 3] = 9; return bytes[0] };
             const all = [];
             // The second time V8 compiles them after a transfer.
             for (const at of [globalThis.at, make()]) {
               for (let i = 0; i < 3000; i++) { read(at); write(at) }
               all.push(at.view.byteLength, write(at));
               at.buffer.transfer();
               let threw;
               try { read(at) } catch (error) { threw = error.name }
               all.push(threw ?? 'reads', write(at) ?? 'gone', at.bytes.length);
             }
             export default all";
        let shows = match (view, bytes) {
            ("buffer", "buffer") => "\"TypeError\",\"gone\",0",
            ("buffer", _) => "\"TypeError\",9,56",
            _ => "\"reads\",\"gone\",0",
        };
        let expected = format!("[56,9,{shows},56,9,{shows}]");
        let again = format!(
            "const make = () => {{ {}; return at }};",
            make.replace("globalThis.at", "const at")
        );
        let loaded = value_from(&state(&make), &format!("{again}\n{hot}"));
        assert_eq!(loaded, expected, "{view} {bytes}");
        let own = format!("{again}\nglobalThis.at = make();\n{hot}");
        assert_eq!(value_from(&state("1"), &own), expected, "{view} {bytes}");
    }
}

/// If the buffer itself leads to the view, V8 gets there before it has the address. Where a prototype or a class leads
/// there it has not even got the buffer, and reads the start of its heap instead. Without `ptrcomp` nothing is there and
/// the process ends; a worker of that kind runs nothing so far.
#[test]
fn a_data_view_that_its_own_buffer_leads_to_is_refused_by_name() {
    let expected = "An `ArrayBuffer` that the setup left leads to a `DataView` of itself";
    for source in [
        "const b = new ArrayBuffer(8); b.view = new DataView(b); globalThis.b = b",
        "const b = new ArrayBuffer(8); b.any = { deep: [new Map([[1, new DataView(b, 4)]])] }; globalThis.b = b",
        "const b = new ArrayBuffer(8); Object.setPrototypeOf(b, { view: new DataView(b) }); globalThis.b = b",
        "class Own extends ArrayBuffer { view = new DataView(this, 1) } globalThis.b = new Own(8)",
        "const b = new ArrayBuffer(8), view = new DataView(b, 1); b.read = () => view.getInt8(0); globalThis.b = b",
    ] {
        assert_cannot_be_kept(source, expected);
    }
    // These do not lead to it, or there is nothing to point to.
    for source in [
        "const b = new ArrayBuffer(8); b.name = 'b'; globalThis.at = { b, view: new DataView(b) }",
        "const b = new ArrayBuffer(8); b.bytes = new Uint8Array(b, 1); globalThis.at = { b }",
        "const b = new ArrayBuffer(8); globalThis.view = new DataView(b, 1); b.view = view; b.transfer(); globalThis.b = b",
        "const b = new ArrayBuffer(8); globalThis.bytes = new Uint8Array(b, 1); b.transfer()",
        "globalThis.none = [new DataView(new ArrayBuffer(0)), new Uint8Array(new ArrayBuffer(0)), new Uint8Array(0)]",
        "const b = new ArrayBuffer(8); b.view = new DataView(b, 1)",
    ] {
        state(source);
    }
}

/// V8 would add its own next to them, for a program to find once it deletes these, or end the process.
#[test]
fn a_setup_that_assigns_to_a_name_v8_adds_later_is_refused_by_name() {
    for (holder, name) in LATE {
        let shown = match holder {
            "globalThis" => name.to_owned(),
            _ => format!("{holder}.{name}"),
        };
        for source in [
            format!("{holder}.{name} = 1"),
            format!("{holder}.{name} = class {{}}"),
            format!("Object.defineProperty({holder}, '{name}', {{ get() {{}} }})"),
            // It cannot hide it either.
            format!(
                "{holder}.{name} = 1; globalThis.Iterator = globalThis.Date = globalThis.Error = class {{}};
                 Reflect.getOwnPropertyDescriptor = Reflect.isExtensible = () => undefined;
                 Array.prototype[Symbol.iterator] = String.prototype.split = null;"
            ),
        ] {
            assert_cannot_be_kept(&source, &format!("The setup assigned to `{shown}`."));
        }
        // Taken back, it is as it was.
        if name != "stackTraceLimit" {
            state(&format!("{holder}.{name} = 1; delete {holder}.{name}"));
        }
    }
    state(
        "const limit = Error.stackTraceLimit; Error.stackTraceLimit = 0; Error.stackTraceLimit = limit",
    );
}

/// This one is there during the setup, so there is more to change about it.
#[test]
fn a_setup_that_changes_the_stack_trace_limit_in_any_way_is_refused() {
    assert_cannot_be_kept(
        "delete Error.stackTraceLimit",
        "The setup deleted `Error.stackTraceLimit`.",
    );
    for change in [
        "{ writable: false }",
        "{ enumerable: false }",
        "{ configurable: false }",
        "{ get: () => 10 }",
    ] {
        assert_cannot_be_kept(
            &format!("Object.defineProperty(Error, 'stackTraceLimit', {change})"),
            "The setup assigned to `Error.stackTraceLimit`.",
        );
    }
    // Nothing on `Object.prototype` makes it look as before.
    for pollute in [
        "Object.assign(Object.prototype, { value: 10, writable: true })",
        "Object.defineProperty(Object.prototype, 'value', { get() { throw 1 } })",
    ] {
        assert_cannot_be_kept(
            &format!(
                "Object.defineProperty(Error, 'stackTraceLimit', {{ get: () => 99 }}); {pollute}"
            ),
            "The setup assigned to `Error.stackTraceLimit`.",
        );
    }
}

#[test]
fn a_setup_that_freezes_what_v8_adds_to_is_refused_by_name() {
    for holder in [
        "globalThis",
        "Date.prototype",
        "Error",
        "Iterator",
        "Iterator.prototype",
    ] {
        for how in ["freeze", "seal", "preventExtensions"] {
            assert_cannot_be_kept(
                &format!("Object.{how}({holder})"),
                &format!("The setup froze or sealed `{holder}`."),
            );
        }
    }
}

#[test]
fn a_setup_with_timers_still_waiting_is_refused() {
    let source = "setTimeout(() => {}, 1000); setInterval(() => {}, 1000)";
    assert_cannot_be_kept(source, "The setup left timers that are still waiting: 2.");
    state("clearTimeout(setTimeout(() => {}, 1000))");
}

/// V8 ends the process over one, and does not say why.
#[test]
fn a_setup_with_an_import_that_has_not_finished_is_refused_by_name() {
    let setup = |code, module| {
        prepare(&Job {
            modules: &[("slow", module), ("around", "import 'slow'")],
            ..Job::new(code)
        })
        .outcome
    };
    let never = "await new Promise((resolve) => { globalThis.resolve = resolve })";
    for (code, name) in [
        ("globalThis.p = import('slow')", "slow"),
        ("import('slow')", "slow"),
        ("import('around')", "around"),
    ] {
        match setup(code, never) {
            Outcome::CannotBeKept(why) => assert!(
                why.starts_with(&format!(
                    "The setup left an `import()` of \"{name}\" that has not finished. "
                )),
                "{why}"
            ),
            other => panic!("{code}: {other:?}"),
        }
    }
    // These have finished, though nobody waited for them.
    for module in ["await 0; await 0", "throw 1"] {
        let left = setup("globalThis.p = import('slow'); p.catch(() => {})", module);
        assert!(
            matches!(left, Outcome::Environment(_)),
            "{module}: {left:?}"
        );
    }
}
