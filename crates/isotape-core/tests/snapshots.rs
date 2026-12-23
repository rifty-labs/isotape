//! Programs that start from a snapshot, and bytes that programs share.

mod common;

use common::try_run;
use isotape_core::{Error, Limits, Program, SharedBytes, Snapshot};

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
        "log(1, 'x'); table.get('a')[0]++; export default [++count, table.get('a')[0], typeof isotape.now()]",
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
        .snapshot(&Snapshot::build(source).unwrap());
        assert_value(
            &program,
            r#"[256,"RangeError",true,"WebAssembly.Suspending is not available: isotape cannot suspend WebAssembly yet",true]"#,
        );
    }
}

/// Buffers that can change their size count too, those that come out of the snapshot and those that come
/// out of what the snapshot has kept.
#[test]
fn resizable_buffers_of_a_snapshot_count() {
    let snapshot = Snapshot::build(
        "globalThis.Early = ArrayBuffer;
         globalThis.kept = new ArrayBuffer(3 << 16, { maxByteLength: 1 << 30 });
         new Uint8Array(kept)[5] = 7",
    )
    .unwrap();
    let program = Program::new(
        "const attempt = (what) => { try { what(); return true } catch (error) { return error.name } };
         const before = [kept.resizable, kept.byteLength, new Uint8Array(kept)[5]];
         export default [before, attempt(() => kept.resize((1 << 20) + 1)), attempt(() => new Early(14 << 16)),
           attempt(() => kept.resize(1 << 20)), attempt(() => new Early(1, { maxByteLength: 1 })), kept.byteLength]",
    )
    .limits(Limits { array_buffer_bytes: 1 << 20, ..Limits::default() })
    .snapshot(&snapshot);
    assert_value(
        &program,
        r#"[[true,196608,7],"RangeError","RangeError",true,"RangeError",1048576]"#,
    );
}

/// V8 ends the process if there is no room for a buffer of a snapshot. So setup code gets no more of them than a
/// program can have.
#[test]
fn a_snapshot_has_no_more_resizable_buffers_than_a_program_can() {
    let with = |buffers: u32| {
        Snapshot::build(&format!(
            "globalThis.kept = [];
             for (let i = 0; i < {buffers}; i++) kept.push(new ArrayBuffer(1, {{ maxByteLength: 2 }}))"
        ))
    };
    let program = "export default [kept.length, kept.at(-1).byteLength]";
    let program = Program::new(program).snapshot(&with(128).unwrap());
    assert_value(&program, "[128,1]");
    let Err(Error::SnapshotSource(error)) = with(129) else {
        panic!("129 buffers are too many");
    };
    assert!(format!("{error:?}").contains("RangeError"), "{error:?}");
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

/// The setup has none either, and none comes back when V8 loads the state.
#[test]
fn there_is_no_console_in_a_snapshot() {
    let snapshot = Snapshot::build("globalThis.had = typeof console").unwrap();
    let program = Program::new("export default [had, typeof console]").snapshot(&snapshot);
    assert_value(&program, r#"["undefined","undefined"]"#);
}

#[test]
fn a_source_that_fails_gives_its_error() {
    for (source, expected) in [
        ("throw new Error('no')", "no"),
        ("Promise.reject(new Error('later')); 1", "later"),
        (
            "isotape.now()",
            "isotape.now works only in a running program, not while a snapshot is built",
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

#[test]
fn writes_to_shared_bytes_stay_in_the_run() {
    // Three pages of 16 KiB, as macOS has them, the last one not full.
    let bytes = SharedBytes::new(&[7; 40_000]).unwrap();
    let program = Program::new(
        "const b = isotape.sharedBytes('b'), before = [b.every((x) => x === 7), b.length];
         b[39999] = 1;
         const onePage = [b[0], b[39999]];
         b.fill(1);
         export default [before, onePage, b[0], isotape.sharedBytes('b') === b, isotape.sharedBytes('c') === undefined]",
    )
    .shared_bytes("b", &bytes);
    std::thread::scope(|threads| {
        for _ in 0..4 {
            threads.spawn(|| {
                for _ in 0..5 {
                    assert_value(&program, "[[true,40000],[7,1],1,true,true]");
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
        Program::new(
            "export default [isotape.sharedBytes('some')[2], isotape.sharedBytes('none').length]",
        )
        .shared_bytes("some", &some)
        .shared_bytes("none", &none)
    };
    assert_value(&program, "[99,0]");
}
