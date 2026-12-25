//! "What a program finds" in docs/api.md, sentence by sentence. Hostile use of it is in the tests of
//! `isotape-worker`.

mod common;

use common::{program, run, small, try_run};
use isotape_core::Limits;

/// What `console.log(…)` writes for these arguments, without the end of the line.
#[track_caller]
fn assert_log(arguments: &str, expected: &str) {
    let ended = run(&format!(
        "const log = (...args) => console.log(...args); {arguments}; export default 1"
    ));
    ended.assert_value("1");
    let said = String::from_utf8(ended.stdout).unwrap();
    assert_eq!(said, format!("{expected}\n"), "{arguments}");
}

#[test]
fn the_globals_are_there_and_hidden_from_a_loop() {
    run(
        "export default ['isotape', 'console', 'setTimeout', 'setInterval', 'clearTimeout',
           'clearInterval', 'queueMicrotask', 'performance', 'crypto', 'TextEncoder', 'TextDecoder']
           .filter((name) => !(name in globalThis) || typeof globalThis[name] === 'undefined')
           .concat(Object.keys(globalThis))",
    )
    .assert_value("[]");
    run("export default [Object.keys(isotape), Object.keys(console), Object.keys(crypto),
           Object.keys(performance), setTimeout.name, setTimeout.length, isotape.write.name]")
    .assert_value(
        r#"[["write","onUnhandledRejection","onMissingImport"],["log","info","debug","warn","error"],["getRandomValues"],["now","timeOrigin"],"setTimeout",1,"write"]"#,
    );
    run(
        "export default ['require', 'process', 'Buffer', 'fetch', 'URL']
           .filter((name) => name in globalThis)",
    )
    .assert_value("[]");
}

/// Each is made at its first use, so these come before any.
#[test]
fn a_global_can_be_replaced_and_deleted_before_its_first_use() {
    run(
        "globalThis.console = 'mine'; setTimeout = 5; delete globalThis.crypto;
         Object.defineProperty(globalThis, 'performance', { value: 7 });
         export default [console, setTimeout, typeof crypto, performance]",
    )
    .assert_value(r#"["mine",5,"undefined",7]"#);
    run(
        "(0, eval)('var isotape = 3; function queueMicrotask() { return 4 }');
         export default [isotape, queueMicrotask(), console === console]",
    )
    .assert_value("[3,4,true]");
}

/// The two that are inside a function of ours, before and after their first use.
#[test]
fn json_can_be_replaced_frozen_and_looked_at_like_the_rest() {
    for first in ["", "JSON.parse('1'); JSON.stringify(1);"] {
        for (code, expected) in [
            (
                "globalThis.JSON = { parse: () => 'mine' }; export default [JSON.parse('1'), typeof JSON.stringify]",
                r#"["mine","undefined"]"#,
            ),
            (
                "const { stringify } = JSON; JSON.stringify = (x) => 'mine ' + stringify(x); export default JSON.stringify(1)",
                r#""mine 1""#,
            ),
            (
                "Object.freeze(JSON); try { JSON.parse = 1 } catch {} export default JSON.parse(JSON.stringify([1]))",
                "[1]",
            ),
            (
                "const { value, ...flags } = Object.getOwnPropertyDescriptor(JSON, 'parse');
                 export default [value('2'), value === JSON.parse, flags]",
                r#"[2,true,{"writable":true,"enumerable":false,"configurable":true}]"#,
            ),
            (
                "delete JSON.parse; export default [typeof JSON.parse, JSON.stringify(1)]",
                r#"["undefined","1"]"#,
            ),
        ] {
            run(&format!("{first} {code}")).assert_value(expected);
        }
        // The same refusal whether they are made or not.
        for code in [
            "export default JSON",
            "Object.freeze(JSON); export default JSON",
        ] {
            run(&format!("{first} {code}")).assert_error(
                "TypeError: `parse` is not enumerable. Only ordinary properties cross.",
            );
        }
        // A function is no value that can leave a program.
        let code =
            "Object.defineProperty(JSON, 'parse', { enumerable: true }); export default JSON";
        run(&format!("{first} {code}")).assert_error("TypeError: `parse` is a function.");
    }
}

#[test]
fn eval_and_new_function_work() {
    run("export default eval('1 + 1') + new Function('return 2')()").assert_value("4");
}

// console.

#[test]
fn console_writes_one_line_per_call_to_its_stream() {
    let ended = run(
        "console.log('a', 1); console.info('b'); console.debug('c'); console.log();
         console.warn('d'); console.error('e'); const { log } = console; log('f'); export default 1",
    );
    assert_eq!(ended.stdout, b"a 1\nb\nc\n\nf\n");
    assert_eq!(ended.stderr, b"d\ne\n");
}

#[test]
fn console_prints_values_readably() {
    for (value, text) in [
        ("log('it\\'s', 'Ж€😀')", "it's Ж€😀"),
        (
            "log(1, -0, 1.5, NaN, 10n, true, null, undefined)",
            "1 -0 1.5 NaN 10n true null undefined",
        ),
        ("log(Symbol('s'), Symbol())", "Symbol(s) Symbol()"),
        ("log({}, [])", "{} []"),
        (
            "log({ a: 1, 'b-c': 'it\\'s\\n', [Symbol('s')]: { d: [1, 2] }, 7: null })",
            "{ 7: null, a: 1, 'b-c': 'it\\'s\\n', [Symbol(s)]: { d: [ 1, 2 ] } }",
        ),
        ("log([1, , , 'x', ,])", "[ 1, <2 empty>, 'x', <1 empty> ]"),
        ("log(Object.assign([1], { extra: 2 }))", "[ 1, extra: 2 ]"),
        (
            "log(Array(103).fill(0).concat(1))",
            &format!("[ {}... 4 more ]", "0, ".repeat(100)),
        ),
        (
            "log(new Array(2 ** 32 - 1))",
            "[ <100 empty>, ... 4294967195 more ]",
        ),
        (
            "log(new (class Point { x = 1 })(), new (class Empty {})())",
            "Point { x: 1 } Empty {}",
        ),
        (
            "log(new (class List extends Array {})(2))",
            "List(2) [ <2 empty> ]",
        ),
        ("log(Object.create(null))", "[Object: null prototype] {}"),
        (
            "log(function named() {}, () => {}, class A {})",
            "[Function: named] [Function (anonymous)] [Function: A]",
        ),
        (
            "log(Object.assign(function f() {}, { a: 1 }))",
            "[Function: f] { a: 1 }",
        ),
        (
            "log(new Map([['a', { b: 1 }], [2, 3]]), new Set(['x']))",
            "Map(2) { 'a' => { b: 1 }, 2 => 3 } Set(1) { 'x' }",
        ),
        (
            "log(new WeakMap(), new WeakSet())",
            "WeakMap { <items unknown> } WeakSet { <items unknown> }",
        ),
        (
            "log(new Date(0), new Date(NaN), [new Date(0)])",
            "1970-01-01T00:00:00.000Z Invalid Date [ 1970-01-01T00:00:00.000Z ]",
        ),
        ("log(/a\\/b/)", "RegExp /a\\/b/"),
        (
            "log(new Uint8Array([1, 2]), new Float32Array(1), new ArrayBuffer(3))",
            "Uint8Array(2) [ 1, 2 ] Float32Array(1) [ 0 ] ArrayBuffer { byteLength: 3 }",
        ),
        (
            "log(Promise.resolve(1), new Promise(() => {}))",
            "Promise { 1 } Promise { <pending> }",
        ),
        (
            "const p = Promise.reject(1); p.catch(() => {}); log(p)",
            "Promise { <rejected> 1 }",
        ),
        (
            "log({ get a() { return 1 }, set b(x) {} })",
            "{ a: [Getter/Setter], b: [Getter/Setter] }",
        ),
        (
            "log(new Proxy({ a: 1 }, {}), [new Proxy([], {})])",
            "[Proxy] [ [Proxy] ]",
        ),
        (
            "const o = { a: {} }; o.a.o = o; log(o)",
            "{ a: { o: [Circular] } }",
        ),
        ("const o = {}; log([o, o])", "[ {}, {} ]"),
        (
            "log({ a: { b: { c: { d: {}, e: [] } } } })",
            "{ a: { b: { c: { d: [Object], e: [Array] } } } }",
        ),
        ("log([new TypeError('no')])", "[ [TypeError: no] ]"),
        (
            "log(new Number(-0), new Boolean(false), [new String('it\\'s'), new (class Id extends Number {})(5)])",
            "[Number: -0] [Boolean: false] [ [String: 'it\\'s'], [Id: 5] ]",
        ),
        (
            "log(Object.assign(new String('ab'), { more: 1 }), Object(1n), Object(Symbol()))",
            "[String: 'ab'] { more: 1 } [BigInt: <not readable>] [Symbol: <not readable>]",
        ),
        (
            "log(Object.assign(new String('ab'), { more: 1, 12: 'x', 2: 'y' }))",
            "[String: 'ab'] { 2: 'y', 12: 'x', more: 1 }",
        ),
        (
            "log(Object.assign(new String('ab'), new Array(102).fill(0, 2)))",
            &format!(
                "[String: 'ab'] {{ {} }}",
                (2..102)
                    .map(|at| format!("{at}: 0"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ),
        (
            "log('x'.repeat(10001).length, ['x'.repeat(10001)].length)",
            "10001 1",
        ),
        (
            "log(['x'.repeat(10003)])",
            &format!("[ '{}'... 3 more characters ]", "x".repeat(10000)),
        ),
    ] {
        assert_log(value, text);
    }
}

/// Asking for an export that has no value yet throws in V8, and nothing of that comes out of `console`.
#[test]
fn console_prints_a_module_that_has_not_run_yet() {
    let program = program("import 'm'; export default 2").module(
        "m",
        "import * as self from 'm'; console.log(self); export let later = 1; console.log([self])",
    );
    let ended = try_run(program).unwrap();
    ended.assert_value("2");
    assert_eq!(
        String::from_utf8(ended.stdout).unwrap(),
        "[Module: null prototype] { later: <not readable> }\n[ [Module: null prototype] { later: 1 } ]\n"
    );
}

#[test]
fn console_prints_an_error_with_its_stack_and_cause() {
    let ended = run(
        "function f() { return new RangeError('far', { cause: new Error('near') }) }
console.error(Object.assign(f(), { code: 'E' })); export default 1",
    );
    assert_eq!(
        String::from_utf8(ended.stderr).unwrap(),
        "RangeError: far\n    at f (main.js:1:23)\n    at <anonymous> (main.js:2:29) { code: 'E' }\n    \
         cause: [Error: near]\n"
    );
}

#[test]
fn console_prints_every_error_behind_an_error() {
    for (value, text) in [
        (
            "log([new Error('a', { cause: new Error('b', { cause: 'c' }) })])",
            "[ [Error: a] { cause: [Error: b] { cause: 'c' } } ]",
        ),
        (
            "log([Object.assign(new Error('a'), { code: 'E', cause: 1 })])",
            "[ [Error: a] { code: 'E', cause: 1 } ]",
        ),
        (
            "log([new AggregateError([new Error('a'), 2], 'all')])",
            "[ [AggregateError: all] { errors: [ [Error: a], 2 ] } ]",
        ),
        (
            "const e = new Error('a'); e.cause = e; log([e])",
            "[ [Error: a] { cause: [Circular] } ]",
        ),
        (
            "const e = new Error('a'); Object.defineProperty(e, 'cause', { get() { return 1 } }); log([e])",
            "[ [Error: a] { cause: [Getter/Setter] } ]",
        ),
        (
            "class E extends Error {} E.prototype.cause = 'c'; log([new E('a')])",
            "[ [Error: a] { cause: 'c' } ]",
        ),
        (
            "let e = 1; for (let i = 0; i < 9; i++) e = new Error(i, { cause: e }); log({ e })",
            "{ e: [Error: 8] { cause: [Error: 7] { cause: [Error: 6] { cause: [Error: 5] } } } }",
        ),
    ] {
        assert_log(value, text);
    }
    let ended = run(
        "console.log(new AggregateError([new RangeError('a')], 'all', { cause: 1 }));
         console.log(Object.assign(new Error('b'), { cause: 2 })); export default 1",
    );
    assert_eq!(
        String::from_utf8(ended.stdout).unwrap(),
        "AggregateError: all\n    at <anonymous> (main.js:1:13)\n    cause: 1\n    \
         errors: [ [RangeError: a] ]\n\
         Error: b\n    at <anonymous> (main.js:2:36) { cause: 2 }\n"
    );
}

#[test]
fn a_line_that_does_not_fit_is_cut_and_said_so() {
    for (code, kept) in [
        ("console.log('ab', 'cd')", "ab c"),
        ("console.log(['é'])", "[ '"),
        ("console.log('a€')", "a€"),
        ("console.log('abcd')", "abcd"),
        ("console.log({ a: { b: 1 } }); console.log('x')", "{ a:"),
    ] {
        let ended = try_run(
            program(&format!("{code}; export default 1")).limits(Limits {
                output_bytes: 4,
                ..small()
            }),
        )
        .unwrap();
        ended.assert_value("1");
        assert_eq!(String::from_utf8(ended.stdout).unwrap(), kept, "{code}");
        assert!(ended.truncated);
    }
}

// Timers and jobs.

#[test]
fn timers_take_what_browsers_take() {
    run("export default new Promise((done) => {
           const seen = [];
           const add = (...args) => seen.push(args);
           setTimeout(add); setTimeout(add, -5, 1); setTimeout(add, NaN, 1, 2); setTimeout(add, '0', 3);
           clearTimeout(); clearTimeout(null); clearTimeout({}); clearTimeout(99); clearTimeout(-1);
           clearInterval(String(setTimeout(add, 0, 'cleared')));
           clearTimeout(setTimeout(add, 0, 'cleared') + 0.5);
           clearTimeout(setTimeout(add, 0, 'cleared') + 2 ** 32);
           setTimeout(function () { seen.push(this === undefined || this === globalThis) });
           setTimeout(() => done(seen), 1);
         })")
    .assert_value("[[],[1],[1,2],[3],true]");
    for (call, message) in [
        (
            "setTimeout()",
            "setTimeout: the first argument must be a function",
        ),
        (
            "setInterval('code', 1)",
            "setInterval: the first argument must be a function",
        ),
        (
            "queueMicrotask({})",
            "queueMicrotask: the first argument must be a function",
        ),
        (
            "setTimeout(() => {}, 1n)",
            "Cannot convert a BigInt value to a number",
        ),
        // Browsers want a number here too.
        (
            "clearTimeout(1n)",
            "Cannot convert a BigInt value to a number",
        ),
        (
            "clearInterval(Symbol())",
            "Cannot convert a Symbol value to a number",
        ),
    ] {
        run(&format!("{call}; export default 1")).assert_error(&format!("TypeError: {message}"));
    }
}

#[test]
fn a_timer_waits_at_least_as_long_as_it_was_told() {
    let code = "const waits = [0, 0.05, 1, 5].map((ms) => new Promise((done) => {
           const start = performance.now();
           setTimeout(() => done(performance.now() - start >= ms), ms);
         }));
         export default Promise.all(waits)";
    run(code).assert_value("[true,true,true,true]");
    try_run(program(code).among_strangers())
        .unwrap()
        .assert_value("[true,true,true,true]");
}

#[test]
fn a_call_of_an_interval_never_overlaps_the_one_before() {
    run("let inside = 0, most = 0, calls = 0;
         export default new Promise((done) => {
           const id = setInterval(() => {
             most = Math.max(most, ++inside);
             const end = performance.now() + 3;
             while (performance.now() < end);
             inside--;
             if (++calls === 3) { clearInterval(id); done([most, calls]) }
           }, 1);
         })")
    .assert_value("[1,3]");
}

#[test]
fn microtasks_come_before_timers_and_in_order() {
    run("const seen = [];
         export default new Promise((done) => {
           setTimeout(() => { seen.push('timer'); done(seen) }, 0);
           queueMicrotask(() => { seen.push(1); queueMicrotask(function () { seen.push(arguments.length) }) });
           Promise.resolve().then(() => seen.push(2));
         })")
    .assert_value(r#"[1,2,0,"timer"]"#);
    // What it returns is not waited for.
    run("queueMicrotask(() => ({ then() { throw 1 } })); await 0; await 0; export default 'fine'")
        .assert_value("\"fine\"");
}

#[test]
fn an_exception_nobody_catches_ends_the_run() {
    let ended = run("queueMicrotask(() => { throw new RangeError('job') });
                     queueMicrotask(() => { throw new Error('second') });
                     export default new Promise(() => {})");
    let error = ended.assert_error("RangeError: job");
    assert!(error.stack.contains("main.js:1:"), "{error:?}");
    run("queueMicrotask(() => { throw { toString() { return 'mine' } } }); export default 1")
        .assert_error("");
    run("queueMicrotask(() => { throw 'text' }); export default 1").assert_error("text");
}

/// What the program exports counts as its result only when the module is done.
#[test]
fn a_rejected_promise_that_was_exported_for_a_while_is_not_forgotten() {
    const WAIT: &str = "await new Promise((done) => setTimeout(done, 0));";
    let told = "isotape.onUnhandledRejection((reason) => console.log('told', reason));";
    for replaced in [
        format!("let x = Promise.reject('oops'); export {{ x as default }}; {WAIT} x = 42"),
        format!(
            "let reject, x = new Promise((_, no) => {{ reject = no }}); export {{ x as default }};
             Promise.reject('other').catch(() => {{}}); {WAIT} x = 42; reject('oops'); {WAIT}"
        ),
    ] {
        run(&replaced).assert_error("oops");
        let ended = run(&format!("{told} {replaced}"));
        ended.assert_value("42");
        assert_eq!(ended.stdout, b"told oops\n");
    }
}

/// Its result is what it exports when its own code is done, whatever a handler does after that.
#[test]
fn a_handler_of_rejections_does_not_change_the_result() {
    for export in [
        "let x = Promise.reject('original')",
        "let reject, x = new Promise((_, no) => { reject = no })",
    ] {
        let ended = run(&format!(
            "{export}; export {{ x as default }};
             isotape.onUnhandledRejection((reason) => {{
                 console.log(reason);
                 x = 42;
                 if (typeof reject === 'function') reject('original');
             }});
             Promise.reject('other');"
        ));
        ended.assert_error("original");
        assert_eq!(ended.stdout, b"other\n");
    }
}

/// V8 calls functions of the program's own when a promise is settled, if it has a class of its own.
#[test]
fn an_exception_that_leaves_a_promise_job_ends_the_run() {
    let species = |then: &str| {
        format!(
            "class Species {{ constructor(give) {{ give(boom, boom) }} }}
             const boom = () => {{ throw new RangeError('left') }};
             const promise = Promise.resolve(1);
             promise.constructor = {{ [Symbol.species]: Species }};
             promise.then(() => 1);
             {then}"
        )
    };
    let ended = run(&species(
        "await new Promise((done) => setTimeout(done, 0)); export default 'went on'",
    ));
    let error = ended.assert_error("RangeError: left");
    assert!(error.stack.contains("boom (main.js:2:"), "{error:?}");
    // It is no rejection. The first of several counts, wherever it came from.
    run(&species(
        "isotape.onUnhandledRejection(() => console.log('told'));
         queueMicrotask(() => { throw new Error('second') });
         export default 1",
    ))
    .assert_error("RangeError: left");
}

#[test]
fn an_exception_the_program_catches_does_not_end_the_run() {
    run("const boom = () => { throw new Error('no') }, seen = [];
         const thenable = { then: boom }, getter = { get then() { boom() } };
         queueMicrotask(() => { try { boom() } catch { seen.push('job') } });
         for (const make of [() => Promise.resolve().then(boom), async () => boom(), () => new Promise(boom),
                             async () => thenable, async () => getter, async () => { for await (const _ of [getter]); },
                             () => Promise.all([getter]), () => import('nothing')])
           await make().catch(() => seen.push(1));
         console.log({ get a() { return boom() } });
         export default seen")
    .assert_value(r#"["job",1,1,1,1,1,1,1,1]"#);
}

/// The text is the program's, and looks like what V8 says before it ends the process.
#[test]
fn what_a_program_throws_is_not_taken_for_a_word_of_v8() {
    run(
        r"const header = '\n\n#\n# Fatal error with no security impact:\n# ';
          queueMicrotask(() => { throw header });
          queueMicrotask(() => { throw 'Fatal JavaScript invalid size error 5' });
          console.log(header); console.error('Fatal JavaScript invalid size error 5');
          export default 1",
    )
    .assert_error("\n\n#\n# Fatal error with no security impact:");
}

// Clocks and random numbers.

#[test]
fn clocks_count_from_the_start_of_the_program() {
    run("const a = performance.now(), b = performance.now();
         const { timeOrigin } = performance, sum = timeOrigin + b, date = Date.now();
         export default [a >= 0, b >= a, b < 60000, Math.abs(date - sum) < 60000,
           performance.timeOrigin === timeOrigin]")
    .assert_value("[true,true,true,true,true]");
}

#[test]
fn in_a_shared_process_every_clock_goes_in_steps() {
    let code = "const seen = new Set(), odd = [];
         const step = (name, ms) => { if (Math.round(ms * 10) / 10 !== ms) odd.push([name, ms]) };
         step('timeOrigin', performance.timeOrigin);
         while (seen.size < 9) { const now = performance.now(); step('now', now); seen.add(now) }
         for (let i = 0; i < 100; i++) {
           if (Temporal.Now.instant().epochNanoseconds % 100000n) odd.push('instant');
           if (Temporal.Now.plainTimeISO().nanosecond || Temporal.Now.zonedDateTimeISO().microsecond % 100)
             odd.push('time');
           if (Date.now() % 1 || new Date().getTime() % 1) odd.push('date');
         }
         export default odd.slice(0, 3)";
    try_run(program(code).among_strangers())
        .unwrap()
        .assert_value("[]");
    // Without it the test can see the difference.
    run("let instants = 0, times = 0;
         for (let i = 0; i < 100; i++) {
           if (Temporal.Now.instant().epochNanoseconds % 100000n) instants++;
           const now = performance.now();
           if (Math.round(now * 10) / 10 !== now) times++;
         }
         export default [instants > 0, times > 0]")
    .assert_value("[true,true]");
}

/// Two timers a little apart: with fine timers their order would tell how far.
#[test]
fn in_a_shared_process_timers_do_not_tell_finer_time() {
    let code = "let swapped = 0;
         for (let i = 0; i < 200; i++) await new Promise((done) => {
           let first = 0;
           const before = performance.now();
           setTimeout(() => { first ||= 1 }, 0.05);
           for (let j = 0; j < 500; j++);
           setTimeout(() => { first ||= 2 }, 0.01);
           const same = performance.now() === before;
           setTimeout(() => { if (same && first !== 1) swapped++; done() }, 1);
         });
         export default swapped";
    try_run(program(code).among_strangers())
        .unwrap()
        .assert_value("0");
}

#[test]
fn random_values_fill_every_array_of_whole_numbers() {
    run("const zero = (value) => value == 0, all = [];
         for (const Kind of [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array,
                             Int32Array, Uint32Array, BigInt64Array, BigUint64Array]) {
           const array = new Kind(99);
           if (crypto.getRandomValues(array) !== array || array.every(zero)) all.push(Kind.name);
         }
         const part = new Uint8Array(300);
         crypto.getRandomValues(part.subarray(100, 200));
         export default [all, part.slice(0, 100).every(zero), part.slice(200).every(zero),
           crypto.getRandomValues(new Uint8Array(0)).length,
           crypto.getRandomValues(new Uint8Array(100000)).slice(65536).some((byte) => byte)]")
    .assert_value("[[],true,true,0,true]");
    for bad in [
        "",
        "[]",
        "new Float64Array(1)",
        "new ArrayBuffer(1)",
        "new DataView(new ArrayBuffer(1))",
    ] {
        run(&format!("crypto.getRandomValues({bad}); export default 1"))
            .assert_error("TypeError: crypto.getRandomValues: the argument must be a typed array");
    }
}

// TextEncoder and TextDecoder.

#[test]
fn text_goes_to_utf8_and_back() {
    run(r"const encoder = new TextEncoder(), decoder = new TextDecoder();
          const text = 'a é Ж € 😀 \0';
          export default [encoder.encode('é€'), encoder.encode(), encoder.encode(12), encoder.encode('\ud800x'),
            decoder.decode(encoder.encode(text)) === text, decoder.decode(), encoder.encoding,
            decoder.encoding, String(decoder), encoder instanceof TextEncoder]")
    .assert_value(
        r#"[bytes[195, 169, 226, 130, 172],bytes[],bytes[49, 50],bytes[239, 191, 189, 120],true,"","utf-8","utf-8","[object TextDecoder]",true]"#,
    );
}

#[test]
fn encode_into_writes_whole_characters_only() {
    run("const encoder = new TextEncoder(), bytes = new Uint8Array(6);
         export default [encoder.encodeInto('a€😀', bytes.subarray(1)), bytes,
           encoder.encodeInto('😀', bytes), encoder.encodeInto('', bytes), encoder.encodeInto('a', new Uint8Array(0))]")
    .assert_value(
        r#"[{"read":2,"written":4},bytes[240, 159, 152, 128, 172, 0],{"read":2,"written":4},{"read":0,"written":0},{"read":0,"written":0}]"#,
    );
}

/// The examples of "maximal subpart" from the Unicode standard, and byte order marks.
#[test]
fn what_is_not_utf8_becomes_a_mark_or_an_error() {
    run(r"const decode = (bytes, options) => new TextDecoder('utf-8', options).decode(new Uint8Array(bytes));
          const bad = [[0x61, 0xf1, 0x80, 0x80, 0xe1, 0x80, 0xc2, 0x62, 0x80, 0x63], [0xc0, 0xaf, 0xed, 0xa0, 0x80],
            [0xe2, 0x82], [0xf4, 0x91, 0x92, 0x93, 0xff]];
          const errors = bad.map((bytes) => { try { decode(bytes, { fatal: true }) } catch (e) { return e.name } });
          export default [bad.map((bytes) => decode(bytes)), errors,
            decode([0xef, 0xbb, 0xbf, 0x61, 0xef, 0xbb, 0xbf]).length,
            decode([0xef, 0xbb, 0xbf, 0x61], { ignoreBOM: true }).length, decode([0xc3, 0xa9], { fatal: true })]")
    .assert_value(
        "[[\"a���b�c\",\"�����\",\"�\",\"�����\"],[\"TypeError\",\"TypeError\",\"TypeError\",\"TypeError\"],2,2,\"é\"]",
    );
}

#[test]
fn a_stream_of_bytes_can_be_cut_anywhere() {
    run(r"const bytes = [0xef, 0xbb, 0xbf, ...new TextEncoder().encode('é€😀\ufeffx'), 0xe2, 0x82, 0x61, 0xff, 0xf0, 0x9f];
          const whole = new TextDecoder().decode(new Uint8Array(bytes));
          const wrong = [];
          const decoder = new TextDecoder();
          for (let size = 1; size <= bytes.length; size++) {
            let text = '';
            for (let at = 0; at < bytes.length; at += size)
              text += decoder.decode(new Uint8Array(bytes.slice(at, at + size)), { stream: true });
            text += decoder.decode();
            if (text !== whole) wrong.push([size, text]);
          }
          export default [whole, wrong]")
    .assert_value("[\"é€😀\\u{feff}x�a��\",[]]");
    run("const decoder = new TextDecoder('utf-8', { fatal: true });
         decoder.decode(new Uint8Array([0xe2]), { stream: true });
         let error; try { decoder.decode() } catch (e) { error = e.name }
         export default [error, decoder.decode(new Uint8Array([97]))]")
    .assert_value(r#"["TypeError","a"]"#);
}

/// Longer than the pieces the decoder works in, with characters across their ends.
#[test]
fn a_long_text_is_decoded_whole() {
    run("const encoder = new TextEncoder(), wrong = [];
         for (const text of ['x', 'é', '€', '😀', 'a€']) for (const start of ['', 'a', 'ab']) {
           const long = start + text.repeat(700000);
           if (new TextDecoder('utf-8', { fatal: true }).decode(encoder.encode(long)) !== long) wrong.push(start + text);
         }
         export default wrong")
    .assert_value("[]");
    // The same when the first bytes came in a call before.
    run("const wrong = [];
         for (const text of ['é', '€', '😀', 'a€']) for (const count of [20, 700000]) {
           const long = text.repeat(count), bytes = new TextEncoder().encode(long);
           for (let first = 1; first < 5; first++) {
             const decoder = new TextDecoder('utf-8', { fatal: true });
             const start = decoder.decode(bytes.subarray(0, first), { stream: true });
             if (start + decoder.decode(bytes.subarray(first)) !== long) wrong.push([text, count, first]);
           }
         }
         export default wrong")
    .assert_value("[]");
}

#[test]
fn the_decoder_takes_every_kind_of_bytes_and_only_utf8() {
    run(
        "const { buffer } = new Uint8Array([97, 98, 99, 100]), shared = new SharedArrayBuffer(2);
         new Uint8Array(shared).fill(120);
         const decoder = new TextDecoder(' UTF8\\n', null);
         const gone = new Uint8Array(1000); gone.buffer.transfer();
         export default [buffer, new DataView(buffer, 1), new Uint16Array(buffer, 2), shared,
           new Uint8Array(shared), gone, undefined].map((bytes) => decoder.decode(bytes))",
    )
    .assert_value(r#"["abcd","bcd","cd","xx","xx","",""]"#);
    for (code, error) in [
        (
            "new TextDecoder('latin1')",
            "RangeError: TextDecoder knows only UTF-8, not \"latin1\"",
        ),
        ("new TextDecoder('')", "RangeError: "),
        (
            "new TextDecoder('utf-8' + ' '.repeat(5000) + 'x')",
            "RangeError: TextDecoder knows only UTF-8, not \"utf-8",
        ),
        (
            "new TextDecoder('x'.repeat(101))",
            &format!(
                "RangeError: TextDecoder knows only UTF-8, not \"{}...\"",
                "x".repeat(100)
            ),
        ),
        ("new TextDecoder('utf-8 utf-8')", "RangeError: "),
        ("new TextDecoder('utf-\u{ff18}')", "RangeError: "),
        (
            "new TextDecoder('utf-8', 1)",
            "TypeError: TextDecoder: the options must be an object",
        ),
        ("TextDecoder()", "TypeError: TextDecoder needs `new`"),
        ("TextEncoder()", "TypeError: TextEncoder needs `new`"),
        (
            "new TextDecoder().decode('text')",
            "TypeError: TextDecoder.decode: the first argument",
        ),
        (
            "new TextEncoder().encodeInto('a', [])",
            "TypeError: TextEncoder.encodeInto: ",
        ),
        ("new TextEncoder().encode(Symbol())", "TypeError: "),
        (
            "TextDecoder.prototype.decode.call({})",
            "TypeError: Illegal invocation",
        ),
        (
            "TextDecoder.prototype.decode.call(new TextEncoder())",
            "TypeError: Illegal invocation",
        ),
        (
            "TextDecoder.prototype.fatal",
            "TypeError: Illegal invocation",
        ),
    ] {
        run(&format!("{code}; export default 1")).assert_error(error);
    }
    run("const spaces = ' \\n'.repeat(5000);
         export default new TextDecoder(spaces + 'Utf-8' + spaces).encoding")
    .assert_value("\"utf-8\"");
    run(
        "class Mine extends TextDecoder { decode(bytes) { return super.decode(bytes) + '!' } }
         export default new Mine().decode(new Uint8Array([97]))",
    )
    .assert_value("\"a!\"");
}

// isotape.

#[test]
fn write_takes_two_streams_and_two_kinds_of_data() {
    for arguments in [
        "1, 'x'",
        "'stdin', 'x'",
        "",
        "'std' + 'ou', 'x'",
        "'stdou\u{e9}', 'x'",
    ] {
        run(&format!("isotape.write({arguments}); export default 1")).assert_error(
            "TypeError: isotape.write: the first argument must be 'stdout' or 'stderr'",
        );
    }
    for data in ["", "1", "{}", "new ArrayBuffer(1)", "new Uint16Array(1)"] {
        run(&format!(
            "isotape.write('stdout', {data}); export default 1"
        ))
        .assert_error(
            "TypeError: isotape.write: the second argument must be a string or a Uint8Array",
        );
    }
}

#[test]
fn a_handler_for_rejections_is_called_instead_of_the_end() {
    let ended = run(
        "isotape.onUnhandledRejection(() => console.log('replaced'));
         isotape.onUnhandledRejection((reason, promise) => console.log(reason, promise === lost));
         const lost = Promise.reject('first');
         const caught = Promise.reject('second'); caught.catch(() => {});
         await 0;
         await new Promise((done) => setTimeout(done, 0));
         export default 'went on'",
    );
    ended.assert_value("\"went on\"");
    assert_eq!(ended.stdout, b"first true\n");
    // The result itself is not one that nobody handled, and neither is an exception.
    let handled = "isotape.onUnhandledRejection(() => console.log('told'));";
    for (code, error) in [
        (
            "export default Promise.reject(new Error('result'))",
            "Error: result",
        ),
        (
            "export default new Promise((_, no) => setTimeout(() => no(new Error('later')), 0))",
            "Error: later",
        ),
        (
            "export default () => Promise.reject(new Error('returned'))",
            "Error: returned",
        ),
        (
            "export default async () => { await new Promise((done) => setTimeout(done, 0)); throw new Error('async') }",
            "Error: async",
        ),
        ("throw new Error('top')", "Error: top"),
        (
            "queueMicrotask(() => { throw new Error('job') }); export default 1",
            "Error: job",
        ),
        (
            "setTimeout(() => { throw new Error('timer') }, 0); export default new Promise(() => {})",
            "Error: timer",
        ),
    ] {
        let ended = run(&format!("{handled} {code}"));
        ended.assert_error(error);
        assert_eq!(ended.stdout, b"", "{code}");
    }
    // Whether a promise is the result yet when the microtasks have run.
    for (code, error, told) in [
        (
            "export default Promise.reject(new Error('result')); await new Promise((done) => setTimeout(done, 0))",
            "Error: result",
            "told\n",
        ),
        (
            "export default Promise.reject(new Error('result')); await new Promise((done) => queueMicrotask(done))",
            "Error: result",
            "",
        ),
        (
            "let fail; export default new Promise((_, no) => { fail = no });
             await new Promise((done) => setTimeout(() => { fail(new Error('result')); done() }, 0))",
            "Error: result",
            "",
        ),
        (
            "export default Promise.reject(new Error('no result')); throw new Error('module')",
            "Error: module",
            "told\n",
        ),
        (
            "const early = Promise.reject(new Error('early')); export default () => early",
            "Error: early",
            "told\n",
        ),
    ] {
        let ended = run(&format!("{handled} {code}"));
        ended.assert_error(error);
        assert_eq!(String::from_utf8_lossy(&ended.stdout), told, "{code}");
    }
    run("isotape.onUnhandledRejection(); export default 1").assert_error(
        "TypeError: isotape.onUnhandledRejection: the first argument must be a function",
    );
}

#[test]
fn a_handler_for_missing_imports_is_called_before_the_promise_rejects() {
    let code = "const seen = [];
         isotape.onMissingImport((name) => seen.push(name));
         for (const name of ['nothing', 'there', 'bad'])
           await import(name).then(() => seen.push('ok'), (error) => seen.push(error.message.split('.')[0]));
         export default seen";
    let program = program(code)
        .module("there", "")
        .module("bad", "import 'deeper'");
    try_run(program).unwrap().assert_value(
        r#"["nothing","Cannot find the module \"nothing\"","ok","Cannot find the module \"deeper\""]"#,
    );
    // What it throws is what the program gets.
    run(
        "isotape.onMissingImport((name) => { throw new RangeError('no ' + name) });
         export default import('x').catch((error) => [error.name, error.message])",
    )
    .assert_value(r#"["RangeError","no x"]"#);
    run("isotape.onMissingImport(() => console.log('told')); import 'x'")
        .assert_error("Error: Cannot find the module \"x\"");
}
