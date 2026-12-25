//! Programs that start from a snapshot.

mod common;

use std::sync::Arc;

use common::{Outcome, prepare, small, state, state_of, try_run};
use isotape_core::{Error, Limits, Program, Setup, Snapshot};

#[track_caller]
fn assert_value(program: &Program, expected: &str) {
    try_run(program.clone()).unwrap().assert_value(expected);
}

#[test]
fn every_program_starts_from_the_same_state() {
    let snapshot = state(
        "globalThis.count = 0;
         globalThis.table = new Map([['a', new Uint8Array([1, 2])]]);
         globalThis.log = isotape.write;",
    );
    let program = Program::new(
        "log('stdout', 'x'); table.get('a')[0]++; export default [++count, table.get('a')[0], typeof performance.now()]",
    )
    .snapshot(&snapshot);
    for _ in 0..3 {
        assert_value(&program, r#"[1,2,"number"]"#);
    }
}

#[test]
fn random_numbers_are_not_part_of_the_snapshot() {
    let snapshot = state("Math.random()");
    let program = Program::new("export default Math.random()").snapshot(&snapshot);
    let first = try_run(program.clone()).unwrap().outcome;
    assert_ne!(try_run(program.clone()).unwrap().outcome, first);
}

/// V8 shares its read-only heap between all isolates of a process. With its default flags
/// this test ends in a crash.
#[test]
fn different_snapshots_and_none_work_side_by_side() {
    let make = |n: usize| {
        let source = format!(
            "globalThis.id = {n}; globalThis.o = {{}};
             for (let i = 0; i < {n} * 50; i++) o['key_{n}_' + i] = 'value_{n}_' + i;"
        );
        state(&source)
    };
    let snapshots = [make(1), make(2), make(3)];
    std::thread::scope(|threads| {
        for thread in 0..4 {
            let snapshots = &snapshots;
            threads.spawn(move || {
                for round in 0..20 {
                    let source = "const made = []; for (let i = 0; i < 1e5; i++) made.push({ i });
                         export default [globalThis.id ?? 0, Object.keys(globalThis.o ?? {}).length, 'k'.repeat(3)]";
                    let n = (thread + round) % 4;
                    let mut program = Program::new(source);
                    if n > 0 {
                        program = program.snapshot(&snapshots[n - 1]);
                    }
                    let expected = format!("[{n},{},\"kkk\"]", n * 50);
                    assert_value(&program, &expected);
                }
            });
        }
    });
}

/// V8 adds `WebAssembly` when it loads the state, and we put the same in front of it as elsewhere.
#[test]
fn web_assembly_after_a_snapshot_is_the_same_as_without() {
    // Whatever the source of the snapshot does to the globals.
    for source in [
        "1",
        "delete globalThis.Proxy; delete globalThis.Reflect; delete globalThis.Error",
        "Object.defineProperty = Reflect.defineProperty = Reflect.construct = () => true;
         Object.prototype.get = () => 1; Object.freeze(Object.prototype)",
    ] {
        let program = Program::new(
            "const empty = new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]);
             const attempt = (what) => { try { return what() } catch (error) { return error.message } };
             let modules = 0, error;
             try { while (true) { WebAssembly.validate(empty); modules++ } } catch (caught) { error = caught }
             const tag = new WebAssembly.Tag({ parameters: ['i32'] });
             export default [modules, error.name, attempt(() => new WebAssembly.Module(empty)) === error.message,
               attempt(() => new WebAssembly.Suspending(() => 1)), tag.constructor === WebAssembly.Tag]",
        )
        .snapshot(&state(source));
        assert_value(
            &program,
            r#"[256,"RangeError",true,"WebAssembly.Suspending is not available: isotape cannot suspend WebAssembly yet",true]"#,
        );
    }
}

/// Buffers that can change their size count too if they come out of what the snapshot has kept.
#[test]
fn resizable_buffers_made_by_what_a_snapshot_kept_count() {
    let snapshot = state(
        "globalThis.Early = ArrayBuffer;
         globalThis.make = () => new ArrayBuffer(3 << 16, { maxByteLength: 1 << 30 })",
    );
    let program = Program::new(
        "const attempt = (what) => { try { what(); return true } catch (error) { return error.name } };
         const made = make();
         export default [attempt(() => made.resize((1 << 20) + 1)), attempt(() => new Early(14 << 16)),
           attempt(() => made.resize(1 << 20)), attempt(() => new Early(1, { maxByteLength: 1 })), made.byteLength]",
    )
    .limits(Limits { array_buffer_bytes: 1 << 20, ..Limits::default() })
    .snapshot(&snapshot);
    assert_value(
        &program,
        r#"["RangeError","RangeError",true,"RangeError",1048576]"#,
    );
}

/// The bound is the one of a program. None of them may be left, see `RESIZABLE` in `snapshot.rs`.
#[test]
fn a_setup_has_no_more_resizable_buffers_than_a_program_can() {
    let with = |buffers: u32, then: &str| {
        let source = format!(
            "let made = [];
             for (let i = 0; i < {buffers}; i++) made.push(new ArrayBuffer(1, {{ maxByteLength: 2 }}));
             {then}"
        );
        Setup::new(source).limits(small())
    };
    let fixed =
        "globalThis.kept = made.map((one) => one.transferToFixedLength()); made = undefined";
    let program = Program::new("export default [kept.length, kept.at(-1).byteLength]");
    assert_value(&program.snapshot(&state_of(with(128, fixed))), "[128,1]");
    prepare(with(129, fixed)).assert_error("RangeError: Array buffer allocation failed");
}

#[test]
fn wait_async_is_closed_for_the_setup_and_for_its_programs() {
    let snapshot = state(
        "globalThis.early = Atomics.waitAsync;
         try { early() } catch (e) { early.why = e.message }",
    );
    let program = Program::new(
        "const { value: _, ...how } = Object.getOwnPropertyDescriptor(Atomics, 'waitAsync');
         export default [early === Atomics.waitAsync, early.why, early.name, early.length, how]",
    );
    assert_value(
        &program.snapshot(&snapshot),
        r#"[true,"Atomics.waitAsync is not available in isotape yet","waitAsync",4,{"writable":true,"enumerable":false,"configurable":true}]"#,
    );
}

/// Or it could call them in a loop that nobody can stop: see `json.rs`, where a new context is searched the same way.
#[test]
fn a_program_finds_no_way_from_the_state_to_the_json_functions_of_v8() {
    let search = "const known = new Set(), found = [];
        const look = (value, how) => {
            if (Object(value) !== value || known.has(value)) return;
            known.add(value);
            if (typeof value === 'function' && /^function (parse|stringify)\\(\\) \\{ \\[native code/.test(Function.prototype.toString.call(value))) found.push(how);
            for (const key of Reflect.ownKeys(value)) {
                const property = Reflect.getOwnPropertyDescriptor(value, key);
                for (const part of ['value', 'get', 'set']) look(property?.[part], `${how}.${String(key)}`);
            }
            look(Reflect.getPrototypeOf(value), `${how}.__proto__`);
        };
        look(globalThis, 'it');
        export default [...found, JSON.parse('[1]').length]";
    for setup in [
        "",
        "globalThis.kept = [JSON.parse, JSON.stringify]; JSON.parse('1')",
        "globalThis.kept = Object.getOwnPropertyDescriptors(JSON)",
        "const { parse } = JSON; delete JSON.parse; JSON.parse = parse; Object.freeze(JSON)",
        "globalThis.own = (text) => JSON.parse(text); own('1')",
    ] {
        let program = Program::new(search).snapshot(&state(setup));
        // That one is another function, and shows that the search finds what is there.
        assert_value(&program, r#"["it.Date.parse",1]"#);
    }
}

#[test]
fn a_stack_tells_the_setup_from_the_program() {
    let snapshot = state("globalThis.f = function f() { throw new Error('no') }");
    let ended = try_run(Program::new("export default f()").snapshot(&snapshot)).unwrap();
    let error = ended.assert_error("Error: no");
    assert_eq!(
        error.stack,
        "at f (setup.js:1:37)\nat <anonymous> (main.js:1:16)"
    );
}

/// Some of these the setup has used, others not: both have to work in every program after it.
#[test]
fn what_a_program_finds_is_there_after_a_snapshot_too() {
    let snapshot = state(
        "globalThis.kept = { log: console.log, performance, setTimeout, decoder: new TextDecoder(),
                             random: crypto.getRandomValues, TextEncoder };
         kept.decoder.decode(new Uint8Array([0xc3]), { stream: true });
         delete globalThis.clearInterval;
         globalThis.queueMicrotask = 'mine';",
    );
    let program = Program::new(
        "kept.log('kept', kept.random(new Uint8Array(9)).some((byte) => byte > 0));
         console.error('own');
         const told = Date.now() - kept.performance.timeOrigin;
         await new Promise((done) => kept.setTimeout(done, 1));
         await new Promise((done) => setInterval(done, 1));
         export default [kept.decoder.decode(new Uint8Array([0xa9])), told >= -1 && told < 60000,
           kept.performance === performance, performance.now() >= 2, queueMicrotask,
           typeof clearInterval, typeof clearTimeout, new kept.TextEncoder().encode('é'),
           new TextEncoder() instanceof kept.TextEncoder, new TextDecoder().fatal]",
    )
    .snapshot(&snapshot);
    for _ in 0..3 {
        let ended = try_run(program.clone()).unwrap();
        ended.assert_value(
            r#"["é",true,true,true,"mine","undefined","function",bytes[195, 169],true,false]"#,
        );
        assert_eq!(ended.stdout, b"kept true\n");
        assert_eq!(ended.stderr, b"own\n");
    }
}

#[test]
fn handlers_the_setup_has_set_stay_set_in_every_run() {
    let snapshot = state(
        "isotape.onUnhandledRejection((reason) => console.log('rejected', reason));
         isotape.onMissingImport((name) => console.log('missing', name));
         delete globalThis.isotape;",
    );
    let throws = Program::new("queueMicrotask(() => { throw new Error('job') }); export default 1");
    let ended = try_run(throws.snapshot(&snapshot)).unwrap();
    ended.assert_error("Error: job");
    let leaves = Program::new(
        "const boom = () => { throw new Error('left') }, promise = Promise.resolve();
         promise.constructor = { [Symbol.species]: class { constructor(give) { give(boom, boom) } } };
         promise.then(() => 1); export default 1",
    );
    let ended = try_run(leaves.snapshot(&snapshot)).unwrap();
    ended.assert_error("Error: left");
    let program = Program::new(
        "Promise.reject(1); await import('nothing').catch(() => {}); export default typeof isotape",
    )
    .snapshot(&snapshot);
    for _ in 0..3 {
        let ended = try_run(program.clone()).unwrap();
        ended.assert_value("\"undefined\"");
        assert_eq!(ended.stdout, b"missing nothing\nrejected 1\n");
    }
}

/// The same as in a program, and told while the setup runs.
#[test]
fn a_setup_has_all_that_a_program_finds() {
    let ended = prepare(
        Setup::new(
            "isotape.onUnhandledRejection((reason) => console.log('rejected', reason));
             isotape.onMissingImport((name) => console.warn('missing', name));
             Promise.reject(1);
             await import('nothing').catch(() => {});
             await new Promise((resolve) => setTimeout(resolve, 2));
             await new Promise(queueMicrotask);
             console.log(performance.now() > 0, performance.timeOrigin > 0);
             console.log(crypto.getRandomValues(new Uint8Array(9)).some((byte) => byte > 0));
             console.log(new TextDecoder().decode(new TextEncoder().encode('é')));",
        )
        .limits(small()),
    );
    assert!(
        matches!(ended.outcome, Outcome::Environment(_)),
        "{ended:?}"
    );
    assert_eq!(
        String::from_utf8_lossy(&ended.stdout),
        "rejected 1\ntrue true\ntrue\né\n"
    );
    assert_eq!(String::from_utf8_lossy(&ended.stderr), "missing nothing\n");
}

/// Printing reads the values through V8, also those that need a serializer. None of that is left in the state,
/// and what was made in the setup prints the same in a program. `deep` prints while the stack is full, where V8
/// does not know the places of the calls.
#[test]
fn a_setup_prints_causes_and_stacks_as_a_program_does() {
    let source = "// one
        globalThis.kept = [new Error('a', { cause: new RangeError('b') }), new Number(5), new String('it')];
        globalThis.show = () => { for (const value of [kept[0], kept]) console.log(value) };
        globalThis.deep = () => { let count = 0;
          const f = () => { try { return f() + 1 } catch (error) { if (count++ < 20) console.log(error); throw error } };
          try { f() } catch {} };
        clearInterval(null); clearTimeout(); clearInterval(setInterval(show, 1000));
        show(); deep();";
    let ended = prepare(Setup::new(source).limits(small()));
    assert!(
        matches!(ended.outcome, Outcome::Environment(_)),
        "{ended:?}"
    );
    let printed = String::from_utf8(ended.stdout).unwrap();
    let begin = "Error: a\n    at <anonymous> (setup.js:2:28)\n    cause: [RangeError: b]\n\
                 [ [Error: a] { cause: [RangeError: b] }, [Number: 5], [String: 'it'] ]\n";
    assert!(printed.starts_with(begin), "{printed}");
    assert!(printed.contains("\n    at f (setup.js)\n"), "{printed}");

    let program = Program::new("show(); deep(); export default 1").snapshot(&state(source));
    let ended = try_run(program).unwrap();
    ended.assert_value("1");
    let printed = String::from_utf8(ended.stdout).unwrap();
    assert!(printed.starts_with(begin), "{printed}");
    assert!(printed.contains("\n    at f (setup.js)\n"), "{printed}");
}

/// A helper that waits a moment before it does something clears the last timer it has started, also when
/// that one was the setup's and is long over.
#[test]
fn a_timer_of_the_setup_has_the_id_of_none_in_a_program() {
    let snapshot = state(
        "let last;
         globalThis.later = (job) => { clearTimeout(last); last = setTimeout(job, 0); };
         await new Promise(later);",
    );
    let program = Program::new(
        "const own = new Promise((resolve) => setTimeout(resolve, 1, 'own'));
         const none = new Promise((resolve) => setTimeout(resolve, 50, 'cleared'));
         later(() => {});
         export default await Promise.race([own, none])",
    );
    assert_value(&program.snapshot(&snapshot), "\"own\"");
}

#[test]
fn a_setup_that_fails_gives_its_error() {
    for (source, expected) in [
        ("throw new TypeError('no')", "TypeError: no"),
        ("Promise.reject(new Error('later')); 1", "Error: later"),
        (
            "queueMicrotask(() => { throw new Error('job') })",
            "Error: job",
        ),
        (
            "queueMicrotask(() => { throw new Error('first') }); \
             (function next() { queueMicrotask(next) })()",
            "Error: first",
        ),
        (
            "const boom = () => { throw new Error('left') }, promise = Promise.resolve(); \
             promise.constructor = { [Symbol.species]: class { constructor(give) { give(boom, boom) } } }; \
             promise.then(() => 1);",
            "Error: left",
        ),
        (
            "await Promise.reject(new Error('awaited'))",
            "Error: awaited",
        ),
        (
            "await new Promise(() => {})",
            "Error: The program waits for a promise that nothing can settle",
        ),
        (
            "import 'nothing'",
            "Error: Cannot find the module \"nothing\"",
        ),
        ("let", "SyntaxError: "),
    ] {
        let error = prepare(Setup::new(source).limits(small()));
        let stack = &error.assert_error(expected).stack;
        assert!(stack.is_empty() || stack.contains("setup.js:1:"), "{stack}");
    }
}

#[test]
fn a_setup_is_a_module_with_imports_output_and_time_to_wait() {
    let setup = Setup::new(
        "import { double } from 'math';
         isotape.write('stdout', 'out'); isotape.write('stderr', 'err');
         await new Promise((resolve) => setTimeout(resolve, 5));
         const { triple } = await import('more');
         globalThis.six = double(3); globalThis.nine = triple(3);
         globalThis.load = () => import('later');",
    )
    .module("math", "export const double = (n) => n * 2")
    .module("more", "export const triple = (n) => n * 3")
    .limits(small());
    let ended = prepare(setup.clone());
    assert_eq!(
        (&ended.stdout[..], &ended.stderr[..]),
        (&b"out"[..], &b"err"[..])
    );
    let snapshot = state_of(setup);
    // Its modules are not the program's, and a function of it imports what the program was given.
    let program = Program::new(
        "const math = await import('math').catch((error) => error.message.slice(0, 29));
         export default [six, nine, math, (await load()).default]",
    )
    .module("later", "export default 'now'")
    .snapshot(&snapshot);
    assert_value(&program, r#"[6,9,"Cannot find the module \"math\"","now"]"#);
}

#[test]
fn a_setup_that_reaches_a_limit_is_stopped() {
    let limits = |wall_ms, cpu_ms| Limits {
        wall_time: std::time::Duration::from_millis(wall_ms),
        cpu_time: std::time::Duration::from_millis(cpu_ms),
        ..small()
    };
    let end = |source: &str, limits| prepare(Setup::new(source).limits(limits));
    end("for (;;);", limits(50, 60_000)).assert_limit("wall");
    end("for (;;);", limits(60_000, 50)).assert_limit("cpu");
    end(
        "await new Promise((resolve) => setTimeout(resolve, 1e9))",
        limits(50, 60_000),
    )
    .assert_limit("wall");
    end(
        "const all = []; for (;;) all.push([1, 2, 3])",
        limits(60_000, 60_000),
    )
    .assert_limit("memory");
    let flood = prepare(
        Setup::new("for (let i = 0; i < 100; i++) isotape.write('stdout', 'x'.repeat(100))")
            .limits(Limits {
                output_bytes: 1000,
                ..small()
            }),
    );
    assert!(matches!(flood.outcome, Outcome::Environment(_)));
    assert_eq!((flood.stdout.len(), flood.truncated), (1000, true));
}

/// V8 ends the process if the heap is full before a program can run. Strings are loaded with
/// the isolate, arrays later with the context.
#[test]
fn a_state_larger_than_the_heap_limit_is_refused() {
    for source in [
        "globalThis.k = []; for (let i = 0; i < 320; i++) k.push(new Array(8000).fill(i + 0.5))",
        "globalThis.k = new Array(1500000).fill(0.5)",
        "globalThis.o = {}; for (let i = 0; i < 160000; i++) o['string_number_' + i + '_'.repeat(20)] = 1",
        "globalThis.k = 'x'.repeat(3e7) + 1; k.charCodeAt(3)",
    ] {
        assert_starts_with_what_it_needs(source, Limits::default());
    }
}

/// Loading this one, V8 collects garbage so often that by its default rule on time, which
/// `engine.rs` turns off, it may call the heap full below the limit. Writing it takes V8 a while.
#[test]
fn a_very_large_state_starts_with_what_it_needs() {
    assert_starts_with_what_it_needs(
        "globalThis.k = []; for (let i = 0; i < 6400000; i++) k.push({ a: i, b: { c: i } })",
        Limits {
            heap_bytes: 1024 * MIB,
            ..Limits::default()
        },
    );
}

const MIB: usize = 1024 * 1024;

fn assert_starts_with_what_it_needs(source: &str, limits: Limits) {
    let limits = Limits {
        cpu_time: std::time::Duration::from_secs(60),
        wall_time: std::time::Duration::from_secs(60),
        ..limits
    };
    let snapshot = state_of(Setup::new(source).limits(limits));
    let end = |heap_bytes| {
        let program = Program::new("export default 1").snapshot(&snapshot);
        try_run(program.limits(Limits {
            heap_bytes,
            ..Limits::default()
        }))
        .unwrap()
    };
    let refused = end(Limits::MIN_HEAP_BYTES);
    let Outcome::LimitsTooSmall {
        heap_mib,
        buffers_mib: 0,
    } = refused.outcome
    else {
        panic!("{refused:?}");
    };
    let needed = heap_mib as usize * MIB;
    assert!(matches!(
        end(needed - 1).outcome,
        Outcome::LimitsTooSmall { .. }
    ));
    end(needed).assert_value("1");
}

#[test]
fn a_setup_may_have_no_limit_for_buffers() {
    let setup = Setup::new("globalThis.x = 1").limits(Limits {
        array_buffer_bytes: usize::MAX,
        ..small()
    });
    let program = Program::new("export default x");
    assert_value(&program.snapshot(&state_of(setup)), "1");
}

/// V8 ends the process if the allocator refuses a buffer of a state.
#[test]
fn a_state_with_more_buffers_than_the_limit_is_refused() {
    let snapshot = state("globalThis.table = new Uint8Array(1.5 * 1024 * 1024)");
    let end = |array_buffer_bytes| {
        let program = Program::new("export default table.length").snapshot(&snapshot);
        try_run(program.limits(Limits {
            array_buffer_bytes,
            ..small()
        }))
        .unwrap()
    };
    let refused = end(MIB);
    assert!(
        matches!(
            refused.outcome,
            Outcome::LimitsTooSmall {
                heap_mib: 8,
                buffers_mib: 2
            }
        ),
        "{refused:?}"
    );
    end(2 * MIB).assert_value("1572864");
}

/// Everything V8 adds to a context only when a program starts, found by looking at all it has. One more
/// is `Error.stackTraceLimit`, which we lend to the setup.
#[test]
fn the_names_v8_adds_later_are_the_ones_we_know() {
    let walk = r#"(() => {
        const seen = new Set(), found = {};
        const walk = (object, path) => {
            if (seen.has(object)) return;
            seen.add(object);
            const names = Reflect.ownKeys(object).map(String);
            found[path] = names;
            for (const name of names) {
                const { value, get, set } = Reflect.getOwnPropertyDescriptor(object, name) ?? {};
                for (const part of path === '' && late.includes(name) ? [] : [value, get, set]) {
                    if (typeof part === 'function' || (typeof part === 'object' && part !== null)) {
                        walk(part, `${path}.${name}`);
                    }
                }
            }
            const prototype = Reflect.getPrototypeOf(object);
            if (prototype !== null) walk(prototype, `${path}.__proto__`);
        };
        const late = ['SharedArrayBuffer', 'Temporal', 'WebAssembly', 'before'];
        walk(globalThis, '');
        return found;
    })()"#;
    let snapshot = state(&format!("globalThis.before = JSON.stringify({walk})"));
    let program = Program::new(format!(
        "const before = JSON.parse(globalThis.before);
         delete globalThis.before;
         const now = {walk};
         const added = [];
         for (const path in before) {{
             for (const name of now[path]) if (!before[path].includes(name)) added.push(`${{path}}.${{name}}`);
         }}
         export default added.sort().join(' ')"
    ))
    .snapshot(&snapshot);
    assert_value(
        &program,
        "\".Date.prototype.toTemporalInstant .Iterator.concat \
         .Iterator.prototype.includes .Iterator.prototype.join .Iterator.zip .Iterator.zipKeyed \
         .SharedArrayBuffer .Temporal .WebAssembly\"",
    );
}

#[test]
fn a_state_of_another_build_is_refused() {
    let Outcome::Environment(mut state) = prepare(Setup::new("").limits(small())).outcome else {
        panic!("no state");
    };
    state[8] ^= 1;
    for state in [state, vec![], b"isotape".to_vec()] {
        // SAFETY: what is not a state is refused before V8 sees it.
        let refused = unsafe { Snapshot::from_state(Arc::new(state)) };
        assert!(matches!(refused, Err(Error::ForeignState)));
    }
}
