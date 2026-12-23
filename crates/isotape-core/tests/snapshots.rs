//! Programs that start from a snapshot, and bytes that programs share.

mod common;

use std::sync::Arc;

use common::try_run;
use isotape_core::{Error, Input, Limits, Program, SharedBytes, Snapshot};

#[track_caller]
fn assert_value(program: &Program, expected: &str) {
    try_run(program.clone()).unwrap().assert_value(expected);
}

#[test]
fn every_program_starts_from_the_same_state() {
    let snapshot = Snapshot::build(
        "globalThis.count = 0;
         globalThis.table = new Map([['a', new Uint8Array([1, 2])]]);
         globalThis.log = isotape.write;",
    )
    .unwrap();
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
    let snapshot = Snapshot::build("Math.random()").unwrap();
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
        Snapshot::build(&source).unwrap()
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

#[test]
fn memory_that_cannot_be_limited_is_closed_in_a_snapshot_too() {
    // Whatever the source of the snapshot does to the globals we close them with.
    for source in [
        "1",
        "globalThis.Early = ArrayBuffer; globalThis.buffer = new ArrayBuffer(8)",
        "delete globalThis.Proxy; delete globalThis.Reflect; delete globalThis.RangeError",
        "Object.defineProperty = Reflect.defineProperty = Reflect.deleteProperty = () => true;
         Object.prototype.get = () => 1; Object.freeze(Object.prototype)",
    ] {
        let program = Program::new(
            "const options = { maxByteLength: 16 };
             const attempts = [
               () => new ArrayBuffer(8, options),
               () => new SharedArrayBuffer(8, options),
               () => new (globalThis.Early ?? ArrayBuffer)(8, options),
               () => new (globalThis.buffer ?? new ArrayBuffer(8)).constructor(8, options),
               () => new WebAssembly.Memory({ initial: 1 }),
             ].map((attempt) => { try { return attempt().byteLength } catch (e) { return /cannot limit (its|their) memory yet$/.test(e.message) } });
             export default [...new Set(attempts)]",
        )
        .snapshot(&Snapshot::build(source).unwrap());
        assert_value(&program, "[true]");
    }
}

#[test]
fn a_stack_tells_the_setup_from_the_program() {
    let snapshot =
        Snapshot::build("globalThis.f = function f() { throw new Error('no') }").unwrap();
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
    let snapshot = Snapshot::build(
        "globalThis.kept = { log: console.log, performance, setTimeout, decoder: new TextDecoder(),
                             random: crypto.getRandomValues, TextEncoder };
         kept.decoder.decode(new Uint8Array([0xc3]), { stream: true });
         delete globalThis.clearInterval;
         globalThis.queueMicrotask = 'mine';",
    )
    .unwrap();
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
    let snapshot = Snapshot::build(
        "isotape.onUnhandledRejection((reason) => console.log('rejected', reason));
         isotape.onMissingImport((name) => console.log('missing', name));
         delete globalThis.isotape;",
    )
    .unwrap();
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

#[test]
fn a_source_that_fails_gives_its_error() {
    for (source, expected) in [
        ("throw new Error('no')", "no"),
        ("Promise.reject(new Error('later')); 1", "later"),
        ("queueMicrotask(() => { throw new Error('job') })", "job"),
        (
            "queueMicrotask(() => { throw new Error('first') });
             (function next() { queueMicrotask(next) })()",
            "first",
        ),
        (
            "const boom = () => { throw new Error('left') }, promise = Promise.resolve();
             promise.constructor = { [Symbol.species]: class { constructor(give) { give(boom, boom) } } };
             promise.then(() => 1);",
            "left",
        ),
        (
            "performance.now()",
            "performance.now works only in a running program, not while a snapshot is built",
        ),
    ] {
        match Snapshot::build(source) {
            Err(Error::SnapshotSource(error)) => assert_eq!(error.message, expected),
            Err(other) => panic!("{source}: {other}"),
            Ok(_) => panic!("{source}: built"),
        }
    }
}

/// V8 ends the process if the heap is full before a program can run. Strings are loaded with
/// the isolate, arrays later with the context.
#[test]
fn a_snapshot_larger_than_the_heap_limit_is_refused() {
    for source in [
        "globalThis.k = []; for (let i = 0; i < 320; i++) k.push(new Array(8000).fill(i + 0.5))",
        "globalThis.k = new Array(1500000).fill(0.5)",
        "globalThis.o = {}; for (let i = 0; i < 160000; i++) o['string_number_' + i + '_'.repeat(20)] = 1",
        "globalThis.k = 'x'.repeat(3e7) + 1; k.charCodeAt(3)",
    ] {
        assert_starts_with_what_it_needs(source);
    }
}

/// Loading this one, V8 collects garbage so often that by its default rule on time, which
/// `engine.rs` turns off, it may call the heap full below the limit. Writing it takes V8 a while.
#[test]
fn a_very_large_snapshot_starts_with_what_it_needs() {
    assert_starts_with_what_it_needs(
        "globalThis.k = []; for (let i = 0; i < 6400000; i++) k.push({ a: i, b: { c: i } })",
    );
}

fn assert_starts_with_what_it_needs(source: &str) {
    let snapshot = Snapshot::build(source).unwrap();
    let with = |heap_bytes| {
        Program::new("export default 1")
            .snapshot(&snapshot)
            .limits(Limits {
                heap_bytes,
                ..Limits::default()
            })
    };
    let refused = try_run(with(Limits::MIN_HEAP_BYTES));
    let Err(Error::SnapshotHeap { needed, .. }) = refused else {
        panic!("{refused:?}");
    };
    assert!(try_run(with(needed - 1)).is_err());
    assert_value(&with(needed), "1");
}

/// V8 ends the process if the allocator refuses a buffer of a snapshot.
#[test]
fn a_snapshot_with_more_buffers_than_the_limit_is_refused() {
    let snapshot = Snapshot::build("globalThis.table = new Uint8Array(1000)").unwrap();
    let with = |array_buffer_bytes| {
        Program::new("export default table.length")
            .snapshot(&snapshot)
            .limits(Limits {
                array_buffer_bytes,
                ..Limits::default()
            })
    };
    let refused = try_run(with(999));
    assert!(matches!(
        refused,
        Err(Error::SnapshotBuffers {
            needed: 1000,
            limit: 999
        })
    ));
    assert_value(&with(1000), "1000");
}

/// V8 would add its own next to them, for a program to find once it deletes these.
#[test]
fn a_snapshot_that_defines_what_v8_adds_later_is_refused() {
    for name in ["SharedArrayBuffer", "WebAssembly"] {
        for source in [
            format!("globalThis.{name} = undefined"),
            format!("globalThis.{name} ??= class {{}}"),
            format!("var {name}"),
            format!("Object.defineProperty(globalThis, '{name}', {{ value: 1 }})"),
        ] {
            let built = Snapshot::build(&source);
            assert!(
                matches!(built, Err(Error::SnapshotReservedName)),
                "{source}"
            );
        }
    }
    Snapshot::build("globalThis.WebAssembly = 1; delete globalThis.WebAssembly").unwrap();
}

/// An array of shared bytes with these ids, as docs/protocol.md writes it.
fn shared(ids: &[u8]) -> Input {
    let mut message = vec![10, ids.len() as u8];
    message.extend(ids.iter().flat_map(|&id| [12, id]));
    Input::in_message(&Arc::new(message), 0)
}

#[test]
fn writes_to_shared_bytes_stay_in_the_run() {
    // Three pages of 16 KiB, as macOS has them, the last one not full.
    let bytes = SharedBytes::new(&[7; 40_000]).unwrap();
    let program = Program::new(
        "export default ([b, again]) => {
           const before = [b.every((x) => x === 7), b.length];
           b[39999] = 1;
           const onePage = [b[0], b[39999]];
           b.fill(1);
           return [before, onePage, b[0], again === b];
         }",
    )
    .shared_bytes(5, &bytes)
    .input(shared(&[5, 5]));
    std::thread::scope(|threads| {
        for _ in 0..4 {
            threads.spawn(|| {
                for _ in 0..5 {
                    assert_value(&program, "[[true,40000],[7,1],1,true]");
                }
            });
        }
    });
}

#[test]
fn shared_bytes_may_be_empty_and_outlive_their_handle() {
    let program = {
        let some = SharedBytes::new(b"abc").unwrap();
        let none = SharedBytes::new(b"").unwrap();
        Program::new("export default ([some, none]) => [some[2], none.length]")
            .shared_bytes(1, &some)
            .shared_bytes(2, &none)
            .input(shared(&[1, 2]))
    };
    assert_value(&program, "[99,0]");
}
