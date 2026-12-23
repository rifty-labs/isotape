//! Programs that start from a snapshot, and bytes that programs share.

use isotape_core::{Error, Limit, Limits, Outcome, Program, SharedBytes, Snapshot, Worker};

#[track_caller]
fn assert_value(worker: &mut Worker, program: &Program, json: &str) {
    let report = worker.run(program).unwrap();
    assert_eq!(report.outcome, Outcome::Value(Some(json.into())));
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
        "log(1, 'x'); table.get('a')[0]++; [++count, table.get('a')[0], typeof isotape.now()]",
    )
    .snapshot(&snapshot);
    let mut worker = Worker::new();
    for _ in 0..3 {
        assert_value(&mut worker, &program, r#"[1,2,"number"]"#);
    }
}

#[test]
fn random_numbers_are_not_part_of_the_snapshot() {
    let snapshot = Snapshot::build("Math.random()").unwrap();
    let program = Program::new("Math.random()").snapshot(&snapshot);
    let mut worker = Worker::new();
    let first = worker.run(&program).unwrap().outcome;
    assert_ne!(worker.run(&program).unwrap().outcome, first);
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
                let mut worker = Worker::new();
                for round in 0..20 {
                    let source = "const made = []; for (let i = 0; i < 1e5; i++) made.push({ i });
                         [globalThis.id ?? 0, Object.keys(globalThis.o ?? {}).length, 'k'.repeat(3)]";
                    let n = (thread + round) % 4;
                    let mut program = Program::new(source);
                    if n > 0 {
                        program = program.snapshot(&snapshots[n - 1]);
                    }
                    let expected = format!("[{n},{},\"kkk\"]", n * 50);
                    assert_value(&mut worker, &program, &expected);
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
             [...new Set(attempts)]",
        )
        .snapshot(&Snapshot::build(source).unwrap());
        assert_value(&mut Worker::new(), &program, "[true]");
    }
}

#[test]
fn a_source_that_fails_gives_its_error() {
    for (source, expected) in [
        ("throw new Error('no')", "Error: no"),
        ("Promise.reject(new Error('later')); 1", "Error: later"),
        (
            "isotape.now()",
            "Error: isotape.now works only in a running program, not while a snapshot is built",
        ),
    ] {
        match Snapshot::build(source) {
            Err(Error::SnapshotSource(error)) => assert_eq!(error.message, expected),
            Err(other) => panic!("{source}: {other}"),
            Ok(_) => panic!("{source}: built"),
        }
    }
}

#[test]
fn a_snapshot_larger_than_the_heap_limit_is_a_heap_limit() {
    let snapshot = Snapshot::build(
        "globalThis.k = []; for (let i = 0; i < 320; i++) k.push(new Array(8000).fill(i + 0.5))",
    )
    .unwrap();
    // It is over the limit before it starts, and is stopped all the same.
    let small = Program::new("while (true) {}")
        .snapshot(&snapshot)
        .limits(Limits {
            heap_bytes: Limits::MIN_HEAP_BYTES,
            ..Limits::default()
        });
    let mut worker = Worker::new();
    let report = worker.run(&small).unwrap();
    assert_eq!(report.outcome, Outcome::Limit(Limit::Heap));
    assert!(!report.leaked);
    assert_value(
        &mut worker,
        &Program::new("k.length").snapshot(&snapshot),
        "320",
    );
}

/// V8 ends the process if the allocator refuses a buffer of a snapshot.
#[test]
fn a_snapshot_with_more_buffers_than_the_limit_is_refused() {
    let snapshot = Snapshot::build("globalThis.table = new Uint8Array(1000)").unwrap();
    let with = |array_buffer_bytes| {
        Program::new("table.length")
            .snapshot(&snapshot)
            .limits(Limits {
                array_buffer_bytes,
                ..Limits::default()
            })
    };
    let mut worker = Worker::new();
    let refused = worker.run(&with(999));
    assert!(matches!(
        refused,
        Err(Error::SnapshotBuffers {
            needed: 1000,
            limit: 999
        })
    ));
    assert_value(&mut worker, &with(1000), "1000");
}

#[test]
fn a_snapshot_no_program_could_start_from_is_refused() {
    for name in ["SharedArrayBuffer", "WebAssembly"] {
        let source = format!("Object.defineProperty(globalThis, '{name}', {{ value: 1 }})");
        assert!(matches!(
            Snapshot::build(&source),
            Err(Error::SnapshotNotLoaded)
        ));
    }
}

#[test]
fn writes_to_shared_bytes_stay_in_the_run() {
    let bytes = SharedBytes::new(&[7; 10_000]).unwrap();
    let program = Program::new(
        "const b = isotape.sharedBytes('b'), before = [b[0], b[9999], b.length];
         b.fill(1);
         [before, b[0], isotape.sharedBytes('b') === b, isotape.sharedBytes('c') === undefined]",
    )
    .shared_bytes("b", &bytes);
    std::thread::scope(|threads| {
        for _ in 0..4 {
            threads.spawn(|| {
                let mut worker = Worker::new();
                for _ in 0..5 {
                    assert_value(&mut worker, &program, "[[7,7,10000],1,true,true]");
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
        Program::new("[isotape.sharedBytes('some')[2], isotape.sharedBytes('none').length]")
            .shared_bytes("some", &some)
            .shared_bytes("none", &none)
    };
    assert_value(&mut Worker::new(), &program, "[99,0]");
}
