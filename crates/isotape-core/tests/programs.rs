//! What ordinary programs give back.

use std::time::Duration;

use isotape_core::{Error, GuestErrorKind, Limit, Limits, Outcome, Program, Report, Worker};

fn run(source: &str) -> Report {
    Worker::new().run(&Program::new(source)).unwrap()
}

#[track_caller]
fn assert_value(source: &str, json: &str) {
    assert_eq!(
        run(source).outcome,
        Outcome::Value(Some(json.into())),
        "{source}"
    );
}

#[track_caller]
fn assert_error(source: &str, kind: GuestErrorKind, message: &str) -> String {
    match run(source).outcome {
        Outcome::Error(error) => {
            assert_eq!((error.kind, error.message.as_str()), (kind, message));
            error.stack
        }
        other => panic!("{source}: {other:?}"),
    }
}

#[test]
fn a_result_comes_back_as_json() {
    assert_value(
        "({ a: [1, 'é', null, undefined], b: undefined })",
        r#"{"a":[1,"é",null,null]}"#,
    );
    assert_value("'undefined'", r#""undefined""#);
    assert_value("NaN", "null");
    assert_value("(async () => { await 0; return 7 })()", "7");
    assert_value("({ toJSON: () => 'mine' })", r#""mine""#);
    assert_value("Object.assign(() => {}, { toJSON: () => 1 })", "1");
    // Half of a surrogate pair has no UTF-8. JSON escapes it.
    assert_value(r"'\ud800'", r#""\ud800""#);
}

#[test]
fn a_result_json_has_no_text_for_is_no_value() {
    for source in [
        "undefined",
        "",
        "() => 1",
        "Symbol()",
        "({ toJSON() {} })",
        "Promise.resolve()",
    ] {
        // No text is not a text that is too long.
        let program = Program::new(source).limits(Limits {
            result_bytes: 0,
            ..Limits::default()
        });
        let report = Worker::new().run(&program).unwrap();
        assert_eq!(report.outcome, Outcome::Value(None), "{source}");
    }
}

#[test]
fn errors_say_where_they_come_from() {
    let stack = assert_error(
        "function f() {\n  throw new TypeError('no') }\nf()",
        GuestErrorKind::Thrown,
        "TypeError: no",
    );
    assert_eq!(stack, "at f (main.js:2:9)\nat <anonymous> (main.js:3:1)");
    let stack = assert_error(
        "1;\nlet 2",
        GuestErrorKind::Syntax,
        "SyntaxError: Unexpected number",
    );
    assert_eq!(stack, "at <anonymous> (main.js:2:5)");
    assert_error("throw 'text'", GuestErrorKind::Thrown, "text");
    assert_error(
        "10n",
        GuestErrorKind::Thrown,
        "TypeError: Do not know how to serialize a BigInt",
    );
}

#[test]
fn rejections_keep_the_original_error() {
    let stack = assert_error(
        "async function f() { throw new RangeError('far') } f()",
        GuestErrorKind::Thrown,
        "RangeError: far",
    );
    assert!(stack.starts_with("at f (main.js:1:28)"), "{stack}");
    assert_error(
        "Promise.reject(new RangeError('lost')); 1",
        GuestErrorKind::UnhandledRejection,
        "RangeError: lost",
    );
    // From a timer, while the result is still pending.
    assert_error(
        "new Promise(() => isotape.startTimer(() => { Promise.reject(new Error('late')) }, 0))",
        GuestErrorKind::UnhandledRejection,
        "Error: late",
    );
    assert_error(
        "new Promise(() => isotape.startTimer(() => { throw new Error('timer') }, 0))",
        GuestErrorKind::Thrown,
        "Error: timer",
    );
}

#[test]
fn a_rejection_handled_in_the_same_turn_is_no_error() {
    assert_value("const p = Promise.reject(1); p.catch(() => {}); 7", "7");
    assert_value(
        "const p = Promise.reject(1); Promise.resolve().then(() => p.catch(() => {})); 7",
        "7",
    );
}

/// `toJSON` and getters are part of the program, so an error in them is not lost either.
#[test]
fn a_rejection_while_the_result_is_read_is_an_error() {
    assert_error(
        "({ toJSON() { Promise.reject(new Error('report failed')); return 42 } })",
        GuestErrorKind::UnhandledRejection,
        "Error: report failed",
    );
    assert_value(
        "({ toJSON() {
           const p = Promise.reject(1);
           Promise.resolve().then(() => p.catch(() => {}));
           return 42;
         } })",
        "42",
    );
}

#[test]
fn a_promise_nothing_can_settle_ends_the_run() {
    match run("new Promise(() => {})").outcome {
        Outcome::Error(error) => assert_eq!(error.kind, GuestErrorKind::NeverSettles),
        other => panic!("{other:?}"),
    }
}

#[test]
fn timers_run_in_the_order_they_are_due() {
    assert_value(
        "const seen = [], { startTimer, clearTimer } = isotape;
         new Promise((done) => {
           startTimer(() => seen.push('first'), 0);
           startTimer(() => { seen.push('second'); Promise.resolve().then(() => seen.push('job')) }, 0);
           clearTimer(startTimer(() => seen.push('cleared'), 0));
           let left = 3;
           const id = startTimer(() => {
             seen.push(left);
             if (--left === 0) { clearTimer(id); done(seen) }
           }, 0, true);
         })",
        r#"["first","second","job",3,2,1]"#,
    );
}

#[test]
fn timers_nobody_waits_for_are_dropped() {
    assert_value(
        "isotape.startTimer(() => { throw 1 }, 1e6); 'done'",
        r#""done""#,
    );
}

#[test]
fn clocks_and_random_numbers_are_real() {
    assert_value(
        "const a = isotape.now(), b = isotape.now(), random = new Uint8Array(64);
         isotape.fillRandom(random);
         [a >= 0, b >= a, isotape.timeOrigin() > 1.7e12, new Set(random).size > 8]",
        "[true,true,true,true]",
    );
}

#[test]
fn random_numbers_differ_between_runs() {
    let mut worker = Worker::new();
    let program = Program::new("Math.random()");
    let first = worker.run(&program).unwrap().outcome;
    assert_ne!(worker.run(&program).unwrap().outcome, first);
}

#[test]
fn output_keeps_its_bytes_and_streams_apart() {
    let report = run("isotape.write(1, 'a\\u00e9'); isotape.write(2, 'e');
         isotape.write(1, new Uint8Array([0, 255, 1]).subarray(1))");
    assert_eq!(report.output.stdout, b"a\xc3\xa9\xff\x01");
    assert_eq!(report.output.stderr, b"e");
    assert!(!report.output.truncated);
}

#[test]
fn what_is_kept_of_the_output_is_its_beginning() {
    // The é does not fit any more. What comes after it must not take its place.
    let program =
        Program::new("isotape.write(1, 'a\\u00e9'); isotape.write(1, 'b')").limits(Limits {
            output_bytes: 2,
            ..Limits::default()
        });
    let output = Worker::new().run(&program).unwrap().output;
    assert_eq!(
        (output.stdout.as_slice(), output.truncated),
        (&b"a"[..], true)
    );
}

#[test]
fn a_program_without_any_wall_time_is_stopped_before_it_starts() {
    let program = Program::new("while (true) {}").limits(Limits {
        wall_time: Duration::ZERO,
        ..Limits::default()
    });
    let report = Worker::new().run(&program).unwrap();
    assert_eq!(report.outcome, Outcome::Limit(Limit::WallTime));
    assert!(!report.leaked);
}

/// It keeps about 97% of what the limit leaves for objects that stay, and goes on working. V8's
/// own rule on time spent collecting garbage, which `engine.rs` turns off, ends it in nearly
/// every run.
#[test]
fn a_program_that_just_fits_its_heap_is_not_ended() {
    // Without pointer compression each object takes twice the room.
    let groups = if cfg!(feature = "ptrcomp") {
        114600
    } else {
        57100
    };
    let source = format!("const groups = {groups};")
        + "const kept = [];
         for (let i = 0; i < groups; i++) {
           const part = [];
           for (let j = 0; j < 32; j++) part.push({ a: i, b: j, c: null });
           kept.push(part);
         }
         let sum = 0;
         for (let round = 0; round < 100; round++) {
           const passing = [];
           for (let i = 0; i < 20000; i++) passing.push({ value: i });
           for (const { value } of passing) sum += value;
         }
         sum";
    let program = Program::new(source).limits(Limits {
        // It cannot need that much, so a slow machine does not change the outcome.
        wall_time: Duration::from_secs(120),
        ..Limits::default()
    });
    let report = Worker::new().run(&program).unwrap();
    assert_eq!(report.outcome, Outcome::Value(Some("19999000000".into())));
}

#[test]
fn a_heap_limit_v8_cannot_work_with_is_refused() {
    for heap_bytes in [0, Limits::MIN_HEAP_BYTES - 1, Limits::MAX_HEAP_BYTES + 1] {
        let program = Program::new("1").limits(Limits {
            heap_bytes,
            ..Limits::default()
        });
        let refused = Worker::new().run(&program);
        assert!(matches!(refused, Err(Error::HeapLimit(asked)) if asked == heap_bytes));
    }
    // The largest is tried in `heap_share.rs`: here other tests hold a part of the heap.
    let smallest = Program::new("1").limits(Limits {
        heap_bytes: Limits::MIN_HEAP_BYTES,
        ..Limits::default()
    });
    let report = Worker::new().run(&smallest).unwrap();
    assert_eq!(report.outcome, Outcome::Value(Some("1".into())));
}
