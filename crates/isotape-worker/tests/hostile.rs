//! Hostile programs against the real worker process.
//!
//! Most run on [`hostile`]: one hostile program and then an ordinary one in the same process. The
//! tests pin what the first one ends in and that the second one is not affected. [`lost`] is for
//! programs that take their process with them.
//!
//! No test measures time or memory. A program that must reach a limit other than time gets times it
//! cannot need, so that a slow machine does not change the outcome.

mod service;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use service::{End, Ended, Job, LONG, Message, Model, Outcome, Service, show, string};

/// Fails if anything of the program before it is still there.
const NEXT: &str = "
    const kept = [];
    for (let i = 0; i < 1000; i++) kept.push({ text: 'x'.repeat(100) });
    [6 * 7, [3, 1, 2].sort(), Object.keys(globalThis), {}.poison, new Uint8Array(1 << 20).length,
     new ArrayBuffer(8) instanceof ArrayBuffer, String(new Error('e')), kept.length]";
const NEXT_RESULT: &str = r#"[42,[1,2,3],[],undefined,1048576,true,"Error: e",1000]"#;

const SHORT: u32 = 300;

/// Runs the script `source`, then [`NEXT`], in one process. Checks the second and returns the end of
/// the first.
fn hostile(wall_ms: u32, source: &str) -> Ended {
    hostile_job(&Job {
        wall_ms,
        ..Job::script(source)
    })
}

fn hostile_job(job: &Job) -> Ended {
    let mut service = Service::new();
    let first = service.run(job);
    let next = service.run(&Job::script(NEXT));
    let end = service.close();
    let value = match &next.outcome {
        Outcome::Ok(value) => show(value),
        _ => String::new(),
    };
    assert_eq!(
        value,
        NEXT_RESULT,
        "after {:?} with {}, which ended as {:?}: {next:?} {end:?}",
        job.code,
        show(&job.input),
        first.outcome
    );
    end.assert_quiet();
    first
}

/// Why the process ends, from the list in docs/protocol.md.
const OUT_OF_MEMORY: &[&str] = &["out-of-memory: "];
const ARRAY_TOO_LONG: &[&str] = &["array-too-long: "];
const STACK_FULL: &[&str] = &["stack-full: "];
const DID_NOT_STOP: &[&str] = &["did-not-stop: "];
/// For a program that is told to stop at a limit of memory and goes on taking it, in a function of V8's
/// own. It depends on the machine what is over first: the memory, or its time to stop.
const FULL_OR_LATE: &[&str] = &["out-of-memory: ", "did-not-stop: "];

#[track_caller]
fn assert_lost(end: &End, code: i32, whys: &[&str]) {
    let said = whys.iter().find(|why| end.said.contains(**why));
    end.assert_said(code, said.unwrap_or(&whys[0]));
}

/// The limit holds, but V8 cannot stop `source`: the process has to go. The run beside it still
/// finishes, and the next one is handed back. The process says one of `whys`.
fn lost(wall_ms: u32, source: &str, whys: &[&str]) -> Ended {
    let job = Job {
        wall_ms,
        ..Job::script(source)
    };
    lost_job(&job, whys)
}

/// The same for `job`.
fn lost_job(job: &Job, whys: &[&str]) -> Ended {
    let mut service = Service::new();
    let beside = service.start(&Job {
        host: &["wait"],
        ..Job::new("export default async (_, host) => [await host.wait(), typeof poison]")
    });
    let call = service.call_of(beside);
    let first = service.start(job);
    let first = service.end_of(first);
    // On a busy machine the end may come before the worker knows that the program is lost. A run waits
    // until it does, and is handed back only after the word that the process leaves.
    let next = service.start(&Job::script(NEXT));
    let leaving = service.next();
    assert!(matches!(leaving, Message::Leaving), "{leaving:?}");
    assert_eq!(service.end_of(next).outcome, Outcome::NotBegun);
    service.answer(&call, &string("waited"));
    service
        .end_of(beside)
        .assert_value(r#"["waited","undefined"]"#);
    assert_lost(&service.close(), 0, whys);
    first
}

// Heap.

#[test]
fn many_small_objects_reach_the_heap_limit() {
    let report = hostile(
        LONG,
        "const a = []; while (true) a.push({ x: 'a'.repeat(1024) })",
    );
    report.assert_limit("memory");
}

#[test]
fn a_program_cannot_catch_the_heap_limit() {
    let report = hostile(
        LONG,
        "const a = [];
         function grow() { try { while (true) a.push({ x: 'a'.repeat(1024) }) } finally { grow() } }
         while (true) try { grow() } catch {}",
    );
    report.assert_limit("memory");
}

#[test]
fn growing_one_array_or_one_map_reaches_the_heap_limit() {
    let report = hostile(LONG, "const a = []; while (true) a.push(1)");
    report.assert_limit("memory");
    let report = hostile(
        LONG,
        "const m = new Map(); let i = 0; while (true) m.set(i++, i)",
    );
    report.assert_limit("memory");
}

#[test]
fn a_promise_chain_that_grows_reaches_the_heap_limit() {
    let report = hostile(
        LONG,
        "(function f() { return Promise.resolve().then(f) })()",
    );
    report.assert_limit("memory");
}

#[test]
fn a_flood_of_rejected_promises_reaches_the_heap_limit() {
    let report = hostile(LONG, "while (true) Promise.reject(1)");
    report.assert_limit("memory");
}

/// Keeps about 97% of what fits, so that V8 collects garbage all the time from then on, and then
/// does `forever` again and again.
fn just_below_the_heap_limit(forever: &str) -> String {
    // Without pointer compression each object takes twice the room.
    let groups = if cfg!(feature = "ptrcomp") {
        57300
    } else {
        28100
    };
    format!(
        "const kept = [];
         for (let i = 0; i < {groups}; i++) {{
           const part = [];
           for (let j = 0; j < 32; j++) part.push({{ a: i, b: j, c: null }});
           kept.push(part);
         }}
         while (true) {{ {forever} }}"
    )
}

/// Only the wall time ends it: what it keeps fits, and each full collection takes all the garbage,
/// however long that lasts.
#[test]
fn garbage_just_below_the_heap_limit_reaches_the_wall_time() {
    let garbage = "const passing = [];
                   for (let i = 0; i < 20000; i++) passing.push({ value: i });";
    hostile(3000, &just_below_the_heap_limit(garbage)).assert_limit("wall");
}

/// V8 does not look for the stop inside a function of its own, and each call here takes several times
/// longer than a program gets to stop, on any machine. The process ends for it, though this service
/// never closes the pipe.
///
/// Its limit is processor time, or on a busy machine it could be stopped before it gets there.
#[test]
fn a_thread_that_goes_on_after_its_limit_has_an_end() {
    let mut service = Service::new();
    let beside = service.start(&Job {
        host: &["wait"],
        ..Job::new(
            "export default async (_, host) => {
               await host.wait();
               await new Promise((done) => setTimeout(done, 100));
               return 'finished';
             }",
        )
    });
    let call = service.call_of(beside);
    let endless = service.start(&Job {
        cpu_ms: SHORT,
        ..Job::script("while (true) [].indexOf.call({ length: 2 ** 33 }, 1, 2 ** 33 - 2 ** 30)")
    });
    service.end_of(endless).assert_limit("cpu");
    service.leaving();
    service.answer(&call, &string("go on"));
    service.end_of(beside).assert_value("\"finished\"");
    assert_lost(&service.end(), 1, DID_NOT_STOP);
}

/// One line is for one process. The program that was lost first is why the others have to go.
#[test]
fn of_two_lost_programs_the_first_is_the_reason() {
    let mut service = Service::new();
    let second = service.start(&Job {
        host: &["wait"],
        wall_ms: 5000,
        ..Job::new(
            "export default async (_, host) => {
               await host.wait();
               [].indexOf.call({ length: 2 ** 53 - 1 }, 1);
             }",
        )
    });
    let call = service.call_of(second);
    let first = service.start(&Job::script("'a'.repeat(2 ** 28).split('')"));
    service.end_of(first).assert_limit("memory");
    service.leaving();
    service.answer(&call, &string("go on"));
    service.end_of(second).assert_limit("wall");
    assert_lost(&service.close(), 0, ARRAY_TOO_LONG);
}

/// Without the compiler flags in `engine.rs` this fails about one time in four, not always:
/// V8's own threads must find the heap full at the moment they finish. Hence the many programs,
/// each with a little more on its heap.
#[test]
fn compiling_at_the_heap_limit_does_not_end_the_process() {
    let mut service = Service::new();
    for arrays in (196..=218).step_by(2) {
        let ended = service.run(&Job {
            wall_ms: 500,
            ..Job::script(&compiles_and_holds(arrays))
        });
        let limit = matches!(ended.outcome, Outcome::Limit("memory" | "wall"));
        assert!(limit, "{ended:?}");
    }
    service.close().assert_quiet();
}

/// Makes and runs new functions for ever, with so many arrays of 256 KB on the heap.
fn compiles_and_holds(arrays: u32) -> String {
    format!(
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
    )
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
        "JSON.parse('[' + '[],'.repeat(1e7) + '0]').length",
    ] {
        lost(LONG, source, FULL_OR_LATE).assert_limit("memory");
    }
    // A single piece that does not fit.
    for source in [
        "'a'.repeat(2 ** 28).replace(/a/g, 'bb').length",
        "Array(2 ** 26).join('abcd').split('b').length",
    ] {
        lost(LONG, source, OUT_OF_MEMORY).assert_limit("memory");
    }
}

#[test]
fn a_leaked_program_keeps_what_it_wrote() {
    let report = lost(
        LONG,
        "isotape.write('stdout', 'before'); new Array(2 ** 28).fill(0)",
        FULL_OR_LATE,
    );
    report.assert_limit("memory");
    assert_eq!(report.stdout, b"before");
}

/// Flattening the string needs heap, so V8 runs out of it in the middle of the write. The
/// handler for that takes the output too: a lock held by the write would hang the caller.
#[test]
fn running_out_of_heap_inside_a_write_ends_the_run() {
    let report = lost(
        LONG,
        "isotape.write('stdout', 'before');
         const long = 'ab'.repeat(2 ** 27), a = [];
         for (let i = 0; i < 55; i++) { a.push('x'.repeat(1 << 20) + i); a[i].charCodeAt(5) }
         isotape.write('stdout', long)",
        OUT_OF_MEMORY,
    );
    report.assert_limit("memory");
    assert_eq!(report.stdout, b"before");
}

/// V8 wants to end the process here, and asks nobody. We hear of it because it prints first, see
/// `printed` in `engine.rs`. If this fails after an update of V8, look there: its words have changed,
/// and the process ends at once. https://github.com/rifty-labs/isotape/issues/11
#[test]
fn an_array_longer_than_v8_can_make_loses_the_program_and_not_its_neighbours() {
    lost(LONG, "'a'.repeat(2 ** 28).split('')", ARRAY_TOO_LONG).assert_limit("memory");
    // This one does not get that far: V8 keeps the list outside the heap first, and may not take so much.
    let source = "JSON.parse('[' + '1,'.repeat(2 ** 28 - 20) + '1]')";
    lost(LONG, source, FULL_OR_LATE).assert_limit("memory");
}

/// V8 follows exported names from module to module, and to other names of the same module, without
/// a look at the stack. No number of modules is few enough: one is.
///
/// Now and then V8 takes memory on this way. If the stack were full just inside `malloc`, the lost
/// thread would keep its lock, which all threads need, and nothing beside it could go on. So the thread
/// is lost a step before, see `reach_ahead` in `malloc.rs`. Which length meets that differs from build
/// to build: of these, 34 and 35 did in a debug build and 13 to 15 in a release build.
#[test]
fn a_full_stack_loses_the_program_and_not_its_neighbours() {
    const NAMES: usize = 26_000;
    const LENGTHS: usize = 60;
    let renames: String = (0..NAMES)
        .map(|i| format!("export {{ x{} as x{i} }} from 'names';", i + 1))
        .collect();
    let renames = renames + &format!("export let x{NAMES}");
    let next = AtomicUsize::new(0);
    let try_lengths = || {
        loop {
            let length = next.fetch_add(1, Ordering::Relaxed);
            if length >= LENGTHS {
                return;
            }
            let names: Vec<String> = (0..length).map(|i| format!("m{i}")).collect();
            let texts: Vec<String> = ["names"]
                .into_iter()
                .chain(names.iter().map(String::as_str))
                .map(|name| format!("export * from '{name}'"))
                .collect();
            let mut modules = vec![("names", renames.as_str())];
            modules.extend(
                names
                    .iter()
                    .map(String::as_str)
                    .zip(texts.iter().map(String::as_str)),
            );
            let last = modules.last().unwrap().0;
            let code = format!("import {{ x0 }} from '{last}'");
            let job = Job {
                modules: &modules,
                ..Job::new(&code)
            };
            lost_job(&job, STACK_FULL).assert_limit("memory");
        }
    };
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(try_lengths);
        }
    });
}

/// To compile many small modules takes seconds, and V8 looks for the stop in none of them.
#[test]
fn a_program_stops_while_its_modules_are_compiled() {
    const MODULES: usize = 200_000;
    let names: Vec<String> = (0..MODULES).map(|i| format!("m{i}")).collect();
    let all: String = names.iter().map(|it| format!("import '{it}';")).collect();
    let mut modules: Vec<(&str, &str)> = names.iter().map(|it| (it.as_str(), "")).collect();
    modules.push(("all", &all));
    for code in [
        "import 'all'",
        "export default async () => { try { await import('all') } finally { while (true) {} } }",
    ] {
        hostile_job(&Job {
            heap_mib: 1024,
            wall_ms: SHORT,
            modules: &modules,
            ..Job::new(code)
        })
        .assert_limit("wall");
    }
}

/// The stack V8 watches itself: an exception, and nothing is lost.
#[test]
fn a_long_chain_of_modules_is_an_error_of_the_program() {
    let names: Vec<String> = (0..20_000).map(|i| format!("m{i}")).collect();
    let texts: Vec<String> = (1..=20_000).map(|i| format!("import 'm{i}'")).collect();
    let mut modules: Vec<(&str, &str)> = Vec::new();
    modules.extend(
        names
            .iter()
            .zip(&texts)
            .map(|(name, text)| (&**name, &**text)),
    );
    modules.push(("m20000", ""));
    for code in ["import 'm0'; export default 1", "await import('m0')"] {
        hostile_job(&Job {
            modules: &modules,
            heap_mib: 512,
            ..Job::new(code)
        })
        .assert_error("RangeError: Maximum call stack size exceeded");
    }
}

/// We read what V8 prints before it ends the process, see `printed` in `engine.rs`. By itself V8
/// prints the words of a program too, if an exception leaves a job of its own.
#[test]
fn no_words_of_a_program_end_the_process() {
    for thrown in [
        "new Error('Fatal')",
        "Object.assign(new Error(), { name: 'Fatal' })",
        "Object.assign(new Error(), { stack: 'Fatal' })",
        "(function Fatal() { return new Error('no') })()",
        "'Fatal JavaScript invalid size error 5'",
        // V8 prints a long text in pieces, and one begins with the word.
        "'Fatal'.repeat(1e5)",
        "'\\n\\n#\\n# Fatal error with no security impact:\\n# '",
        "{ toString() { return 'Fatal' } }",
        "Symbol('Fatal')",
    ] {
        let left = format!(
            "const boom = () => {{ throw ({thrown}) }};
             class Species {{ constructor(give) {{ give(boom, boom) }} }}
             for (const make of [() => Promise.resolve(1), () => Promise.reject(1)]) {{
               const promise = make();
               promise.constructor = {{ [Symbol.species]: Species }};
               promise.then(() => 1, () => 1);
             }}
             export default 1"
        );
        for code in [
            left,
            format!("throw ({thrown})"),
            format!("Promise.reject({thrown}); await new Promise(() => {{}})"),
            format!("setTimeout(() => {{ throw ({thrown}) }}, 0); await new Promise(() => {{}})"),
        ] {
            let ended = hostile_job(&Job::new(&code));
            assert!(matches!(ended.outcome, Outcome::Error(_)), "{ended:?}");
        }
    }
}

/// The thread that is lost may hold a lock of V8's. Whether it does or not, everything beside it
/// has an end: runs finish or the process ends by itself, though this service never closes the pipe.
#[test]
fn nothing_beside_a_lost_program_waits_without_an_end() {
    let mut service = Service::new();
    let busy = compiles_and_holds(20);
    let start = |service: &mut Service, source: &str| {
        service.start(&Job {
            heap_mib: 32,
            wall_ms: 3000,
            ..Job::script(source)
        })
    };
    for _ in 0..4 {
        start(&mut service, &busy);
        start(&mut service, "while (true) new Uint8Array(1 << 20)");
        start(
            &mut service,
            "let a; while (true) a = { a: [a?.b, 'x'.repeat(100)] }",
        );
    }
    let lost = start(&mut service, "'a'.repeat(2 ** 28).split('')");
    // New isolates, before and after.
    let mut last = 0;
    for _ in 0..100 {
        last = service.start(&Job::script("[1, 2].map((n) => n * 2)"));
        let ended = service.end_of(last);
        if ended.outcome == Outcome::NotBegun {
            break;
        }
        ended.assert_value("[2,4]");
    }
    service.end_of(lost).assert_limit("memory");
    for run in (1..last).filter(|&run| run <= 12) {
        service.end_of(run).assert_limit("wall");
    }
    assert_lost(&service.end(), 1, ARRAY_TOO_LONG);
}

// What V8 takes outside the heap: the marks are 256 and 512 MiB, see `malloc.rs` in the core. The
// heap of these programs is so large that they cannot end for want of it.

const LARGE_HEAP: u32 = 2048;

fn outside_the_heap(source: &str) -> Job<'static> {
    Job {
        heap_mib: LARGE_HEAP,
        ..Job::script(source)
    }
}

/// If this fails after an update of V8, `malloc` is not counted any more.
#[test]
fn a_program_that_holds_too_much_outside_the_heap_is_stopped() {
    for source in [
        // Lists of waiters.
        "const a = new Int32Array(new SharedArrayBuffer(4)); while (true) Atomics.waitAsync(a, 0, 0)",
        // Copies of a text that ICU keeps.
        "const kept = [], text = 'a b '.repeat(1 << 20), words = new Intl.Segmenter('en');
         while (true) kept.push(words.segment(text))",
        // The compiler of regular expressions.
        "new RegExp('[^a]'.repeat(2e6), 'u').test('aaaa')",
    ] {
        hostile_job(&outside_the_heap(source)).assert_limit("memory");
    }
}

/// From a certain size on every block is counted, and of smaller ones some. Neither side of it is free.
#[test]
fn blocks_around_the_size_from_which_all_are_counted_count_alike() {
    // Two bytes for each character, and a few more. Every block from about 4 KiB on is counted.
    for characters in [1000, 2036, 2039, 2040, 2041, 2044, 2047, 2048, 2050] {
        let hold = |mib: &str| {
            format!(
                "const text = 'a '.repeat(1100).slice(0, {characters});
                 const kept = [], words = new Intl.Segmenter('en');
                 while (kept.length * {characters} * 2 < {mib} * 2 ** 20) kept.push(words.segment(text));
                 'fits'"
            )
        };
        hostile_job(&outside_the_heap(&hold("256"))).assert_limit("memory");
        let mut service = Service::new();
        // With what V8 keeps for each of them, up to twice as much.
        let some = service.run(&outside_the_heap(&hold("80")));
        some.assert_value("\"fits\"");
        service.close().assert_quiet();
    }
}

/// V8 does not look whether it should stop inside these calls, and cannot be refused memory. Without
/// the ceiling the parser takes 1 GiB here, and small functions can be made that take many more.
#[test]
fn a_call_that_takes_far_too_much_outside_the_heap_loses_the_program_and_not_its_neighbours() {
    // In small steps, past both marks.
    for source in [
        "new Function('return [' + '{ a: 1 },'.repeat(6e6) + ']')",
        "const n = 1e7; JSON.parse('['.repeat(n) + ']'.repeat(n))",
    ] {
        lost_job(&outside_the_heap(source), FULL_OR_LATE).assert_limit("memory");
    }
    for source in [
        // Done before the second is over in which a program has to stop: only the ceiling sees it.
        "'\\u1e9b\\u0323'.repeat(1 << 25).normalize('NFKD').length",
        // In one step, from almost nothing past the ceiling.
        "'\\u1e9b\\u0323'.repeat(1 << 27).normalize('NFKD').length",
    ] {
        lost_job(&outside_the_heap(source), OUT_OF_MEMORY).assert_limit("memory");
    }
}

/// Ten programs of one tenant hold 190 MiB each, and one of another holds 240. All are within their
/// own bounds, but not together: a process has 2 GiB, which is enough for all but one. The neighbour is the largest, and still it is
/// not the one that goes.
#[test]
fn a_tenant_who_fills_the_process_pays_for_it_and_not_the_neighbour() {
    let mut service = Service::new();
    // Each text takes 10 MiB.
    let hold = |service: &mut Service, tenant, texts: u32| {
        service.start(&Job {
            tenant,
            host: &["wait"],
            ..Job::new(&format!(
                "export default async (_, host) => {{
                   const kept = [], text = 'a b '.repeat(1 << 20);
                   const words = new Intl.Segmenter('en');
                   for (let i = 0; i < {texts}; i++) kept.push(words.segment(text));
                   await host.wait();
                   return kept.length;
                 }}"
            ))
        })
    };
    let neighbour = hold(&mut service, 2, 24);
    let call = service.call_of(neighbour);
    for _ in 0..10 {
        hold(&mut service, 1, 19);
    }
    let mut waiting = HashMap::new();
    let mut stopped = 0;
    while stopped == 0 || waiting.len() + stopped < 10 {
        match service.next() {
            Message::Call(call) => {
                waiting.insert(call.run, call);
            }
            Message::Ended(run, end) => {
                assert_ne!(run, neighbour);
                end.assert_limit("memory");
                waiting.remove(&run);
                stopped += 1;
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(stopped, 1);
    service.answer(&call, &Model::Undefined);
    service.end_of(neighbour).assert_value("24");
    for (run, call) in waiting {
        service.answer(&call, &Model::Undefined);
        service.end_of(run).assert_value("19");
    }
    service.close().assert_quiet();
}

/// V8 frees much of what a program allocates on threads of its own, and hands memory from there to
/// the program. A count per thread went up by gigabytes here, or down.
#[test]
fn who_frees_a_block_changes_nothing_for_the_program_that_holds_it() {
    let churn = "for (let i = 0; i < 3e5; i++) new Uint8Array(8);
         for (let i = 0; i < 300; i++) {
           const map = new WeakMap(); let last = map;
           for (let j = 0; j < 1000; j++) { const key = {}; map.set(key, last); last = key }
         }";
    // Each text takes 10 MiB.
    let hold = "const kept = [], text = 'a b '.repeat(1 << 20), words = new Intl.Segmenter('en');
         const hold = (mib) => { while (kept.length * 10 < mib) kept.push(words.segment(text)) };";
    let mut service = Service::new();
    // Holds much, but not too much, while its neighbour tries to change that.
    let beside = service.start(&Job {
        host: &["wait"],
        input: string(&format!("{hold} hold(200)")),
        ..Job::new(
            "export default async (script, host) => {
               (0, eval)(script);
               await host.wait();
               return 'not blamed';
             }",
        )
    });
    let call = service.call_of(beside);
    let within = format!("{hold} {churn} hold(200); {churn} 'fits'");
    service.run(&Job::script(&within)).assert_value("\"fits\"");
    let over = format!("{hold} {churn} hold(200); {churn} hold(300)");
    service.run(&Job::script(&over)).assert_limit("memory");
    service.answer(&call, &Model::Undefined);
    service.end_of(beside).assert_value("\"not blamed\"");
    service.close().assert_quiet();
}

/// Its message takes more than a program may hold outside the heap.
#[test]
fn a_large_value_counts_toward_its_own_limit_only() {
    let mut service = Service::new();
    let ended = service.run(&Job {
        buffers_mib: 300,
        value_bytes: 1 << 30,
        ..Job::new("export default [new Uint8Array(270 << 20), 'and more']")
    });
    let Outcome::Ok(Model::Array(values)) = ended.outcome else {
        panic!("not a list");
    };
    assert!(matches!(&values[0], Model::Bytes(bytes) if bytes.len() == 270 << 20));
    service.close().assert_quiet();
}

/// The same for output: a text on its way there takes up to three times its length.
#[test]
fn large_output_counts_toward_its_own_limit_only() {
    for (source, length) in [
        (
            "isotape.write('stdout', 'x'.repeat(95e6)); 'done'",
            95_000_000,
        ),
        ("console.log('x'.repeat(95e6)); 'done'", 95_000_001),
        // Grows step by step.
        (
            "const text = 'x'.repeat(1e6); console.log(...Array(150).fill(text)); 'done'",
            150_000_150,
        ),
    ] {
        let mut service = Service::new();
        let mut ended = service.run(&Job {
            heap_mib: 512,
            output_bytes: 300 << 20,
            ..Job::script(source)
        });
        // First, so that no failure prints it.
        let written = std::mem::take(&mut ended.stdout);
        ended.assert_value("\"done\"");
        assert_eq!(written.len(), length);
        service.close().assert_quiet();
    }
}

/// A function of 4000 branches takes the optimizing compiler of V8 about 50 MiB. That counts, and fits.
#[test]
fn optimizing_a_huge_function_stays_within_bounds() {
    let source = "let code = 'let sum = 0; for (let i = 0; i < n; i++) {';
         for (let k = 0; k < 4000; k++) code += `if (a[${k} % 16] > i) sum += ${k};`;
         const huge = new Function('a', 'n', code + '} return sum');
         const a = Array.from({ length: 16 }, (_, i) => i * 50);
         for (let round = 0; round < 60; round++) huge(a, 200);
         'done'";
    let mut service = Service::new();
    let runs = [(); 4].map(|()| service.start(&Job::script(source)));
    for run in runs {
        service.end_of(run).assert_value("\"done\"");
    }
    service.close().assert_quiet();
}

// ArrayBuffers.

/// <https://github.com/rifty-labs/isotape/issues/28>: `malloc` ends the process when it is asked
/// for 2 GiB at once. Nothing writes to the buffers, so they take no memory.
#[test]
fn one_buffer_too_large_for_malloc_is_refused() {
    let report = hostile_job(&Job {
        buffers_mib: 5000,
        ..Job::script(
            "const MIB = 2 ** 20;
             const attempt = (make) => {
               try { return make().byteLength / MIB } catch (error) { return error.name }
             };
             const largest = attempt(() => new ArrayBuffer(2032 * MIB));
             const refused = [];
             for (const mib of [2033, 2040, 2047, 2048, 2049, 4096]) {
               for (const Kind of [ArrayBuffer, SharedArrayBuffer, Uint8Array]) {
                 refused.push(attempt(() => new Kind(mib * MIB)));
               }
               refused.push(attempt(() => new Float64Array(mib * MIB / 8)));
               refused.push(attempt(() => new ArrayBuffer(8).transfer(mib * MIB)));
             }
             [largest, refused.length, [...new Set(refused)], attempt(() => new ArrayBuffer(MIB))]",
        )
    });
    report.assert_value(r#"[2032,30,["RangeError"],1]"#);
}

#[test]
fn array_buffers_over_the_limit_throw_a_range_error() {
    for source in [
        "const a = []; while (true) a.push(new Uint8Array(1 << 20))",
        "const a = []; while (true) a.push(new SharedArrayBuffer(1 << 20))",
        "new ArrayBuffer(2 ** 52)",
        "const a = []; while (true) a.push(new Uint8Array(1 << 20).slice())",
    ] {
        let report = hostile(LONG, source);
        report.assert_error("RangeError: Array buffer allocation failed");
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
    report.assert_value("[64,true,1048576]");
}

#[test]
fn what_a_timer_returns_is_not_kept() {
    let report = hostile(
        LONG,
        "new Promise((done) => {
           let left = 200;
           const tick = () => {
             if (--left === 0) return done('done');
             setTimeout(tick, 0);
             return new Uint8Array(1 << 20);
           };
           setTimeout(tick, 0);
         })",
    );
    report.assert_value("\"done\"");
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
    report.assert_value("\"done\"");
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
    report.assert_value("41943040");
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
    report.assert_error("1000");
}

#[test]
fn array_buffers_nobody_holds_do_not_count() {
    let report = hostile(
        LONG,
        "for (let i = 0; i < 1000; i++) new Uint8Array(1 << 20); 'done'",
    );
    report.assert_value("\"done\"");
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
        report.assert_limit("memory");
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
        hostile(LONG, &source).assert_error("RangeError: resizable ");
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
        report.assert_value("[true,0]");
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
    report.assert_value("false");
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
    report.assert_value("0");
    // An option that comes out of `Array.prototype`.
    let report = hostile(
        LONG,
        "Object.defineProperty(Array.prototype, 1, { get: () => ({ maxByteLength: 1 << 20 }) });
         new ArrayBuffer(8).resizable",
    );
    report.assert_value("false");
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
        report.assert_error("Error: WebAssembly.");
        let message = &report.assert_error("Error: ").message;
        assert!(message.ends_with("is not available: isotape cannot limit its memory yet"));
    }
    // Nothing leads from the object to the real one.
    let report = hostile(
        LONG,
        "[Reflect.ownKeys(WebAssembly).length, Object.getPrototypeOf(WebAssembly)]",
    );
    report.assert_value("[0,null]");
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
        "new Promise(() => setTimeout(() => {}, 1e9))",
        "new Promise(() => setInterval(() => {}, 0))",
        "new Promise(() => (function f() { setTimeout(f, 0) })())",
    ] {
        hostile(SHORT, source).assert_limit("wall");
    }
}

/// `indexOf` is a loop inside V8 that never looks whether it should stop. The report comes
/// anyway, after the grace period.
#[test]
fn a_loop_inside_v8_loses_the_thread_and_nothing_else() {
    let report = lost(
        SHORT,
        "isotape.write('stdout', 'before'); [].indexOf.call({ length: 2 ** 53 - 1 }, 1)",
        DID_NOT_STOP,
    );
    report.assert_limit("wall");
    assert_eq!(report.stdout, b"before");
}

/// V8 looks for the stop only after many turns of a loop. Filling 4 MiB in each takes far
/// longer than the grace a stopped program gets.
#[test]
fn filling_random_bytes_in_a_loop_can_be_stopped() {
    let report = hostile(
        SHORT,
        "const bytes = new Uint8Array(4 << 20);
         while (true) try { crypto.getRandomValues(bytes) } catch {}",
    );
    report.assert_limit("wall");
}

/// One array so large that filling it takes longer than the grace.
#[test]
fn filling_one_huge_array_with_random_bytes_can_be_stopped() {
    hostile_job(&Job {
        buffers_mib: 1024,
        wall_ms: SHORT,
        ..Job::script("crypto.getRandomValues(new Uint8Array(2 ** 30))")
    })
    .assert_limit("wall");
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
        report.assert_error("RangeError: Maximum call stack size exceeded");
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
    report.assert_value("1");
}

// Guest code while the host reads.

#[test]
fn reading_an_error_runs_no_guest_code() {
    // Each trap would write if it ran, and then never return.
    const TRAP: &str = "const trap = () => { isotape.write('stderr', 'ran'); while (true) {} };";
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
            report.assert_error(message);
            assert_eq!(report.stderr, b"", "{source}");
        }
        // As a rejection nobody handles.
        let unhandled = format!("(async () => {{ {TRAP} {source} }})(); 1");
        let report = hostile(LONG, &unhandled);
        report.assert_error(message);
        assert_eq!(report.stderr, b"", "{source}");
    }
}

#[test]
fn a_huge_error_is_not_copied_out() {
    let report = hostile(LONG, "throw 'é' + 'ab'.repeat(2 ** 28 - 100)");
    let text = format!("é{}", "ab".repeat(4096));
    assert_eq!(
        report.assert_error("").message,
        text[..=8192],
        "cut, not replaced"
    );
    for source in [
        "throw 'a'.repeat(2 ** 20)",
        "throw new Error('a'.repeat(2 ** 20))",
        "eval('var ' + 'a'.repeat(2 ** 20) + ' = 1; throw new Error(\"m\".repeat(2 ** 20))')",
        "Promise.reject('a'.repeat(2 ** 20)); 1",
        "const f = { ['a'.repeat(2 ** 20)]() { throw 'x'.repeat(2 ** 20) } }; Object.values(f)[0]()",
    ] {
        let report = hostile(LONG, source);
        let error = report.assert_error("");
        let longest = [&error.name, &error.message, &error.stack].map(|text| text.len());
        assert!(longest.iter().all(|&length| length <= 8192), "{source}");
    }
}

/// Every way a program could get its code to run while its result is read: none of them runs. Each trap
/// would write and then never return.
#[test]
fn reading_the_result_runs_no_guest_code() {
    const TRAP: &str = "const trap = () => { isotape.write('stderr', 'ran'); while (true) {} };
         const set = (o, key) => Object.defineProperty(o, key, { get: trap, set: trap });";
    for (source, value) in [
        ("({ toJSON: 1, valueOf: 2, a: 1 })", r#"{"toJSON":1,"valueOf":2,"a":1}"#),
        (
            "for (const key of ['0', 'a', 'length', 'toJSON', 'then', 'constructor'])
               set(Object.prototype, key);
             ({ __proto__: null, a: [1, , 2].filter(() => true), b: {} })",
            r#"{"a":[1,2],"b":{}}"#,
        ),
        (
            "set(Array.prototype, Symbol.iterator); set(Array.prototype, 'constructor');
             set(Array, Symbol.species); Array.prototype.map = Array.prototype.push = trap;
             [1, [2]]",
            "[1,[2]]",
        ),
        (
            "const part = new Uint8Array([1, 2, 3]).subarray(1);
             for (const key of ['length', 'buffer', 'byteLength', 'byteOffset', 'constructor'])
               set(Uint8Array.prototype, key);
             set(Object.getPrototypeOf(Uint8Array), Symbol.species);
             part",
            "bytes[2, 3]",
        ),
        (
            "Date.prototype.valueOf = Date.prototype.getTime = Date.prototype.toISOString = trap;
             Date.prototype[Symbol.toPrimitive]; set(Date.prototype, 'constructor'); new Date(7)",
            "Date(7)",
        ),
        (
            "String.prototype.toString = String.prototype.valueOf = BigInt.prototype.toString = trap;
             Object.keys = Reflect.ownKeys = Object.entries = trap; ['a', 5n]",
            r#"["a",5n]"#,
        ),
        (
            "class C extends Promise { static get [Symbol.species]() { return trap() } }
             Promise.prototype.then = trap; set(Promise.prototype, 'constructor');
             new C((done) => done(1))",
            "1",
        ),
    ] {
        let ended = hostile(LONG, &format!("{TRAP} {source}"));
        ended.assert_value(value);
        assert_eq!(ended.stderr, b"", "{source}");
    }
    for (source, message) in [
        ("({ get a() { return trap() } })", "`a` is a getter"),
        ("[set([1], 0)][0]", "`[0]` is a getter"),
        ("set([1, 2, 3], 1)", "`[1]` is a getter"),
        (
            "[new Proxy([], { get: trap, ownKeys: trap, getPrototypeOf: trap })]",
            "`[0]` is a Proxy.",
        ),
        (
            "new Proxy(() => {}, { get: trap, apply: trap })",
            "The value is a Proxy.",
        ),
        (
            "Object.create(new Proxy({}, { get: trap, getPrototypeOf: trap }))",
            "The value is an instance of ",
        ),
        (
            "set(Object.create({}), 'constructor')",
            "The value is an instance of ",
        ),
        (
            "({ __proto__: { get constructor() { return trap() } } })",
            "The value is an instance of ",
        ),
        (
            "Object.setPrototypeOf([1], Object.prototype)",
            "The value is an instance of ",
        ),
        ("set(Array.prototype, 1); [0, , 2]", "`[1]` "),
        // V8 stops JavaScript in a getter, but not its own functions or ours.
        (
            "Object.defineProperty({}, 'a', { get: performance.now, enumerable: true })",
            "`a` is a getter",
        ),
        (
            "Object.defineProperty({}, 'a', { get: isotape.write.bind(null, 'stderr', 'ran'), enumerable: true })",
            "`a` is a getter",
        ),
        (
            "Object.defineProperty({}, 'a', { get: console.error.bind(null, 'ran'), enumerable: true })",
            "`a` is a getter",
        ),
        (
            "Object.defineProperty({}, 'a', { get: setTimeout.bind(null, trap), enumerable: true })",
            "`a` is a getter",
        ),
        (
            "Object.defineProperty({}, 'a', { get: queueMicrotask.bind(null, trap), enumerable: true })",
            "`a` is a getter",
        ),
        (
            "Object.defineProperty({}, 'a', { get: isotape.onUnhandledRejection.bind(null, trap), enumerable: true })",
            "`a` is a getter",
        ),
    ] {
        let ended = hostile(LONG, &format!("{TRAP} {source}"));
        ended.assert_error(&format!("TypeError: {message}"));
        assert_eq!(ended.stderr, b"", "{source}");
    }
}

#[test]
fn a_value_may_be_as_large_as_the_limit_and_no_larger() {
    // A string costs 40 and its bytes, an array 160.
    for (length, fits) in [(1024 - 200, true), (1024 - 199, false)] {
        let ended = hostile_job(&Job {
            value_bytes: 1024,
            ..Job::script(&format!("['x'.repeat({length})]"))
        });
        match fits {
            true => ended.assert_value(&format!("[{:?}]", "x".repeat(length))),
            false => ended.assert_limit("value"),
        }
    }
    // What counts is the text, not how V8 holds it.
    hostile_job(&Job {
        value_bytes: 1024,
        ..Job::script("('Ж' + 'x'.repeat(984)).slice(1)")
    })
    .assert_value(&format!("{:?}", "x".repeat(984)));
    // Far over it, in many ways. It is not copied first.
    for source in [
        "'a'.repeat(2 ** 28)",
        "new Uint8Array(1 << 25)",
        "Array.from({ length: 1e6 }, () => 1)",
        // Half of the heap: there is no room for anything as long beside it.
        "new Array(12e6).fill(1)",
        "const o = {}; for (let i = 0; i < 1e5; i++) o['k' + i] = i; o",
        // The text of every index beside it would fill the heap.
        "const o = {}; for (let i = 0; i < 2e6; i++) o[i] = i; o",
        "let a = 1; for (let i = 0; i < 60; i++) a = [a, a]; a",
        "2n ** (2n ** 27n)",
    ] {
        hostile(LONG, source).assert_limit("value");
    }
    // As long as an array can be without a single element.
    hostile(LONG, "new Array(2 ** 32 - 1)").assert_error("TypeError: `[0]` ");
}

#[test]
fn a_thenable_result_is_not_called() {
    let report = hostile(
        LONG,
        "({ then() { isotape.write('stderr', 'ran'); while (true) {} }, a: 1 })",
    );
    report.assert_error("TypeError: `then` is a function.");
    assert_eq!(report.stderr, b"");
}

// Floods.

#[test]
fn output_over_the_limit_is_dropped_and_said_so() {
    let report = hostile(
        LONG,
        "for (let i = 0; i < 5000; i++) { isotape.write('stdout', 'x'.repeat(1000)); isotape.write('stderr', 'é') }
         isotape.write('stdout', new Uint8Array(1 << 21)); 'done'",
    );
    report.assert_value("\"done\"");
    assert!(report.truncated);
    assert_eq!(report.stdout.len() + report.stderr.len(), 1 << 20);
}

/// These strings are put together from parts. V8 would lay out each in the heap to write it.
#[test]
fn output_that_is_dropped_takes_no_heap() {
    let report = hostile(
        LONG,
        "isotape.write('stdout', 'x'.repeat(1 << 21));
         const parts = Array.from('abcdefgh', (c) => c.repeat(20 << 20));
         for (const part of parts) isotape.write('stderr', part);
         parts.length",
    );
    report.assert_value("8");
    assert_eq!(report.stderr, b"");
}

#[test]
fn an_endless_flood_of_output_reaches_the_wall_time() {
    let report = hostile(
        SHORT,
        "while (true) isotape.write('stdout', 'x'.repeat(1000))",
    );
    report.assert_limit("wall");
}

#[test]
fn one_timer_too_many_throws() {
    let report = hostile(LONG, "while (true) setTimeout(() => {}, 1e6)");
    report.assert_error("RangeError: setTimeout: 10000 timers");
    // Cleared ones do not count.
    let report = hostile(
        LONG,
        "for (let i = 0; i < 30000; i++) clearTimeout(setTimeout(() => {}, 1e6)); 1",
    );
    report.assert_value("1");
}

// What a program finds. What it does when nobody is hostile is in the tests of `isotape-core`.

/// Every way a program could get its code to run while `console` makes text of a value.
#[test]
fn console_runs_no_guest_code() {
    const TRAP: &str = "const { log } = console;
         const trap = () => { isotape.write('stderr', 'ran'); while (true) {} };
         const how = { __proto__: null, get: trap, set: trap, enumerable: true };
         const set = (o, key) => Object.defineProperty(o, key, how);";
    for (source, said) in [
        ("log(set({}, 'a'), set([1, 2], 0))", "{ a: [Getter/Setter] } [ [Getter/Setter], 2 ]"),
        (
            "const all = new Proxy({}, { get: () => trap });
             log(new Proxy({}, all), [new Proxy(() => {}, all)], { a: new Proxy([], all) },
                 { __proto__: { a: 1 } })",
            "[Proxy] [ [Proxy] ] { a: [Proxy] } {}",
        ),
        (
            "log(Object.create(new Proxy({}, { get: trap, getPrototypeOf: trap })))",
            "{}",
        ),
        (
            "for (const key of ['0', 'value', 'get', 'length', 'name', 'constructor', 'toJSON', 'then'])
               set(Object.prototype, key);
             log({ __proto__: null, a: 1 }, [, 1], () => {})",
            "[Object: null prototype] { a: 1 } [ <1 empty>, 1 ] [Function (anonymous)]",
        ),
        (
            "const own = { toString: trap, valueOf: trap, toJSON: trap, inspect: trap,
                           [Symbol.toPrimitive]: trap };
             set(own, Symbol.toStringTag); log(own)",
            "{ toString: [Function: trap], valueOf: [Function: trap], toJSON: [Function: trap], \
             inspect: [Function: trap], [Symbol(Symbol.toPrimitive)]: [Function: trap], \
             [Symbol(Symbol.toStringTag)]: [Getter/Setter] }",
        ),
        (
            "class C { get [Symbol.toStringTag]() { return trap() } static get name() { return trap() } }
             log([C], new Map([[1, 2]]), new Set([3]), new Date(0), 5n, Symbol('s'));",
            "[ [Function (anonymous)] ] Map(1) { 1 => 2 } Set(1) { 3 } 1970-01-01T00:00:00.000Z 5n Symbol(s)",
        ),
        (
            "const values = [new Map([[1, 2]]), new Date(0), 5n, 1.5, [1], 'a', Symbol('s'), /a/,
                             Promise.resolve(1), new Uint8Array(1)];
             const [a, b, c, d, e, f, g, h, i, j] = values;
             Map.prototype.entries = Map.prototype[Symbol.iterator] = Set.prototype.values = trap;
             Date.prototype.toISOString = BigInt.prototype.toString = Number.prototype.toString = trap;
             Array.prototype.join = Array.prototype[Symbol.iterator] = Object.keys = Reflect.ownKeys = trap;
             String.prototype.replace = Symbol.prototype.toString = RegExp.prototype.toString = trap;
             set(Map.prototype, 'size'); set(RegExp.prototype, 'source'); set(Promise.prototype, 'then');
             set(Symbol.prototype, 'description'); set(Uint8Array.prototype, 'length');
             log(a, b, c, d, e, f, g, h, i, j)",
            "Map(1) { 1 => 2 } 1970-01-01T00:00:00.000Z 5n 1.5 [ 1 ] a Symbol(s) RegExp /a/ \
             Promise { 1 } Uint8Array(1) [ 0 ]",
        ),
        (
            "Error.prepareStackTrace = trap;
             const e = new Error('m'); set(e, 'name'); set(e, 'cause'); set(e, 'stack');
             log([e, set(new Error('n'), 'message')])",
            "[ [m] { stack: [Getter/Setter], name: [Getter/Setter], cause: [Getter/Setter] }, \
             [Error: <an error whose message cannot be read without running its code>] \
             { message: [Getter/Setter] } ]",
        ),
        // Ours are native, and V8 enters native functions also where it stops JavaScript.
        (
            "log(Object.defineProperty({}, 'a', { get: console.error.bind(null, 'ran'), enumerable: true }))",
            "{ a: [Getter/Setter] }",
        ),
        (
            "globalThis.log = 1; console.log = trap; globalThis.isotape = { write: trap }; log({ a: 1 })",
            "{ a: 1 }",
        ),
    ] {
        let ended = hostile(LONG, &format!("{TRAP} {source}; 1"));
        ended.assert_value("1");
        assert_eq!(String::from_utf8_lossy(&ended.stderr), "", "{source}");
        assert_eq!(String::from_utf8_lossy(&ended.stdout), format!("{said}\n"), "{source}");
    }
}

/// `a` in a list of a hundred, that a hundred times, and so on: a small thing with an endless text.
const ENDLESS: &str = "let a = ['x']; for (let i = 0; i < 6; i++) a = new Array(100).fill(a);";

#[test]
fn console_stays_within_the_limits() {
    let ended = hostile(
        LONG,
        &format!("{ENDLESS} console.log(a); console.error(a); 1"),
    );
    ended.assert_value("1");
    assert!(ended.truncated);
    assert_eq!(ended.stdout.len() + ended.stderr.len(), 1 << 20);

    // With room for all of it, time is the limit. One such object is shown too soon on a fast machine.
    let many = "console.log(...new Array(50).fill({ a, b: [a, a], c: [a] }))";
    for (source, limit) in [
        (format!("{ENDLESS} {many}"), "wall"),
        ("while (true) console.log({ a: 1 }, ['b'])".into(), "wall"),
        ("while (true) console.log()".into(), "wall"),
        ("console.log(1n << (2n ** 27n))".into(), "wall"),
    ] {
        let ended = hostile_job(&Job {
            wall_ms: SHORT,
            output_bytes: (1 << 29) - 24,
            ..Job::script(&source)
        });
        ended.assert_limit(limit);
        if source.contains("1n") {
            // Not the `n` after digits that never came.
            assert_eq!(String::from_utf8_lossy(&ended.stdout), "\n");
        }
    }

    // Only V8 can read these, and it would copy them first, which there is no room for.
    let ended = hostile(
        LONG,
        "console.log(new String('x'.repeat(2 ** 28)), [new String('x'.repeat(10001))]);
         new TextDecoder(' '.repeat(2 ** 28) + 'utf-8').encoding",
    );
    ended.assert_value("\"utf-8\"");
    assert_eq!(
        String::from_utf8_lossy(&ended.stdout),
        "[String: <268435456 characters>] [ [String: <10001 characters>] ]\n"
    );

    // V8 lists nothing for a line that is full, also if the last word just fitted.
    for (printed, begin) in [
        ("[e]", "[ [E"),
        ("[e]", "[ [Error: xxx]"),
        ("f", "[Function: f]"),
    ] {
        let ended = hostile_job(&Job {
            heap_mib: 16,
            output_bytes: begin.len() as u32,
            ..Job::script(&format!(
                "const e = new Error('xxx'), f = () => 1;
                 for (let i = 0; i < 400000; i++) {{ e[i] = i; f[i] = i }}
                 console.log({printed}); 1"
            ))
        });
        ended.assert_value("1");
        assert!(ended.truncated, "{begin}");
        assert_eq!(String::from_utf8_lossy(&ended.stdout), begin);
    }
}

#[test]
fn console_at_the_heap_limit_ends_the_run_and_nothing_else() {
    for source in [
        "const a = []; while (true) { a.push({ x: 'a'.repeat(99) }); if (a.length % 999 === 0) console.log(a.slice(-99)) }",
        "const m = new Map(); for (let i = 0; ; i++) { m.set(i, {}); if (i % 9999 === 0) console.log(m) }",
        "const o = {}; for (let i = 0; ; i++) { o['k' + i] = i; if (i % 99999 === 0) console.log(o) }",
    ] {
        hostile(LONG, source).assert_limit("memory");
    }
}

#[test]
fn timers_stay_within_the_limits() {
    for (source, limit) in [
        // What a timer holds is on the heap of the program.
        (
            "while (true) setTimeout(() => {}, 1e6, new Array(1e4).fill(0.5))",
            "memory",
        ),
        ("while (true) queueMicrotask(() => {})", "memory"),
        ("(function f() { queueMicrotask(f) })()", "wall"),
        (
            "new Promise(() => { for (let i = 0; i < 9999; i++) setInterval(() => {}, 0) })",
            "wall",
        ),
        (
            "while (true) clearInterval(setInterval(() => {}, 0))",
            "wall",
        ),
        (
            "setTimeout(() => {}, { valueOf() { while (true); } })",
            "wall",
        ),
        ("clearTimeout({ valueOf() { while (true); } })", "wall"),
    ] {
        let wall_ms = if limit == "wall" { SHORT } else { LONG };
        hostile(wall_ms, source).assert_limit(limit);
    }
    // The number is asked for while no borrow of ours is open.
    let report = hostile(
        LONG,
        "const seen = [], again = (n) => ({ valueOf() { if (n) setTimeout(() => seen.push(n), again(n - 1)); return 0 } });
         setTimeout(() => seen.push('last'), again(50)); clearTimeout({ valueOf: () => setTimeout(() => {}, 0) });
         new Promise((done) => setTimeout(() => done(seen.length), 1))",
    );
    report.assert_value("51");
}

/// A stopped program gets no other turn: not by a timer that is due, nor by one it starts on its way
/// out.
#[test]
fn no_timer_fires_once_the_program_is_stopped() {
    const DUE: &str =
        "setTimeout(() => console.log('late'), 0); setInterval(() => console.log('late'), 0);";
    for source in [
        "Promise.resolve().then(() => { while (true); })",
        "Promise.resolve().then(() => { try { while (true); } finally { setTimeout(() => console.log('late'), 0) } })",
        "(async () => { while (true) try { while (true); } catch {} finally { await 0; console.log('late') } })()",
        "const all = []; while (true) all.push([])",
    ] {
        let limit = if source.contains("all.push") {
            "memory"
        } else {
            "wall"
        };
        let wall_ms = if limit == "wall" { SHORT } else { LONG };
        let ended = hostile(wall_ms, &format!("{DUE} {source}; new Promise(() => {{}})"));
        ended.assert_limit(limit);
        assert_eq!(String::from_utf8_lossy(&ended.stdout), "", "{source}");
    }

    // `console` is silent in a stopped program, so a loop has to tell: a timer that came after the stop
    // would keep the thread, and the process with it.
    hostile(
        SHORT,
        "setTimeout(() => { while (true); }, 0); Promise.resolve().then(() => { while (true); });
         new Promise(() => {})",
    )
    .assert_limit("wall");

    // Stopped inside the callback of one timer while others are due.
    let ended = hostile(
        SHORT,
        "for (let i = 0; i < 3; i++) setTimeout(() => { console.log(i); while (true); }, 0);
         new Promise(() => {})",
    );
    ended.assert_limit("wall");
    assert_eq!(ended.stdout, b"0\n");
}

#[test]
fn a_program_with_only_timers_left_ends_at_its_wall_limit() {
    for source in [
        "setTimeout(() => console.log('late'), 1e6)",
        // Longer than any program lives.
        "setInterval(() => console.log('late'), Infinity)",
        "for (let i = 0; i < 10000; i++) setTimeout(() => console.log('late'), 1e6 + i)",
    ] {
        // Waiting takes no processor time. Little of it, so that turning in circles would show.
        let ended = hostile_job(&Job {
            wall_ms: 2000,
            cpu_ms: 1000,
            ..Job::script(&format!("{source}; new Promise(() => {{}})"))
        });
        ended.assert_limit("wall");
        assert_eq!(ended.stdout, b"");
    }
    // Nothing waits for timers when the result is there.
    hostile(
        LONG,
        "setInterval(() => {}, 0); setTimeout(() => {}, 1e6); 1",
    )
    .assert_value("1");
}

#[test]
fn a_flood_of_output_is_cut_at_its_limit() {
    for write in [
        "console.log('é'.repeat(1000))",
        "console.error(big)",
        "isotape.write('stdout', big)",
        "isotape.write('stderr', bytes)",
        "isotape.write('stdout', new Uint8Array(bytes.buffer, 1, 7))",
    ] {
        // Enough for the smallest of them to pass the limit, however slow the machine is. Floods without
        // an end are in `an_endless_flood_of_output_reaches_the_wall_time`.
        let ended = hostile(
            LONG,
            &format!(
                "const big = 'x'.repeat(1 << 24), bytes = new Uint8Array(32 << 20).fill(120);
                 for (let i = 0; i < 200000; i++) {write}; 1"
            ),
        );
        ended.assert_value("1");
        assert!(ended.truncated, "{write}");
        let kept = ended.stdout.len() + ended.stderr.len();
        // A character that does not fit whole is left out.
        assert!(((1 << 20) - 1..=1 << 20).contains(&kept), "{write}: {kept}");
    }
}

#[test]
fn bytes_and_text_stay_within_the_limits() {
    for (source, limit) in [
        (
            "const bytes = new Uint8Array(32 << 20).fill(97), all = [];
             while (true) all.push(new TextDecoder().decode(bytes))",
            "memory",
        ),
        (
            "const bytes = new Uint8Array(4 << 20).fill(255);
             while (true) new TextDecoder().decode(bytes)",
            "wall",
        ),
        (
            "const text = 'é'.repeat(8 << 20), encoder = new TextEncoder(); while (true) encoder.encode(text)",
            "wall",
        ),
        ("while (true) new TextDecoder()", "wall"),
    ] {
        let wall_ms = if limit == "wall" { SHORT } else { LONG };
        hostile(wall_ms, source).assert_limit(limit);
    }
    hostile(LONG, "new TextEncoder().encode('é'.repeat(40 << 20))")
        .assert_error("RangeError: Array buffer allocation failed");
}

/// Code of the program that runs between a look at the arguments and the work on them.
#[test]
fn bytes_that_go_away_under_an_operation_are_not_touched() {
    let report = hostile(
        LONG,
        "const make = () => new Uint8Array(1 << 20).fill(97), out = [];
         let bytes = make();
         const take = () => { bytes.buffer.transfer(0); new Array(1e5).fill(0.5); return 'xyz' };
         out.push(new TextDecoder().decode(bytes, { get stream() { take(); return true } }).length);
         bytes = make();
         out.push(new TextEncoder().encodeInto({ toString: take }, bytes).written);
         bytes = make();
         const decoder = new TextDecoder();
         out.push(decoder.decode(bytes, { get stream() { decoder.decode(new Uint8Array([0xe2]), { stream: true }); return false } }).length);
         class Mine extends TextDecoder { constructor() { super({ toString() { return 'utf8' } }, { get fatal() { return {} } }) } }
         out.push(new Mine().fatal);
         out",
    );
    report.assert_value("[0,0,1048577,true]");
}

#[test]
fn handlers_cannot_keep_a_run_from_its_end() {
    for (source, limit) in [
        (
            "isotape.onUnhandledRejection(() => { while (true); }); Promise.reject(1); 0",
            "wall",
        ),
        (
            "isotape.onUnhandledRejection(() => { Promise.reject(1) }); Promise.reject(1); 0",
            "wall",
        ),
        (
            "const set = () => { isotape.onUnhandledRejection(() => { set(); Promise.reject(1) }) }; set(); Promise.reject(1); 0",
            "wall",
        ),
        (
            "const all = []; isotape.onUnhandledRejection((_, promise) => { all.push(promise, new Array(999)); Promise.reject(1) }); Promise.reject(1); 0",
            "memory",
        ),
        (
            "isotape.onMissingImport(() => { while (true); }); import('x')",
            "wall",
        ),
    ] {
        let wall_ms = if limit == "wall" { SHORT } else { LONG };
        hostile(wall_ms, source).assert_limit(limit);
    }
    for (source, error) in [
        (
            "isotape.onUnhandledRejection((e) => { throw new RangeError('mine ' + e) }); Promise.reject(1); 0",
            "RangeError: mine 1",
        ),
        (
            "isotape.onUnhandledRejection(() => { isotape.onUnhandledRejection(() => { throw new Error('new') }) });
             Promise.reject(1); Promise.reject(2); 0",
            "Error: new",
        ),
        // It calls itself until the stack is full.
        (
            "isotape.onMissingImport((name) => { import(name) }); import('x').catch(() => {})",
            "RangeError: Maximum call stack size exceeded",
        ),
    ] {
        hostile(LONG, source).assert_error(error);
    }
}

/// The way of the client: an argument of the command, and nothing a program can see.
#[test]
fn only_a_shared_process_has_coarse_clocks() {
    const FINE: &str = "let fine = 0;
         for (let i = 0; i < 1000; i++) {
           if (Temporal.Now.instant().epochNanoseconds % 100000n) fine++;
           const now = performance.now(); if (Math.round(now * 10) / 10 !== now) fine++;
         }
         fine > 0";
    for shared in [false, true] {
        let mut command = service::command();
        if shared {
            command.arg("--shared-process");
        }
        let mut service = Service::with(command);
        let ended = service.run(&Job::script(FINE));
        ended.assert_value(if shared { "false" } else { "true" });
        service.close().assert_quiet();
    }
}

#[test]
fn the_time_zone_is_always_utc() {
    hostile(
        LONG,
        "[new Date(0).getTimezoneOffset(), (1234.5).toLocaleString(),
          Intl.DateTimeFormat().resolvedOptions().timeZone]",
    )
    .assert_value(r#"[0,"1,234.5","UTC"]"#);
}

/// V8 asks what left a job for its text, and a stop in there reaches no caller of V8's.
#[test]
fn a_program_stopped_in_the_text_of_what_it_threw_runs_no_other_job() {
    for source in [
        "queueMicrotask(() => { throw { toString() { while (true); } } });
         queueMicrotask(() => { console.log('late'); while (true); })",
        "queueMicrotask(() => { throw { toString() { while (true); } } });
         queueMicrotask(function next() { queueMicrotask(next) })",
        // No built-in here that would throw in a stopped program.
        "queueMicrotask(() => { throw { toString() { while (true); } } });
         queueMicrotask(() => { while (true); })",
        "queueMicrotask(() => { throw { toString() { while (true); } } });
         (function next() { Promise.resolve().then(next) })()",
        "const all = [];
         queueMicrotask(() => { throw { toString() { while (true) all.push([]) } } });
         queueMicrotask(() => { while (true) all.push([]) })",
        "const all = [];
         queueMicrotask(() => { throw { toString() { while (true) all.push([]) } } });
         queueMicrotask(() => { console.log('late'); while (true) all.push([]) })",
    ] {
        let limit = if source.contains("all.push") {
            "memory"
        } else {
            "wall"
        };
        let wall_ms = if limit == "wall" { SHORT } else { LONG };
        let ended = hostile(wall_ms, source);
        ended.assert_limit(limit);
        assert_eq!(String::from_utf8_lossy(&ended.stdout), "", "{source}");
    }
}

/// V8's own functions still run as jobs then: V8 does not look for the stop before them. The limits hold
/// for them as before, and the program has all of its time for them.
#[test]
fn limits_go_on_after_an_exception_that_left_a_job() {
    const LEFT: &str = "queueMicrotask(() => { throw new Error('left') });";
    let ended = Service::new().run(&Job {
        heap_mib: 16,
        ..Job::script(&format!(
            "{LEFT} queueMicrotask(JSON.parse.bind(null, '[' + '[],'.repeat(2 ** 21) + '0]'))"
        ))
    });
    ended.assert_limit("memory");
}

/// As after an exception in a timer: no other JavaScript of the program runs, and it asks the service
/// for nothing more. Only what makes text of a thrown object runs, such as its `toString`: V8 calls it
/// before we hear of it.
#[test]
fn nothing_runs_after_an_exception_that_left_a_job() {
    const LEFT: &str = "const boom = () => { throw new Error('left') }, promise = Promise.resolve();
         promise.constructor = { [Symbol.species]: class { constructor(give) { give(boom, boom) } } };
         promise.then(() => 1);";
    for thrown in ["queueMicrotask(() => { throw new Error('left') });", LEFT] {
        for then in [
            "queueMicrotask(() => { console.log('late'); host.record(1) })",
            // No JavaScript, so V8 does not look for the stop before it.
            "queueMicrotask(console.log.bind(null, 'late')); queueMicrotask(host.record.bind(null, 1))",
            "(function next() { queueMicrotask(next) })()",
            "Promise.reject(new Error('later'))",
        ] {
            let mut service = Service::new();
            service.start(&Job {
                host: &["record"],
                ..Job::new(&format!(
                    "export default (_, host) => {{ {thrown} {then}; return new Promise(() => {{}}) }}"
                ))
            });
            let first = service.next();
            let Message::Ended(_, ended) = first else {
                panic!("{first:?}: {thrown} {then}");
            };
            ended.assert_error("Error: left");
            assert_eq!(ended.stdout, b"", "{thrown} {then}");
        }
    }
}
