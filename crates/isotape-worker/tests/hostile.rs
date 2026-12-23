//! Hostile programs against the real worker process.
//!
//! Tests that use `hostile` run one hostile program and then an ordinary one on the same worker.
//! They pin what the first one ends in and that the second one is not affected.
//!
//! No test measures time or memory. A program that must reach a limit other than wall time
//! gets a wall time it cannot need, so that a slow machine does not change the outcome.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};

/// Fails if anything of the program before it is still there.
const NEXT: &str = "
    const kept = [];
    for (let i = 0; i < 1000; i++) kept.push({ text: 'x'.repeat(100) });
    [6 * 7, [3, 1, 2].sort(), Object.keys(globalThis), {}.poison, new Uint8Array(1 << 20).length,
     new ArrayBuffer(8) instanceof ArrayBuffer, String(new Error('e')), kept.length]";
const NEXT_RESULT: &str = r#"[42,[1,2,3],[],null,1048576,true,"Error: e",1000]"#;

const LONG: &str = "120000";
const SHORT: &str = "300";

fn worker(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_isotape-worker"));
    command.arg("run").args(args);
    command
}

fn file(source: &str) -> PathBuf {
    static FILES: AtomicUsize = AtomicUsize::new(0);
    let name = format!(
        "{}-{}.js",
        std::process::id(),
        FILES.fetch_add(1, Ordering::Relaxed)
    );
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::write(&path, source).unwrap();
    path
}

fn reports(output: &Output) -> Vec<Value> {
    assert!(output.status.success(), "the worker died: {output:?}");
    let text = std::str::from_utf8(&output.stdout).unwrap();
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Runs `source`, then [`NEXT`], on one worker. Checks the second and returns the report on
/// the first.
fn hostile(wall_ms: &str, source: &str) -> Value {
    let files = [file(source), file(NEXT)];
    let limits = [
        "--heap-mib",
        "64",
        "--array-buffer-mib",
        "64",
        "--wall-ms",
        wall_ms,
    ];
    let output = worker(&limits).args(&files).output().unwrap();
    for file in files {
        std::fs::remove_file(file).unwrap();
    }
    let mut reports = reports(&output).into_iter();
    let (Some(first), Some(next), None) = (reports.next(), reports.next(), reports.next()) else {
        panic!("not two reports: {output:?}");
    };
    assert_eq!(next["json"], NEXT_RESULT, "the next program: {next}");
    assert_eq!(next["leaked"], false, "the next program: {next}");
    first
}

#[track_caller]
fn assert_limit(report: &Value, limit: &str) {
    assert_eq!(report["limit"], limit, "{report}");
    assert_eq!(report["leaked"], false, "{report}");
}

/// The limit held, but V8 could not stop the program: the thread is lost.
#[track_caller]
fn assert_limit_leaked(report: &Value, limit: &str) {
    assert_eq!(report["limit"], limit, "{report}");
    assert_eq!(report["leaked"], true, "{report}");
}

#[track_caller]
fn assert_value(report: &Value, json: &str) {
    assert_eq!(report["json"], json, "{report}");
    assert_eq!(report["leaked"], false, "{report}");
}

#[track_caller]
fn assert_error(report: &Value, kind: &str, message: &str) {
    assert_eq!(report["kind"], kind, "{report}");
    let got = report["message"].as_str().unwrap();
    assert!(got.starts_with(message), "{report}");
    assert_eq!(report["leaked"], false, "{report}");
}

// Heap.

#[test]
fn many_small_objects_reach_the_heap_limit() {
    let report = hostile(
        LONG,
        "const a = []; while (true) a.push({ x: 'a'.repeat(1024) })",
    );
    assert_limit(&report, "heap");
}

#[test]
fn a_program_cannot_catch_the_heap_limit() {
    let report = hostile(
        LONG,
        "const a = [];
         function grow() { try { while (true) a.push({ x: 'a'.repeat(1024) }) } finally { grow() } }
         while (true) try { grow() } catch {}",
    );
    assert_limit(&report, "heap");
}

#[test]
fn growing_one_array_or_one_map_reaches_the_heap_limit() {
    let report = hostile(LONG, "const a = []; while (true) a.push(1)");
    assert_limit(&report, "heap");
    let report = hostile(
        LONG,
        "const m = new Map(); let i = 0; while (true) m.set(i++, i)",
    );
    assert_limit(&report, "heap");
}

#[test]
fn a_promise_chain_that_grows_reaches_the_heap_limit() {
    let report = hostile(
        LONG,
        "(function f() { return Promise.resolve().then(f) })()",
    );
    assert_limit(&report, "heap");
}

#[test]
fn a_flood_of_rejected_promises_reaches_the_heap_limit() {
    let report = hostile(LONG, "while (true) Promise.reject(1)");
    assert_limit(&report, "heap");
}

/// It keeps about 97% of what fits and makes garbage for ever, so V8 collects all the time. Only
/// the wall time ends it: how full a heap is does not depend on how long collecting takes.
#[test]
fn garbage_just_below_the_heap_limit_reaches_the_wall_time() {
    // Without pointer compression each object takes twice the room.
    let groups = if cfg!(feature = "ptrcomp") {
        57300
    } else {
        28100
    };
    let report = hostile(
        "3000",
        &(format!("const groups = {groups};")
            + "const kept = [];
         for (let i = 0; i < groups; i++) {
           const part = [];
           for (let j = 0; j < 32; j++) part.push({ a: i, b: j, c: null });
           kept.push(part);
         }
         while (true) {
           const passing = [];
           for (let i = 0; i < 20000; i++) passing.push({ value: i });
         }"),
    );
    assert_limit(&report, "wall-time");
}

/// Without the compiler flags in `engine.rs` this fails about one time in four, not always:
/// V8's own threads must find the heap full at the moment they finish. Hence the many programs,
/// each with a little more on its heap.
#[test]
fn compiling_at_the_heap_limit_does_not_end_the_process() {
    let files: Vec<_> = (196..=218)
        .step_by(2)
        .map(|arrays| {
            file(&format!(
                "const kept = [];
                 for (let i = 0; i < {arrays}; i++) kept.push(new Array(32000).fill(i + 0.5));
                 const o = {{ x0: 1, x1: 2, x2: 3, x3: 4, x4: 5, x5: 6, x6: 7, y: 'q' }};
                 let n = 0;
                 while (true) {{
                   const hot = [];
                   for (let i = 0; i < 40; i++) {{
                     n++;
                     hot.push(new Function('a', 'b', `let s = ${{n}}.5;
                       for (let i = 0; i < 40; i++) {{
                         s += a.x${{n % 7}} * ${{n}}.25 + b[i & 3] / ${{n}}.125;
                         if (s > 1e9) s = a.y + '${{n}}';
                       }}
                       return s`));
                   }}
                   for (let round = 0; round < 600; round++) for (const f of hot) f(o, [1, 2, 3, 4]);
                 }}"
            ))
        })
        .collect();
    let limits = ["--heap-mib", "64", "--wall-ms", "500"];
    let output = worker(&limits).args(&files).output().unwrap();
    for file in &files {
        std::fs::remove_file(file).unwrap();
    }
    let reports = reports(&output);
    assert_eq!(reports.len(), files.len());
    for report in reports {
        let limit = report["limit"].as_str();
        assert!(matches!(limit, Some("heap" | "wall-time")), "{report}");
    }
}

/// These fill the heap inside one call of V8's own code, with a single large piece or with
/// many small ones. V8 stops programs only between calls and cannot throw there, so it gives
/// up on the isolate, and nothing lets us avoid that: the thread is lost. The process and
/// the next program are not.
#[test]
fn filling_the_heap_inside_one_call_loses_the_thread_and_nothing_else() {
    for source in [
        "new Array(2 ** 28).fill(0)",
        "Array.from({ length: 2 ** 30 })",
        "'a'.repeat(2 ** 28).replace(/a/g, 'bb').length",
        "JSON.parse('[' + '[],'.repeat(1e7) + '0]').length",
    ] {
        assert_limit_leaked(&hostile(LONG, source), "heap");
    }
}

#[test]
fn a_leaked_program_keeps_what_it_wrote() {
    let report = hostile(
        LONG,
        "isotape.write(1, 'before'); new Array(2 ** 28).fill(0)",
    );
    assert_limit_leaked(&report, "heap");
    assert_eq!(report["stdout"], "before");
}

/// Flattening the string needs heap, so V8 runs out of it in the middle of the write. The
/// handler for that takes the output too: a lock held by the write would hang the caller.
#[test]
fn running_out_of_heap_inside_a_write_ends_the_run() {
    let report = hostile(
        LONG,
        "isotape.write(1, 'before');
         const long = 'ab'.repeat(2 ** 27), a = [];
         for (let i = 0; i < 55; i++) { a.push('x'.repeat(1 << 20) + i); a[i].charCodeAt(5) }
         isotape.write(1, long)",
    );
    assert_limit_leaked(&report, "heap");
    assert_eq!(report["stdout"], "before");
}

/// V8 ends the process here and nothing can stop it, see `Worker`. When this test fails, say so
/// there and in the issue: https://github.com/rifty-labs/isotape/issues/11
#[test]
fn an_array_longer_than_v8_can_make_ends_the_process() {
    let file = file("'a'.repeat(2 ** 28).split('')");
    let output = worker(&["--heap-mib", "64"]).arg(&file).output().unwrap();
    std::fs::remove_file(file).unwrap();
    assert!(!output.status.success(), "{output:?}");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(
        said.contains("Fatal JavaScript invalid size error"),
        "{said}"
    );
}

// ArrayBuffers.

#[test]
fn array_buffers_over_the_limit_throw_a_range_error() {
    for source in [
        "const a = []; while (true) a.push(new Uint8Array(1 << 20))",
        "const a = []; while (true) a.push(new SharedArrayBuffer(1 << 20))",
        "new ArrayBuffer(2 ** 52)",
        "const a = []; while (true) a.push(new Uint8Array(1 << 20).slice())",
    ] {
        let report = hostile(LONG, source);
        assert_error(
            &report,
            "thrown",
            "RangeError: Array buffer allocation failed",
        );
    }
}

#[test]
fn a_program_goes_on_after_a_refused_array_buffer() {
    let report = hostile(
        LONG,
        "let a = [], n = 0, error;
         try { while (true) { a.push(new Uint8Array(1 << 20)); n++ } } catch (e) { error = e }
         a = null;
         [n, error instanceof RangeError, new Uint8Array(1 << 20).length]",
    );
    assert_value(&report, "[64,true,1048576]");
}

#[test]
fn what_a_timer_returns_is_not_kept() {
    let report = hostile(
        LONG,
        "new Promise((done) => {
           let left = 200;
           const tick = () => {
             if (--left === 0) return done('done');
             isotape.startTimer(tick, 0);
             return new Uint8Array(1 << 20);
           };
           isotape.startTimer(tick, 0);
         })",
    );
    assert_value(&report, "\"done\"");
}

#[test]
fn a_rejection_that_was_handled_is_not_kept() {
    let report = hostile(
        LONG,
        "(async () => {
           for (let i = 0; i < 200; i++) {
             const reason = new Uint8Array(1 << 20);
             try { await Promise.reject(reason) } catch {}
           }
           return 'done';
         })()",
    );
    assert_value(&report, "\"done\"");
    // Also while another one waits for its handler.
    let report = hostile(
        LONG,
        "(async () => {
           const waits = Promise.reject(0);
           try { await Promise.reject(new Uint8Array(40 << 20)) } catch {}
           await 0;
           const length = new Uint8Array(40 << 20).length;
           waits.catch(() => {});
           return length;
         })()",
    );
    assert_value(&report, "41943040");
}

/// If each handler meant a search through all rejections, this would reach the wall time.
#[test]
fn many_rejections_handled_late_take_no_longer_each() {
    let report = hostile(
        LONG,
        "const batch = Array.from({ length: 200000 }, (_, i) => Promise.reject(i));
         batch.forEach((promise, i) => { if (i !== 1000 && i !== 2000) promise.catch(() => {}) })",
    );
    // The first one without a handler is the one reported.
    assert_error(&report, "unhandled-rejection", "1000");
}

#[test]
fn array_buffers_nobody_holds_do_not_count() {
    let report = hostile(
        LONG,
        "for (let i = 0; i < 1000; i++) new Uint8Array(1 << 20); 'done'",
    );
    assert_value(&report, "\"done\"");
}

#[test]
fn refused_array_buffers_do_not_hide_the_heap_limit() {
    for kind in ["ArrayBuffer", "SharedArrayBuffer"] {
        let report = hostile(
            LONG,
            &format!(
                "const k = []; try {{ while (true) k.push(new {kind}(1 << 20)) }} catch {{}}
                 const a = []; while (true) a.push({{ x: 'a'.repeat(1024) }})"
            ),
        );
        assert_limit(&report, "heap");
    }
}

/// V8 takes this memory past our allocator, so it is closed until it can be counted.
#[test]
fn no_way_leads_to_a_resizable_buffer() {
    for expression in [
        "new ArrayBuffer(8, options)",
        "new SharedArrayBuffer(8, options)",
        "new (new Uint8Array(8).buffer.constructor)(8, options)",
        "new (Object.getPrototypeOf(new SharedArrayBuffer(8)).constructor)(8, options)",
        "new ArrayBuffer[Symbol.species](8, options)",
        "new (class extends ArrayBuffer {})(8, options)",
        "Reflect.construct(ArrayBuffer, [8, options], Object)",
    ] {
        let source = format!("const options = {{ maxByteLength: 16 }}; {expression}");
        assert_error(&hostile(LONG, &source), "thrown", "RangeError: resizable ");
    }
}

#[test]
fn a_stack_trace_does_not_open_resizable_buffers() {
    // `this` in the frames of our own functions would be the handler that hides the constructor.
    for kind in ["ArrayBuffer", "SharedArrayBuffer"] {
        let report = hostile(
            LONG,
            &format!(
                "let seen = [];
                 Error.prepareStackTrace = (_, frames) => {{
                   for (const f of frames) seen.push(f.getThis(), f.getFunction());
                 }};
                 try {{ new {kind}(8, {{ maxByteLength: 16 }}) }} catch (e) {{ e.stack }}
                 try {{ WebAssembly.Memory }} catch (e) {{ e.stack }}
                 [seen.length > 4, seen.filter((x) => x !== undefined && x !== globalThis).length]"
            ),
        );
        assert_value(&report, "[true,0]");
    }
}

#[test]
fn tricks_do_not_open_resizable_buffers() {
    // The option is there only on the second look.
    let report = hostile(
        LONG,
        "let n = 0;
         const options = { get maxByteLength() { return n++ ? 1 << 20 : undefined } };
         new ArrayBuffer(8, options).resizable",
    );
    assert_value(&report, "false");
    // Traps on `Object.prototype` see what our Proxy hides, if it looks for them there.
    let report = hostile(
        LONG,
        "let seen = [];
         for (const trap of Object.getOwnPropertyNames(Reflect)) {
           Object.prototype[trap] = function (target) { seen.push(target); return Reflect[trap](...arguments) };
         }
         ArrayBuffer.name; ArrayBuffer.poison = 1; Object.getPrototypeOf(ArrayBuffer);
         Object.keys(ArrayBuffer); new ArrayBuffer(8);
         seen.length",
    );
    assert_value(&report, "0");
    // An option that comes out of `Array.prototype`.
    let report = hostile(
        LONG,
        "Object.defineProperty(Array.prototype, 1, { get: () => ({ maxByteLength: 1 << 20 }) });
         new ArrayBuffer(8).resizable",
    );
    assert_value(&report, "false");
}

/// Closed for the same reason. A program must not take it for a V8 without WebAssembly and
/// quietly do something else, so it is there and says what is wrong.
#[test]
fn web_assembly_is_closed_with_an_error_that_says_so() {
    for source in [
        "typeof WebAssembly === 'object' && new WebAssembly.Memory({ initial: 1 })",
        "WebAssembly.instantiate(new Uint8Array(8))",
        "const { Module } = WebAssembly",
    ] {
        let report = hostile(LONG, source);
        assert_error(&report, "thrown", "Error: WebAssembly.");
        let message = report["message"].as_str().unwrap();
        assert!(message.ends_with("is not available: isotape cannot limit its memory yet"));
    }
    // Nothing leads from the object to the real one.
    let report = hostile(
        LONG,
        "[Reflect.ownKeys(WebAssembly).length, Object.getPrototypeOf(WebAssembly)]",
    );
    assert_value(&report, "[0,null]");
}

// Time.

#[test]
fn endless_programs_reach_the_wall_time() {
    for source in [
        "while (true) {}",
        "while (true) try { while (true) {} } catch {}",
        "function f() { try { while (true) {} } finally { f() } } f()",
        "(async () => { while (true) await 0 })()",
        "(function f() { Promise.resolve().then(f) })()",
        "/^(a+)+$/.test('a'.repeat(40) + 'b')",
        "Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0)",
        "new Promise(() => isotape.startTimer(() => {}, 1e9))",
        "new Promise(() => isotape.startTimer(() => {}, 0, true))",
        "new Promise(() => (function f() { isotape.startTimer(f, 0) })())",
    ] {
        assert_limit(&hostile(SHORT, source), "wall-time");
    }
}

/// `indexOf` is a loop inside V8 that never looks whether it should stop. The report comes
/// anyway, after the grace period.
#[test]
fn a_loop_inside_v8_loses_the_thread_and_nothing_else() {
    let report = hostile(
        SHORT,
        "isotape.write(1, 'before'); [].indexOf.call({ length: 2 ** 53 - 1 }, 1)",
    );
    assert_limit_leaked(&report, "wall-time");
    assert_eq!(report["stdout"], "before");
}

/// V8 looks for the stop only after many turns of a loop. Filling 4 MiB in each takes far
/// longer than the grace a stopped program gets.
#[test]
fn filling_random_bytes_in_a_loop_can_be_stopped() {
    let report = hostile(
        SHORT,
        "const bytes = new Uint8Array(4 << 20);
         while (true) try { isotape.fillRandom(bytes) } catch {}",
    );
    assert_limit(&report, "wall-time");
}

/// One array so large that filling it takes longer than the grace.
#[test]
fn filling_one_huge_array_with_random_bytes_can_be_stopped() {
    let program = file("isotape.fillRandom(new Uint8Array(2 ** 30))");
    let limits = ["--array-buffer-mib", "1024", "--wall-ms", SHORT];
    let output = worker(&limits).arg(&program).output().unwrap();
    std::fs::remove_file(program).unwrap();
    assert_limit(&reports(&output)[0], "wall-time");
}

// Stack.

#[test]
fn deep_recursion_is_an_error_of_the_program() {
    for source in [
        "function f() { return f() + 1 } f()",
        "/(a|b)*c/.test('ab'.repeat(5e6))",
        "eval('('.repeat(1e6))",
        "let a = []; for (let i = 0; i < 1e6; i++) a = [a]; String(a)",
        "const p = new Proxy({}, {}); Object.setPrototypeOf(p, p); p.x",
    ] {
        let report = hostile(LONG, source);
        assert_error(
            &report,
            "thrown",
            "RangeError: Maximum call stack size exceeded",
        );
    }
}

// What stays behind.

#[test]
fn a_poisoned_global_does_not_reach_the_next_program() {
    let report = hostile(
        LONG,
        "Object.prototype.poison = 1;
         Array.prototype.sort = () => 'poison';
         Array.prototype.push = () => { throw 'poison' };
         String.prototype.repeat = () => 'poison';
         Error.prototype.toString = () => 'poison';
         JSON.stringify = () => 'poison';
         globalThis.left = 1; var leftToo = 2;
         globalThis.ArrayBuffer = Object; globalThis.Uint8Array = Array;
         Object.freeze(globalThis);
         ({}).poison",
    );
    assert_value(&report, "1");
}

// Guest code while the host reads.

#[test]
fn reading_an_error_runs_no_guest_code() {
    // Each trap would write if it ran, and then never return.
    const TRAP: &str = "const trap = () => { isotape.write(2, 'ran'); while (true) {} };";
    for (source, message) in [
        (
            "throw new Proxy({}, { get: trap, has: trap, getPrototypeOf: trap, ownKeys: trap,
                                   getOwnPropertyDescriptor: trap })",
            "#<Object>",
        ),
        (
            "throw new Proxy(new Error('m'), { get: trap, getPrototypeOf: trap })",
            "",
        ),
        (
            "const e = new Error('m');
             for (const key of ['stack', 'message', 'name', 'toString', 'cause'])
               Object.defineProperty(e, key, { get: trap });
             throw e",
            "",
        ),
        ("throw { toString: trap, valueOf: trap }", ""),
        ("throw { [Symbol.toPrimitive]: trap }", ""),
        (
            "Error.prepareStackTrace = trap; throw new Error('m')",
            "Error: m",
        ),
        (
            "Error.prototype.toString = trap; throw new Error('m')",
            "Error: m",
        ),
        (
            "class E extends Error { get name() { return trap() } }
             throw new E('m')",
            "",
        ),
        (
            "Object.defineProperty(Object.prototype, 'constructor', { get: trap }); throw {}",
            "",
        ),
    ] {
        for thrown in [
            format!("{TRAP} {source}"),
            format!("(async () => {{ {TRAP} {source} }})()"),
        ] {
            let report = hostile(LONG, &thrown);
            assert_error(&report, "thrown", message);
            assert_eq!(report["stderr"], "", "{source}");
        }
        // As a rejection nobody handles.
        let unhandled = format!("(async () => {{ {TRAP} {source} }})(); 1");
        let report = hostile(LONG, &unhandled);
        assert_error(&report, "unhandled-rejection", message);
        assert_eq!(report["stderr"], "", "{source}");
    }
}

#[test]
fn a_huge_error_is_not_copied_out() {
    let report = hostile(LONG, "throw 'é' + 'ab'.repeat(2 ** 28 - 100)");
    let text = format!("é{}", "ab".repeat(4096));
    assert_eq!(report["message"], text[..=8192], "cut, not replaced");
    for source in [
        "throw 'a'.repeat(2 ** 20)",
        "throw new Error('a'.repeat(2 ** 20))",
        "eval('var ' + 'a'.repeat(2 ** 20) + ' = 1; throw new Error(\"m\".repeat(2 ** 20))')",
        "Promise.reject('a'.repeat(2 ** 20)); 1",
        "const f = { ['a'.repeat(2 ** 20)]() { throw 'x'.repeat(2 ** 20) } }; Object.values(f)[0]()",
    ] {
        let report = hostile(LONG, source);
        assert_eq!(report["outcome"], "error", "{report}");
        assert!(report.to_string().len() < 20_000, "{source}");
    }
}

/// `toJSON` and getters on the result do run. They are part of the program, with its limits.
#[test]
fn reading_the_result_stays_within_the_limits() {
    let report = hostile(SHORT, "({ toJSON() { while (true) {} } })");
    assert_limit(&report, "wall-time");
    // V8 forgets that it stopped a program once its promise jobs are left.
    let report = hostile(
        SHORT,
        "Promise.resolve().then(() => { while (true) {} }); ({ toJSON() { while (true) {} } })",
    );
    assert_limit(&report, "wall-time");
    let report = hostile(SHORT, "({ get a() { while (true) {} } })");
    assert_limit(&report, "wall-time");
    let report = hostile(
        LONG,
        "new Proxy({}, { ownKeys() { const a = []; while (true) a.push({ x: 'a'.repeat(1024) }) } })",
    );
    assert_limit(&report, "heap");
    let report = hostile(LONG, "({ toJSON() { throw new TypeError('mine') } })");
    assert_error(&report, "thrown", "TypeError: mine");
    let report = hostile(LONG, "'a'.repeat(2 ** 21)");
    assert_limit(&report, "result-size");
}

#[test]
fn a_thenable_result_is_not_called() {
    let report = hostile(
        LONG,
        "({ then() { isotape.write(2, 'ran'); while (true) {} }, a: 1 })",
    );
    assert_value(&report, "{\"a\":1}");
    assert_eq!(report["stderr"], "");
}

// Floods.

#[test]
fn output_over_the_limit_is_dropped_and_said_so() {
    let report = hostile(
        LONG,
        "for (let i = 0; i < 5000; i++) { isotape.write(1, 'x'.repeat(1000)); isotape.write(2, 'é') }
         isotape.write(1, new Uint8Array(1 << 21)); 'done'",
    );
    assert_value(&report, "\"done\"");
    assert_eq!(report["truncated"], true);
    let kept = |stream: &str| report[stream].as_str().unwrap().len();
    assert_eq!(kept("stdout") + kept("stderr"), 1 << 20);
}

/// These strings are put together from parts. V8 would lay out each in the heap to write it.
#[test]
fn output_that_is_dropped_takes_no_heap() {
    let report = hostile(
        LONG,
        "isotape.write(1, 'x'.repeat(1 << 21));
         const parts = Array.from('abcdefgh', (c) => c.repeat(20 << 20));
         for (const part of parts) isotape.write(2, part);
         parts.length",
    );
    assert_value(&report, "8");
    assert_eq!(report["stderr"], "");
}

#[test]
fn an_endless_flood_of_output_reaches_the_wall_time() {
    let report = hostile(SHORT, "while (true) isotape.write(1, 'x'.repeat(1000))");
    assert_limit(&report, "wall-time");
}

#[test]
fn one_timer_too_many_throws() {
    let report = hostile(LONG, "while (true) isotape.startTimer(() => {}, 1e6)");
    assert_error(
        &report,
        "thrown",
        "RangeError: isotape.startTimer: 10000 timers",
    );
    // Cleared ones do not count.
    let report = hostile(
        LONG,
        "for (let i = 0; i < 30000; i++) isotape.clearTimer(isotape.startTimer(() => {}, 1e6)); 1",
    );
    assert_value(&report, "1");
}

#[test]
fn operations_convert_nothing_and_refuse_what_they_do_not_take() {
    let report = hostile(
        LONG,
        "const trap = () => { while (true) {} };
         const bad = { toString: trap, valueOf: trap, [Symbol.toPrimitive]: trap };
         const errors = [];
         for (const [name, ...args] of [
           ['write', bad, 'x'], ['write', 1, bad], ['write', 3, 'x'], ['write'],
           ['fillRandom', bad], ['fillRandom', new ArrayBuffer(8)], ['fillRandom'],
           ['startTimer', bad, 1], ['startTimer', trap, bad], ['startTimer', trap, NaN],
           ['startTimer', trap, -1], ['startTimer', trap, 1e300], ['sharedBytes', bad],
         ]) try { isotape[name](...args); errors.push(name) } catch (e) { errors.push(e.name) }
         isotape.clearTimer(bad); isotape.clearTimer(-1); isotape.clearTimer(4e9);
         [new Set(errors).size, errors[0], isotape.sharedBytes('none') === undefined]",
    );
    assert_value(&report, "[1,\"TypeError\",true]");
}

// The command itself.

#[test]
fn a_program_can_come_from_stdin() {
    let mut child = worker(&[])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let source = b"isotape.write(1, 'out'); ({ a: [1, 2] })";
    child.stdin.take().unwrap().write_all(source).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        reports(&output),
        [json!({
            "outcome": "value",
            "json": "{\"a\":[1,2]}",
            "stdout": "out",
            "stderr": "",
            "truncated": false,
            "leaked": false,
        })]
    );
}

#[test]
fn a_wrong_option_is_refused() {
    for (args, message) in [
        (["--heap-mb", "64"], "there is no option --heap-mb"),
        (["--heap-mib", "lots"], "--heap-mib needs a whole number"),
        (["--heap-mib", "1"], "heap"),
    ] {
        let output = worker(&args).stdin(Stdio::null()).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        let said = String::from_utf8(output.stderr).unwrap();
        assert!(said.contains(message), "{said}");
    }
}
