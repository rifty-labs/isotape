//! Runs over the real pipes: host calls, cancel, many at once, and what ends the process.

mod service;

use std::process::Command;

use isotape_protocol::{Kind, frames};
use service::{BYTES, Ended, Job, LONG, Message, Model, Outcome, START, Service, command, string};

fn number(number: u32) -> Model {
    Model::Number(number.into())
}

/// Fails if an earlier program or its calls can still be seen.
fn assert_next_works(mut service: Service) {
    let next = service.start(&Job {
        host: &["ask"],
        ..Job::new("export default async (_, host) => [await host.ask(1), {}.poison]")
    });
    let call = service.call_of(next);
    service.answer(&call, &string("mine"));
    service.end_of(next).assert_value(r#"["mine",undefined]"#);
    service.close().assert_quiet();
}

// Host calls.

#[test]
fn a_program_finds_exactly_the_functions_it_was_given() {
    let mut service = Service::new();
    let ended = service.run(&Job {
        host: &["one", "Zwei €", "__proto__"],
        ..Job::new(
            "export default (_, host) => [Object.keys(host), Object.isFrozen(host),
               Object.getPrototypeOf(host), Object.entries(host).map(([k, f]) => k === f.name),
               host.toString]",
        )
    });
    ended.assert_value(r#"[["one","Zwei €","__proto__"],true,null,[true,true,true],undefined]"#);
    service
        .run(&Job::new("export default (_, host) => Object.keys(host)"))
        .assert_value("[]");
}

#[test]
fn every_kind_of_answer_reaches_the_program() {
    let mut service = Service::new();
    let run = service.start(&Job {
        host: &["other", "ask"],
        ..Job::new(
            "export default async (_, { ask }) => {
               const seen = [];
               for (let i = 0; i < 3; i++)
                 try { seen.push(await ask({ i })) }
                 catch (e) { seen.push([e instanceof Error, e.name, e.message, e.code]) }
               return seen;
             }",
        )
    });
    for i in 0..3 {
        let call = service.call_of(run);
        assert_eq!(call.function, 1);
        assert_eq!(service::show(&call.value), format!("{{\"i\":{i}}}"));
        match i {
            0 => service.answer(
                &call,
                &Model::Array(vec![string("wide €"), Model::Undefined]),
            ),
            1 => service.answer_error(&call, "no such Ж", "NOT_FOUND"),
            _ => service.answer_failed(&call),
        }
    }
    service.end_of(run).assert_value(
        r#"[["wide €",undefined],[true,"Error","no such Ж","NOT_FOUND"],[true,"Error","The host function "ask" failed","HOST_FUNCTION_FAILED"]]"#
            .replace(r#""ask""#, r#"\"ask\""#)
            .as_str(),
    );
}

#[test]
fn an_argument_that_cannot_cross_rejects_the_call_and_nothing_is_sent() {
    let mut service = Service::new();
    // `end_of` would keep a call; `next` below shows that there was none.
    let run = service.start(&Job {
        host: &["ask"],
        value_bytes: 1024,
        ..Job::new(
            "export default async (_, { ask }) => {
               const seen = [];
               const trap = () => { seen.push('ran') };
               for (const args of [
                 [1, 2], [new Map()], [{ get a() { trap() } }], [new Proxy({}, { get: trap })],
                 [Object.defineProperty({}, 'a', { get: ask, enumerable: true })], [{ set a(to) {} }],
                 ['x'.repeat(1024 - 40 + 1)],
               ])
                 await ask(...args).catch((e) => seen.push(e.name + ' ' + e.code));
               return seen;
             }",
        )
    });
    let Message::Ended(id, ended) = service.next() else {
        panic!("a call was sent");
    };
    assert_eq!(id, run);
    let refused = r#""TypeError VALUE_CANNOT_CROSS""#;
    ended.assert_value(&format!(
        r#"[{refused},{refused},{refused},{refused},{refused},{refused},"RangeError VALUE_TOO_LARGE"]"#
    ));
    assert_eq!(ended.calls_not_sent, Some(0), "refused, and not waiting");
}

#[test]
fn calls_over_the_limit_wait_and_keep_their_order_and_their_arguments() {
    let mut service = Service::new();
    let run = service.start(&Job {
        host: &["ask"],
        host_calls: 2,
        ..Job::new(
            "export default async (_, { ask }) => {
               const argument = { i: 0, text: 'Ж' };
               const calls = [];
               for (; argument.i < 50; argument.i++) calls.push(ask(argument));
               return (await Promise.all(calls)).join();
             }",
        )
    });
    // The driver keeps every message, so a third call in flight would be seen here.
    let mut waiting = vec![service.call_of(run), service.call_of(run)];
    let mut seen = 2;
    while let Some(call) = waiting.pop() {
        let Model::Object(entries) = &call.value else {
            panic!("{call:?}");
        };
        assert_eq!(entries[1].1, string("Ж"));
        let i = entries[0].1.clone();
        service.answer(&call, &i);
        if seen < 50 {
            let next = service.call_of(run);
            let Model::Object(entries) = &next.value else {
                panic!("{next:?}");
            };
            assert_eq!(entries[0].1, number(seen), "calls go out in their order");
            seen += 1;
            waiting.push(next);
        }
    }
    let all: Vec<String> = (0..50).map(|i| i.to_string()).collect();
    let ended = service.end_of(run);
    ended.assert_value(&format!("{:?}", all.join(",")));
    assert_eq!(ended.calls_not_sent, Some(0), "all that waited were sent");
}

/// Small calls go out together and large ones alone. Together the small ones are more than one frame.
#[test]
fn calls_made_together_keep_their_order_whatever_their_size() {
    const SIZES: [usize; 7] = [0, 3000, 4090, 4096, 5000, 100_000, 1];
    let mut service = Service::new();
    let run = service.start(&Job {
        host: &["ask"],
        host_calls: 200,
        ..Job::new(&format!(
            "export default async (_, {{ ask }}) => {{
               const sizes = {SIZES:?};
               const calls = [];
               for (let i = 0; i < 100; i++) calls.push(ask('x'.repeat(sizes[i % sizes.length])));
               for (let i = 0; i < 100; i++) calls.push(ask('y'.repeat(3000)));
               return (await Promise.all(calls)).every((answer, i) => answer === i);
             }}"
        ))
    });
    let calls: Vec<_> = (0..200).map(|_| service.call_of(run)).collect();
    for (i, call) in calls.iter().enumerate() {
        assert_eq!(call.call, i as u32 + 1);
        let argument = match i {
            0..100 => "x".repeat(SIZES[i % SIZES.len()]),
            _ => "y".repeat(3000),
        };
        assert!(call.value == string(&argument), "the argument of {i}");
    }
    service.at_once(|service| {
        for (i, call) in calls.iter().enumerate() {
            service.answer(call, &number(i as u32));
        }
    });
    service.end_of(run).assert_value("true");
    service.close().assert_quiet();
}

/// A program may compute for long after its calls. Nothing it called may wait for that, nor what
/// another program called, of another tenant here.
#[test]
fn calls_go_out_while_programs_go_on() {
    for goes_on in ["while (true) {}", "while (true) await 0"] {
        let mut service = Service::new();
        let start = |service: &mut Service, tenant, first: &str| {
            service.start(&Job {
                tenant,
                host: &["ask"],
                ..Job::new(&format!(
                    "export default async (_, {{ ask }}) => {{
                       {first}
                       ask(3); ask(4); ask(5);
                       {goes_on}
                     }}"
                ))
            })
        };
        let hears = |service: &mut Service, run, values: &[u32]| {
            values.iter().for_each(|&value| {
                assert_eq!(service.call_of(run).value, number(value));
            });
        };
        let waits = start(&mut service, 1, "await Promise.all([ask(1), ask(2)]);");
        let calls = [(); 2].map(|()| service.call_of(waits));
        // Whoever sends the calls of this one has looked at the first one before.
        let other = start(&mut service, 2, "");
        hears(&mut service, other, &[3, 4, 5]);
        for call in &calls {
            service.answer(call, &number(0));
        }
        // So that must work more than once for a run, and beside one that never waits.
        hears(&mut service, waits, &[3, 4, 5]);
        for run in [other, waits] {
            service.cancel(run);
            assert_eq!(service.end_of(run).outcome, Outcome::Cancelled);
        }
        assert_next_works(service);
    }
}

/// Answers for several runs come in one write, some for a run that is stopped just before. Each program
/// gets its own, in the order they came.
#[test]
fn answers_that_come_together_reach_their_runs() {
    let mut service = Service::new();
    let job = Job {
        host: &["ask"],
        ..Job::new(
            "export default async (_, { ask }) => {
               const came = [];
               const calls = Array.from({ length: 8 }, () => ask());
               await Promise.all(calls.map(async (call, i) => came.push([i, await call])));
               return came.join(' ');
             }",
        )
    };
    // So many that a sort which does not keep the order of equals would show.
    let runs = [(); 6].map(|()| service.start(&job));
    let looping = service.start(&Job {
        host: &["ask"],
        ..Job::new("export default (_, { ask }) => { ask('x'.repeat(5000)); ask('x'.repeat(5000)); while (true) {} }")
    });
    let lost = [(); 2].map(|()| service.call_of(looping));
    let calls = runs.map(|run| [(); 8].map(|()| service.call_of(run)));
    for calls in &calls {
        assert_eq!(
            calls.each_ref().map(|call| call.call),
            [1, 2, 3, 4, 5, 6, 7, 8]
        );
    }
    // Not the order of the calls.
    let order = [5, 0, 7, 2, 1, 6, 4, 3];
    service.at_once(|service| {
        service.cancel(looping);
        for call in &lost {
            service.answer(call, &number(0));
        }
        for i in order {
            for (run, calls) in calls.iter().enumerate() {
                service.answer(&calls[i], &number((run * 10 + i) as u32));
            }
        }
    });
    for (run, id) in runs.into_iter().enumerate() {
        let came = order.map(|i| format!("{i},{}", run * 10 + i)).join(" ");
        service.end_of(id).assert_value(&format!("{came:?}"));
    }
    assert!(matches!(
        service.end_of(looping).outcome,
        Outcome::Cancelled
    ));
    assert_next_works(service);
}

/// So a program wakes once for all of them. No program can tell, but a `cancel` in the same write shows it:
/// it comes before the answer then, though the answer was written first.
#[test]
fn an_answer_is_given_once_all_that_came_with_it_was_read() {
    // The program may read its answers itself after the first one.
    for before in [0, 10] {
        let mut service = Service::new();
        let one = Job::new("export default 1");
        let code = service.text(one.code);
        let waiting = service.start(&Job {
            host: &["ask"],
            ..Job::new(&format!(
                "export default async (_, {{ ask }}) => {{
                   for (let i = 0; i <= {before}; i++) await ask();
                   return 'too early';
                 }}"
            ))
        });
        assert!(answer_first(&mut service, waiting, before).is_none());
        let call = service.call_of(waiting);
        let mut others = Vec::new();
        service.at_once(|service| {
            service.answer(&call, &number(0));
            // Work for the thread that reads. Meanwhile the program would end if it had its answer.
            others.extend((0..20).map(|_| service.start_text(code, &one)));
            service.cancel(waiting);
        });
        assert_eq!(service.end_of(waiting).outcome, Outcome::Cancelled);
        for run in others {
            service.end_of(run).assert_value("1");
        }
        service.close().assert_quiet();
    }
}

/// The service sends no more until it hears of it. So each answer counts, and only once the program has it.
#[test]
fn what_a_program_has_taken_of_its_answers_is_said_once_it_is_much() {
    let mut service = Service::new();
    let answer = Model::Bytes(vec![1; 1 << 20]);
    let busy = service.start(&Job {
        host: &["ask"],
        ..Job::new(
            "export default (_, { ask }) => { for (let i = 0; i < 4; i++) ask(); for (;;); }",
        )
    });
    for call in [(); 4].map(|()| service.call_of(busy)) {
        service.answer(&call, &answer);
    }
    let run = service.start(&Job {
        host: &["ask"],
        ..Job::new(
            "export default async (_, { ask }) => { for (let i = 0; i < 4; i++) await ask(); }",
        )
    });
    for i in 0..4 {
        let Message::Call(call) = service.next() else {
            panic!("no call");
        };
        assert_eq!(call.run, run);
        service.answer(&call, &answer);
        if i % 2 == 1 {
            let Message::Taken(id, bytes) = service.next() else {
                panic!("nothing is said after {} answers", i + 1);
            };
            // Before the bytes stand the call, how it ended, a tag and the length, 6 bytes, and zeros up to 8.
            assert_eq!((id, bytes), (run, 2 * ((1 << 20) + 8)));
        }
    }
    let Message::Ended(id, _) = service.next() else {
        panic!("the busy program has taken nothing, and nothing is said of it");
    };
    assert_eq!(id, run);
    service.cancel(busy);
    let Message::Ended(id, ended) = service.next() else {
        panic!("a program that was stopped takes nothing");
    };
    assert!(matches!(ended.outcome, Outcome::Cancelled), "{ended:?}");
    assert_eq!(id, busy);
    service.close().assert_quiet();
}

/// The arguments in flight share `valueBytes`, so that no more waits in the service.
#[test]
fn calls_whose_arguments_together_pass_the_limit_wait() {
    let mut service = Service::new();
    let run = service.start(&Job {
        host: &["ask", "done"],
        value_bytes: 100_000,
        ..Job::new(
            "export default async (_, { ask, done }) => {
               const large = [1, 2, 3].map((i) => ask(String(i).repeat(60_000)));
               const small = done();
               return (await Promise.all([...large, small])).join();
             }",
        )
    });
    // Each goes out only once the one before was answered, the small one last.
    for i in 0..3 {
        let call = service.call_of(run);
        assert_eq!((call.call, call.function), (i + 1, 0));
        service.answer(&call, &number(i));
    }
    let small = service.call_of(run);
    assert_eq!(small.function, 1);
    service.answer(&small, &string("small"));
    service.end_of(run).assert_value(r#""0,1,2,small""#);
}

/// The program ends at once, and what it did not send by then is never sent.
#[test]
fn no_more_calls_go_out_than_the_limits_allow() {
    for (host_calls, value_bytes, argument, sent) in [
        (2, 1 << 20, "1", 2),
        (8, 1 << 20, "1", 4),
        (8, 1000, "'x'.repeat(600)", 1),
    ] {
        let mut service = Service::new();
        let run = service.start(&Job {
            host: &["ask"],
            host_calls,
            value_bytes,
            ..Job::new(&format!(
                "export default (_, {{ ask }}) => {{ for (let i = 0; i < 4; i++) ask({argument}) }}"
            ))
        });
        for _ in 0..sent {
            assert!(matches!(service.next(), Message::Call(_)));
        }
        let Message::Ended(id, ended) = service.next() else {
            panic!("a call too many");
        };
        assert_eq!(id, run);
        ended.assert_value("undefined");
        assert_eq!(ended.calls_not_sent, Some(4 - sent));
    }
}

/// The program is stopped in the `then` that reading the answer runs. Two more calls wait then.
#[test]
fn a_stopped_program_calls_nothing_more() {
    let mut service = Service::new();
    let run = service.start(&Job {
        host: &["ask"],
        host_calls: 1,
        // Not wall time: on a busy machine that could be over before the call.
        cpu_ms: 300,
        ..Job::new(
            "export default async (_, { ask }) => {
               Object.defineProperty(Object.prototype, 'then', { get() { while (true) {} } });
               ask(); ask(); ask();
               await new Promise(() => {});
             }",
        )
    });
    let call = service.call_of(run);
    service.answer(&call, &Model::Object(Vec::new()));
    let Message::Ended(_, ended) = service.next() else {
        panic!("a call after the stop");
    };
    ended.assert_limit("cpu");
    assert_eq!(ended.calls_not_sent, Some(2));
    assert_next_works(service);
}

#[test]
fn a_flood_of_calls_fills_the_programs_own_memory() {
    for (value, limit) in [("'x'.repeat(1000)", "memory"), ("1", "memory")] {
        let mut service = Service::new();
        let run = service.start(&Job {
            host: &["ask"],
            heap_mib: 32,
            ..Job::new(&format!(
                "export default (_, {{ ask }}) => {{ while (true) ask({value}) }}"
            ))
        });
        service.end_of(run).assert_limit(limit);
        assert_next_works(service);
    }
}

#[test]
fn a_program_that_waits_for_its_call_reaches_its_wall_time() {
    let mut service = Service::new();
    let run = service.start(&Job {
        host: &["ask"],
        // On a busy machine this can be over before the call. The end is the same, so the test asks for no call.
        wall_ms: 300,
        ..Job::new("export default (_, { ask }) => ask()")
    });
    service.end_of(run).assert_limit("wall");
    assert_next_works(service);
}

#[test]
fn a_program_that_loops_beside_its_calls_reaches_its_processor_time() {
    for body in ["ask(); while (true) {}", "ask(); while (true) await 0"] {
        let mut service = Service::new();
        let run = service.start(&Job {
            host: &["ask"],
            // Not wall time: on a busy machine that could be over before the call.
            cpu_ms: 300,
            ..Job::new(&format!(
                "export default async (_, {{ ask }}) => {{ {body} }}"
            ))
        });
        let call = service.call_of(run);
        service.end_of(run).assert_limit("cpu");
        // It was under way. The next program's call has the same number.
        service.answer(&call, &string("poison"));
        assert_next_works(service);
    }
}

#[test]
fn an_answer_that_does_not_fit_is_the_programs_limit() {
    let mut service = Service::new();
    let job = Job {
        host: &["ask"],
        heap_mib: 16,
        buffers_mib: 1,
        ..Job::new("export default (_, { ask }) => ask().catch((e) => e.name + ' ' + e.code)")
    };
    let run = service.start(&job);
    let call = service.call_of(run);
    service.answer(&call, &Model::Bytes(vec![1; (1 << 20) + 1]));
    let ended = service.end_of(run);
    ended.assert_value(r#""RangeError VALUE_TOO_LARGE""#);

    let run = service.start(&job);
    let call = service.call_of(run);
    let many = (0..1_000_000).map(|i| Model::Array(vec![number(i)]));
    service.answer(&call, &Model::Array(many.collect()));
    service.end_of(run).assert_limit("memory");
    assert_next_works(service);
}

/// Settling a promise with an object asks it for `then`, which a program can answer with code.
#[test]
fn code_that_an_answer_sets_off_stays_within_the_limits() {
    // The job must not run either: the order to stop is used up by the getter.
    for first in ["", "Promise.resolve().then(() => { while (true) {} });"] {
        let mut service = Service::new();
        let code = format!(
            "export default async (_, {{ ask }}) => {{
               Object.defineProperty(Object.prototype, 'then', {{ get() {{ {first} while (true) {{}} }} }});
               await ask();
             }}"
        );
        let run = service.start(&Job {
            host: &["ask"],
            // Not wall time: on a busy machine that could be over before the call.
            cpu_ms: 300,
            ..Job::new(&code)
        });
        let call = service.call_of(run);
        service.answer(&call, &service::object(vec![("a", number(1))]));
        service.end_of(run).assert_limit("cpu");
        assert_next_works(service);
    }
}

/// The order to stop comes while a module runs that `import()` brought in. Nothing after it may run.
#[test]
fn a_program_that_is_stopped_in_an_import_stays_stopped() {
    for module in [
        "Promise.resolve().then(() => { while (true) {} }); while (true) {}",
        // The language calls it: what `import()` gives is the result of a promise.
        "export function then() { Promise.resolve().then(() => { while (true) {} }); while (true) {} }",
    ] {
        let mut service = Service::new();
        service
            .run(&Job {
                // Not wall time: on a busy machine that could be over before the module runs.
                cpu_ms: 300,
                modules: &[("m", module)],
                ..Job::new(
                    "import('m').catch(() => { while (true) {} }); await new Promise(() => {})",
                )
            })
            .assert_limit("cpu");
        assert_next_works(service);
    }
}

#[test]
fn timers_and_answers_do_not_hold_up_each_other() {
    let mut service = Service::new();
    // Neither the endless timer nor the endless calls may starve the other.
    let run = service.start(&Job {
        host: &["ask"],
        ..Job::new(
            "export default (_, { ask }) => new Promise((done) => {
               let turns = 0, answers = 0;
               const look = () => { if (turns > 20 && answers > 20) done('both') };
               setInterval(() => { turns++; look() }, 0);
               const again = () => ask().then(() => { answers++; look(); again() });
               again(); again();
             })",
        )
    });
    let ended = loop {
        match service.next() {
            Message::Call(call) => service.answer(&call, &Model::Null),
            Message::Ended(id, ended) if id == run => break ended,
            other => panic!("{other:?}"),
        }
    };
    ended.assert_value(r#""both""#);
}

#[test]
fn after_the_last_answer_nothing_can_settle_a_promise() {
    let mut service = Service::new();
    let run = service.start(&Job {
        host: &["ask"],
        ..Job::new("export default (_, { ask }) => { ask(); return new Promise(() => {}) }")
    });
    let call = service.call_of(run);
    service.answer(&call, &Model::Null);
    service
        .end_of(run)
        .assert_error("Error: The program waits for a promise that nothing can settle");
}

/// The answers that came with the one the module's top level waited for are not lost.
#[test]
fn answers_that_come_early_wait_for_the_program() {
    let mut service = Service::new();
    let run = service.start(&Job {
        host: &["ask"],
        ..Job::new(
            "export default (_, { ask }) => {
               const calls = [ask(1), ask(2), ask(3)];
               return calls[0].then(() => new Promise((done) => setTimeout(done, 1)))
                 .then(() => Promise.all(calls)).then((all) => all.join());
             }",
        )
    });
    let calls = [(); 3].map(|()| service.call_of(run));
    for call in &calls {
        service.answer(call, &call.value.clone());
    }
    service.end_of(run).assert_value(r#""1,2,3""#);
}

// A program that is alone reads its answers itself while it waits, and hears of all else.

/// Answers the first `count` calls of a run, unless it ends before.
fn answer_first(service: &mut Service, run: u32, count: usize) -> Option<Ended> {
    for _ in 0..count {
        match service.next() {
            Message::Call(call) => service.answer(&call, &call.value.clone()),
            Message::Ended(id, ended) if id == run => return Some(ended),
            other => panic!("{other:?}"),
        }
    }
    None
}

#[test]
fn a_program_that_reads_its_answers_is_stopped_by_all_that_stops_one() {
    let waits = "for (;;) await ask()";
    let computes = "for (let i = 0; i < 10; i++) await ask(); for (;;);";
    for (body, cpu_ms, wall_ms, half, limit) in [
        (waits, LONG, LONG, false, None),
        (waits, LONG, LONG, true, None),
        (computes, LONG, LONG, false, None),
        // On a busy machine these can be over before the last call. The end is the same.
        (waits, LONG, 300, false, Some("wall")),
        (waits, LONG, 300, true, Some("wall")),
        (computes, LONG, 300, false, Some("wall")),
        (computes, 300, LONG, false, Some("cpu")),
    ] {
        let mut service = Service::new();
        let run = service.start(&Job {
            host: &["ask"],
            cpu_ms,
            wall_ms,
            ..Job::new(&format!(
                "export default async (_, {{ ask }}) => {{ {body} }}"
            ))
        });
        let ended = answer_first(&mut service, run, 10);
        // Part of a message that is not for it. The rest comes before a cancel, or after the end.
        let mut wire = Vec::new();
        for frame in frames(BYTES, 900, &[7; 100]) {
            frame.write_to(&mut wire).unwrap();
        }
        let (begin, rest) = wire.split_at(50);
        if half {
            service.write(begin);
        }
        let rest = if half { rest } else { &[] };
        if limit.is_none() {
            service.write(rest);
            service.cancel(run);
        }
        let ended = ended.unwrap_or_else(|| service.end_of(run));
        match limit {
            Some(limit) => ended.assert_limit(limit),
            None => assert_eq!(ended.outcome, Outcome::Cancelled, "{body}"),
        }
        if limit.is_some() {
            service.write(rest);
        }
        assert_next_works(service);
    }
}

/// The program computes right after an answer that it may have read itself, and for good.
#[test]
fn a_program_that_computes_after_its_answers_holds_up_nobody() {
    for shared in [false, true] {
        let mut command = command();
        if shared {
            command.arg("--shared-process");
        }
        let mut service = Service::with(command);
        let first = service.next();
        assert!(matches!(first, Message::Hello), "{first:?}");
        let run = service.start(&Job {
            host: &["ask"],
            ..Job::new(
                "export default async (_, { ask }) => {
                   for (let i = 0; i < 10; i++) await ask();
                   for (;;);
                 }",
            )
        });
        assert!(answer_first(&mut service, run, 10).is_none());
        let bytes = service.shared_bytes(b"abc");
        let other = service.start(&Job {
            tenant: if shared { 2 } else { 1 },
            host: &["ask"],
            shared_bytes: &[bytes],
            ..Job::new(
                "export default async ([bytes], { ask }) => {
                   let sum = 0;
                   for (let i = 0; i < 50; i++) sum += await ask(i);
                   return sum + bytes.length;
                 }",
            )
        });
        service.release(bytes);
        for _ in 0..50 {
            let call = service.call_of(other);
            service.answer(&call, &call.value.clone());
        }
        service.end_of(other).assert_value("1228");
        service.cancel(run);
        assert_eq!(service.end_of(run).outcome, Outcome::Cancelled);
        assert_next_works(service);
    }
}

/// The thread that reads gives it those then, also the ones that the program has read before it.
#[test]
fn answers_with_other_messages_between_them_reach_a_program_that_reads_in_their_order() {
    let mut service = Service::new();
    let run = service.start(&Job {
        host: &["ask"],
        ..Job::new(
            "export default async (_, { ask }) => {
               for (let i = 0; i < 10; i++) await ask();
               const all = [];
               for (let i = 0; i < 50; i++) {
                 const came = [];
                 await Promise.all([1, 2, 3].map((n) => ask(n).then((n) => came.push(n))));
                 all.push(came.join(''));
               }
               return [...new Set(all)].join();
             }",
        )
    });
    assert!(answer_first(&mut service, run, 10).is_none());
    for _ in 0..50 {
        let [one, two, three] = [(); 3].map(|()| service.call_of(run));
        service.at_once(|service| {
            service.answer(&three, &three.value.clone());
            let bytes = service.shared_bytes(b"abc");
            service.answer(&two, &two.value.clone());
            service.release(bytes);
            service.answer(&one, &one.value.clone());
        });
    }
    service.end_of(run).assert_value(r#""321""#);
    service.close().assert_quiet();
}

/// Such a program never waits.
#[test]
fn a_program_with_a_timer_that_is_always_due_gets_its_answers_in_their_order() {
    let mut service = Service::new();
    let run = service.start(&Job {
        host: &["ask"],
        ..Job::new(
            "export default async (_, { ask }) => {
               let goes = true;
               const tick = () => goes && setTimeout(tick, 0);
               tick();
               for (let i = 0; i < 300; i++) {
                 const came = [];
                 await Promise.all([1, 2, 3].map((n) => ask(n).then((n) => came.push(n))));
                 if (came.join() !== '1,2,3') throw new Error(came.join());
               }
               goes = false;
               return 'all';
             }",
        )
    });
    for _ in 0..300 {
        let calls = [(); 3].map(|()| service.call_of(run));
        for call in &calls {
            service.answer(call, &call.value.clone());
        }
    }
    service.end_of(run).assert_value(r#""all""#);
    service.close().assert_quiet();
}

#[test]
fn the_end_of_the_pipe_ends_the_process_also_if_a_program_reads_it() {
    let mut service = Service::new();
    let run = service.start(&Job {
        host: &["ask"],
        ..Job::new("export default async (_, { ask }) => { for (;;) await ask() }")
    });
    assert!(answer_first(&mut service, run, 10).is_none());
    service.call_of(run);
    service.close().assert_quiet();
}

// Cancel.

#[test]
fn cancel_stops_a_program_wherever_it_is() {
    for body in [
        "return ask()",
        "ask(); while (true) {}",
        "ask(); while (true) try { while (true) {} } catch {}",
        "ask(); while (true) await 0",
        "ask(); return new Promise(() => setTimeout(() => {}, 1e8))",
        // The cancel comes while a timer is called, or between two of them.
        "setInterval(() => {}, 0); ask(); return new Promise(() => {})",
        "for (let i = 0; i < 9999; i++) setInterval(() => {}, 0); ask(); return new Promise(() => {})",
        "setTimeout(() => { ask(); while (true) try { while (true) {} } catch {} }, 0); return new Promise(() => {})",
        "setTimeout(() => { ask(); while (true) console.log() }, 0); return new Promise(() => {})",
    ] {
        let mut service = Service::new();
        let run = service.start(&Job {
            host: &["ask"],
            ..Job::new(&format!(
                "export default async (_, {{ ask }}) => {{ {body} }}"
            ))
        });
        let call = service.call_of(run);
        service.cancel(run);
        assert_eq!(service.end_of(run).outcome, Outcome::Cancelled, "{body}");
        // Late ones, for a run that is no more.
        service.cancel(run);
        service.answer(&call, &string("poison"));
        assert_next_works(service);
    }
}

/// Wherever a cancel arrives while a run begins or ends, there is one end, and it is one of two.
#[test]
fn cancel_at_any_moment_gives_one_end() {
    let mut service = Service::new();
    let text = service.text("export default 1");
    for i in 0..200 {
        let run = service.start_text(text, &Job::default());
        for _ in 0..i * 50 {
            std::hint::spin_loop();
        }
        service.cancel(run);
        let Message::Ended(id, ended) = service.next() else {
            panic!("something else than the end");
        };
        assert_eq!(id, run);
        if ended.makes_forms {
            service.back(run);
        }
        if ended.outcome != Outcome::Cancelled {
            ended.assert_value("1");
        }
    }
    assert_next_works(service);
}

// Many.

#[test]
fn many_runs_at_once_do_not_mix() {
    let mut service = Service::new();
    let text = service.text(
        "import { twice } from 'm';
         globalThis.mine ??= [];
         export default async (id, { ask }) => {
           for (let i = 0; i < 10; i++) mine.push(await ask([id, i]));
           return twice(id) + ':' + mine.length + ':' + new Set(mine).size + ':' + mine[0];
         }",
    );
    for _ in 0..3 {
        let runs: Vec<(u32, u32)> = (0..25)
            .map(|i| {
                let run = service.start_text(
                    text,
                    &Job {
                        modules: &[("m", "export const twice = (n) => n * 2")],
                        host: &["ask"],
                        input: number(i),
                        ..Job::default()
                    },
                );
                (run, i)
            })
            .collect();
        let mut ends = Vec::new();
        // The runs that make compiled forms after their end.
        let mut making = Vec::new();
        while ends.len() < runs.len() || !making.is_empty() {
            match service.next() {
                Message::Call(call) => {
                    let Model::Array(value) = &call.value else {
                        panic!("{call:?}");
                    };
                    assert!(
                        runs.iter()
                            .any(|&(run, i)| run == call.run && value[0] == number(i))
                    );
                    // Belongs to this run and to no other.
                    service.answer(&call, &number(call.run));
                }
                Message::Ended(run, ended) => {
                    making.extend(ended.makes_forms.then_some(run));
                    ends.push((run, ended));
                }
                Message::Back(run) if making.contains(&run) => making.retain(|&other| other != run),
                other => panic!("{other:?}"),
            }
        }
        for (run, ended) in ends {
            let i = runs.iter().find(|(id, _)| *id == run).unwrap().1;
            ended.assert_value(&format!("\"{}:10:1:{run}\"", i * 2));
        }
    }
    service.close().assert_quiet();
}

#[test]
fn a_released_text_stays_with_the_runs_that_have_it() {
    let mut service = Service::new();
    let text = service.text("export default async (_, { ask }) => [await ask(), 'old']");
    let run = service.start_text(
        text,
        &Job {
            host: &["ask"],
            ..Job::default()
        },
    );
    service.release(text);
    let call = service.call_of(run);
    service.answer(&call, &number(1));
    service.end_of(run).assert_value(r#"[1,"old"]"#);
    service.start_text(text, &Job::default());
    service.end().assert_said(1, "unknown-object");
}

/// A message larger than any pipe, both ways, with others going past it.
#[test]
fn large_values_go_in_and_out() {
    let mut service = Service::new();
    let large = string(&"Ж".repeat(6 << 20));
    let echo = |input: &Model| Job {
        input: input.clone(),
        value_bytes: 32 << 20,
        ..Job::new("export default (input) => input")
    };
    let first = service.start(&echo(&large));
    let second = service.start(&echo(&large));
    let small = service.start(&echo(&number(5)));
    service.end_of(small).assert_value("5");
    for run in [first, second] {
        assert_eq!(service.end_of(run).outcome, Outcome::Ok(large.clone()));
    }
    service.close().assert_quiet();
}

// The end of the process.

#[test]
fn closing_the_pipe_ends_the_process_and_its_programs() {
    let mut service = Service::new();
    let run = service.start(&Job {
        host: &["ask"],
        ..Job::new("export default (_, { ask }) => { ask(); while (true) {} }")
    });
    service.call_of(run);
    service.close().assert_quiet();
}

#[test]
fn a_wrong_message_ends_the_process_with_the_name_of_the_error() {
    type Wrong = fn(&mut Service);
    let wrong: [(&str, Wrong); 11] = [
        ("out-of-order", |service| {
            service.send(1, 0, b"isotape\0\x02\0\0\0")
        }),
        ("unknown-kind", |service| service.send(18, 1, &[])),
        ("unknown-object", |service| service.release(9)),
        ("object-in-use", |service| {
            service.send(6, 5, &[0]);
            service.send(6, 5, &[0]);
        }),
        ("run-in-use", |service| {
            let text = service.text("export default new Promise((d) => setTimeout(d, 1e8))");
            let body = service.start_body(text, &Job::default());
            service.send(START, 7, &body);
            service.send(START, 7, &body);
        }),
        ("unknown-call", |service| {
            let run = service.start(&Job {
                host: &["ask"],
                ..Job::new("export default (_, { ask }) => ask()")
            });
            let mut call = service.call_of(run);
            call.call += 1;
            service.answer_failed(&call);
        }),
        ("unknown-tag", |service| {
            let text = service.text("export default 1");
            let mut body = service.start_body(text, &Job::default());
            *body.last_mut().unwrap() = 99;
            service.send(START, 7, &body);
        }),
        ("unknown-object", |service| {
            // Shared bytes that never came, in an answer.
            let run = service.start(&Job {
                host: &["ask"],
                ..Job::new("export default (_, { ask }) => ask()")
            });
            let call = service.call_of(run);
            service.send(3, run, &[call.call as u8, 0, 12, 4]);
        }),
        ("heap_bytes is", |service| {
            service.start(&Job {
                heap_mib: 4,
                ..Job::new("export default 1")
            });
        }),
        ("host_calls is 0", |service| {
            service.start(&Job {
                host_calls: 0,
                ..Job::new("export default 1")
            });
        }),
        ("bytes of heap and this process has", |service| {
            for _ in 0..2 {
                service.start(&Job {
                    heap_mib: 2048,
                    ..Job::new("export default new Promise((d) => setTimeout(d, 1e8))")
                });
            }
        }),
    ];
    for (name, send) in wrong {
        let mut service = Service::new();
        send(&mut service);
        service.end().assert_said(1, name);
    }
}

#[test]
fn a_service_of_another_release_is_refused() {
    for (kind, body, name) in [
        (6, &b"\0"[..], "no-hello"),
        (1, b"isotapE\0\x02\0\0\0", "no-hello"),
        (1, b"isotape\0\x01\0\0\0", "wrong-version"),
    ] {
        let mut service = Service::silent(command());
        service.send(kind, 0, body);
        service.end().assert_said(1, name);
    }
}

#[test]
fn a_pipe_that_ends_in_the_middle_of_a_message_is_an_error() {
    let mut service = Service::new();
    let text = service.text("export default 1");
    let body = service.start_body(text, &Job::default());
    let mut frame = vec![
        2,
        0,
        body.len() as u8,
        0,
        1,
        0,
        0,
        0,
        body.len() as u8,
        0,
        0,
        0,
    ];
    frame.extend(&body[..body.len() - 1]);
    service.write(&frame);
    service.close().assert_said(1, "truncated");
}

/// `malloc` ends the process without a word when it is asked for 2 GiB at once. So the header is enough,
/// whatever the kind.
#[test]
fn a_message_too_large_for_malloc_is_refused_by_name() {
    let total: u32 = (2032 << 20) + 1;
    for kind in [
        Kind::Hello,
        Kind::Start,
        Kind::Answer,
        Kind::Cancel,
        Kind::Prepare,
        Kind::Text,
        Kind::Bytes,
        Kind::Environment,
        Kind::Release,
    ] {
        eprintln!("{kind:?}");
        let mut service = match kind {
            Kind::Hello => Service::silent(service::command()),
            _ => Service::new(),
        };
        // The header of the first of many frames: kind, length, id, total. Nothing of the payload comes.
        let id = u8::from(kind != Kind::Hello);
        let mut frame = [kind as u8, 0, 1, 0, id, 0, 0, 0].to_vec();
        frame.extend(total.to_le_bytes());
        service.write(&frame);
        service.close().assert_said(1, "too-large");
    }
}

/// The system refuses the filter: here another filter does, in a container it may be its rules.
#[test]
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn without_the_lock_nothing_runs() {
    use std::os::unix::process::CommandExt;

    let mut command = command();
    // SAFETY: between fork and exec this makes two system calls and touches only its own stack.
    unsafe {
        command.pre_exec(|| {
            refuse(
                libc::SYS_seccomp,
                libc::SECCOMP_RET_ERRNO | libc::EPERM as u32,
            )
        });
    }
    assert_refuses(command);
}

/// The rules that the service was started under may end whoever makes this call. The starter finds that out, and starts
/// workers with the option.
#[test]
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn programs_do_not_give_way_if_the_worker_was_told_so() {
    use std::os::unix::process::CommandExt;

    let service = |options: &[&str], how: u32| {
        let mut command = command();
        command.args(options);
        // SAFETY: as above.
        unsafe { command.pre_exec(move || refuse(libc::SYS_setpriority, how)) };
        Service::with(command)
    };
    let mut told = service(&["--same-turn"], libc::SECCOMP_RET_KILL_PROCESS);
    told.run(&Job::new("export default 1")).assert_value("1");
    told.close().assert_quiet();

    let refused = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
    let why =
        "programs cannot have their turn on a processor after the service: Operation not permitted";
    service(&[], refused).end().assert_said(1, why);
}

/// Some start a service in a process namespace of its own and leave it the `/proc` of the outer one. V8's threads have other numbers
/// there, and these could be those of other processes.
#[test]
#[cfg(target_os = "linux")]
fn programs_do_not_give_way_where_proc_counts_threads_in_another_way() {
    const APART: [&str; 3] = ["--user", "--pid", "--fork"];
    let can = Command::new("unshare").args(APART).arg("true").status();
    if !can.is_ok_and(|status| status.success()) {
        assert!(std::env::var_os("ISOTAPE_TEST_APART").is_none());
        println!("nobody may make a process namespace here");
        return;
    }
    let service = |options: &[&str]| {
        let mut command = Command::new("unshare");
        command
            .args(APART)
            .arg(env!("CARGO_BIN_EXE_isotape-worker"));
        command.arg("serve").args(options).env_clear();
        Service::with(command)
    };
    let why = "programs cannot have their turn on a processor after the service: /proc is that of another process namespace";
    service(&[]).end().assert_said(1, why);

    let mut told = service(&["--same-turn"]);
    told.run(&Job::new("export default 1")).assert_value("1");
    told.close().assert_quiet();
}

/// macOS takes no second sandbox: here the first one allows everything, in an app it has rules.
#[test]
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn without_the_lock_nothing_runs() {
    let worker = env!("CARGO_BIN_EXE_isotape-worker");
    let mut command = Command::new("/usr/bin/sandbox-exec");
    command.args(["-p", "(version 1)(allow default)", worker, "serve"]);
    assert_refuses(command);
}

/// With `--rules` the starter sends the rules of the sandbox first. All that comes behind them is the service's.
#[test]
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn the_rules_of_the_sandbox_come_before_all_else() {
    let begin = |first: &[u8]| {
        let mut command = service::command();
        command.arg("--rules");
        let mut service = Service::silent(command);
        service.at_once(|service| {
            service.write(first);
            service.send(Kind::Hello as u16, 0, &isotape_protocol::write_hello());
        });
        service
    };
    let mut rules = Vec::new();
    isotape_sandbox::Rules::make().send(&mut rules).unwrap();
    // The second: this macOS did not let the starter make any, so the worker does.
    for rules in [&rules[..], &[0; 4]] {
        let mut service = begin(rules);
        assert!(matches!(service.next(), Message::Hello));
        service.run(&Job::new("export default 1")).assert_value("1");
        service.close().assert_quiet();
    }

    begin(&[255; 4]).end().assert_said(1, "these are no rules");
    let none = [&500_u32.to_le_bytes()[..], &[0; 500]].concat();
    let mut service = begin(&none);
    let Message::Unavailable(why) = service.next() else {
        panic!("it went on without the lock");
    };
    assert!(why.starts_with("the sandbox for the worker process is not available"));
    assert_eq!(service.end().code, Some(1));
}

/// Where isotape has no sandbox yet. The other tests of the worker need one that runs, so they fail there.
#[test]
#[cfg(not(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "aarch64")
)))]
fn without_the_lock_nothing_runs() {
    assert_refuses(service::command());
}

/// The zone of the machine is none of a program's business, and the lock hides its file.
#[test]
#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "aarch64")
))]
fn programs_see_utc() {
    let mut command = command();
    command.env("TZ", "America/New_York");
    let mut service = Service::with(command);
    assert!(matches!(service.next(), Message::Hello));
    let zone = "export default [new Date(0).getTimezoneOffset(), new Date(0).getHours(),
         Intl.DateTimeFormat().resolvedOptions().timeZone].join(' ')";
    // The second one asks a process that has looked for the zone already.
    for _ in 0..2 {
        service.run(&Job::new(zone)).assert_value("\"0 0 UTC\"");
    }
    service.close().assert_quiet();
}

fn assert_refuses(command: Command) {
    let mut service = Service::with(command);
    // The service sends more before it has an answer; none of it may run.
    service.start(&Job::new("export default 1"));
    let Message::Unavailable(why) = service.next() else {
        panic!("it went on without the lock");
    };
    assert!(why.starts_with("the sandbox for the worker process is not available"));
    let mut end = service.end();
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        // The library of macOS that sets the sandbox up has a line of its own.
        let theirs = "sandbox initialization failed: Operation not permitted\n";
        end.said = end.said.strip_prefix(theirs).unwrap().into();
    }
    end.assert_said(1, &why);
}

/// V8 asks for the number of processors when two of its threads first want the same mutex, and the C library
/// looks for it in files, which the lock forbids. That is likely when V8's threads wake up after a while with
/// nothing to do, but not certain: on glibc 2.28 about half of the workers here asked.
#[test]
fn a_worker_that_looks_for_the_number_of_processors_goes_on() {
    std::thread::scope(|threads| {
        for _ in 0..16 {
            threads.spawn(|| {
                let mut service = Service::new();
                let waits = Job {
                    wall_ms: 1000,
                    ..Job::new("setTimeout(() => {}, 1e6); await new Promise(() => {})")
                };
                service.run(&waits).assert_limit("wall");
                service
                    .run(&Job::new(
                        "const kept = [];
                         for (let i = 0; i < 1000; i++) kept.push({ text: 'x'.repeat(100) });
                         export default new Uint8Array(1 << 20).length",
                    ))
                    .assert_value("1048576");
                service.close().assert_quiet();
            });
        }
    });
}

/// The lock reports a forbidden call by SIGSYS. Whoever starts the service may have blocked it.
#[test]
#[cfg(target_os = "linux")]
fn a_blocked_signal_does_not_hide_a_forbidden_call() {
    use std::os::unix::process::CommandExt;

    fn block() -> std::io::Result<()> {
        // SAFETY: both calls get a set that lives as long as they run, and the first one fills it.
        unsafe {
            let mut signals = std::mem::zeroed();
            libc::sigemptyset(&mut signals);
            libc::sigaddset(&mut signals, libc::SIGSYS);
            libc::sigprocmask(libc::SIG_BLOCK, &signals, std::ptr::null_mut());
        }
        Ok(())
    }
    let mut command = command();
    // SAFETY: between fork and exec this makes a system call and touches only its own stack.
    unsafe { command.pre_exec(block) };
    let mut service = Service::with(command);
    service.run(&Job::new("export default 1")).assert_value("1");
    let mut threads = 0;
    for thread in std::fs::read_dir(format!("/proc/{}/task", service.id())).unwrap() {
        assert_unblocks_sigsys(&thread.unwrap().path().join("status"));
        threads += 1;
    }
    assert!(
        threads > 2,
        "V8's threads and that of the run are among them"
    );
    service.close().assert_quiet();
}

/// The core has the tests of what it does. Here only that a worker asks for it: the thread of the last run waits with the
/// isolate then, and a run that it does not fit needs another thread.
#[cfg(target_os = "linux")]
#[test]
fn a_worker_keeps_an_isolate_ready() {
    let mut service = Service::new();
    let job = Job::new("export default 1");
    assert_keeps_an_isolate(&mut service, &job);
    service.close().assert_quiet();
}

/// 80 MiB once it is loaded: too much, unless the service asks for it.
#[cfg(target_os = "linux")]
#[test]
fn a_worker_keeps_a_large_state_ready_for_a_service_that_wants_everything() {
    let mut setup = Service::new();
    let code = "globalThis.all = Array.from({ length: 5 }, () => new Array(4 << 20).fill(null))";
    let state = setup.prepare(&Job {
        heap_mib: 256,
        ..Job::new(code)
    });
    let Outcome::Environment(state) = setup.end_of(state).outcome else {
        panic!("no state");
    };
    let mut service = Service::new();
    let environment = service.environment(&state);
    let job = Job {
        environment,
        keep_ready: 2,
        heap_mib: 256,
        ..Job::new("export default all.length - 4")
    };
    assert_keeps_an_isolate(&mut service, &job);
    service.close().assert_quiet();
}

/// Before any run, so a thread for runs is there that no run was on. A run that it does not fit needs another.
#[cfg(target_os = "linux")]
#[test]
fn a_worker_loads_a_state_ahead_when_it_is_told_to() {
    let mut setup = Service::new();
    let state = setup.prepare(&Job::new("globalThis.one = 1"));
    let Outcome::Environment(state) = setup.end_of(state).outcome else {
        panic!("no state");
    };
    let mut service = Service::new();
    let environment = service.environment(&state);
    let job = Job {
        environment,
        keep_ready: 2,
        // Not the same as the other limit: the worker must not take one for the other.
        buffers_mib: 1,
        ..Job::new("export default one")
    };
    service.load_ahead(environment, &job);
    let of_runs = || {
        let threads = std::fs::read_dir(format!("/proc/{}/task", service.id())).unwrap();
        let names = threads.map(|it| std::fs::read_to_string(it.unwrap().path().join("comm")));
        names
            .filter(|name| matches!(name, Ok(name) if name == "isotape-run\n"))
            .count()
    };
    let latest = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while of_runs() == 0 {
        assert!(std::time::Instant::now() < latest, "nothing was loaded");
        std::thread::yield_now();
    }
    service.run(&job).assert_value("1");
    service.release(environment);
    service.run(&Job::new("export default 1")).assert_value("1");
    service.close().assert_quiet();
}

#[cfg(target_os = "linux")]
#[track_caller]
fn assert_keeps_an_isolate(service: &mut Service, job: &Job) {
    let threads = format!("/proc/{}/task", service.id());
    // Of those for runs, once all of them sleep.
    let count = || {
        loop {
            let threads = std::fs::read_dir(&threads).unwrap().map(|it| it.unwrap());
            let states: Vec<_> = threads
                .map(|thread| std::fs::read_to_string(thread.path().join("stat")).unwrap())
                .filter_map(|stat| Some(stat.split_once("(isotape-run) ")?.1.starts_with('S')))
                .collect();
            if states.iter().all(|sleeps| *sleeps) {
                return states.len();
            }
            std::thread::yield_now();
        }
    };
    for _ in 0..2 {
        service.run(job).assert_value("1");
        // The next run gets the thread of this one if nothing keeps it. A thread can sleep for a moment before it is
        // free, so once in a while this would not see that no isolate is kept. It is never red without a reason.
        count();
    }
    let other = Job {
        heap_mib: 65,
        ..Job::new("export default 1")
    };
    service.run(&other).assert_value("1");
    assert!(count() >= 2, "the thread of the last run was free");
}

/// V8 does not wait for its threads to be ready, so one may still be starting. It blocks the signal for a
/// moment then, three times: the C library starts a thread with all signals blocked, V8's allocator
/// blocks them all while it holds its lock, and the kernel blocks them all while our handler answers a call.
/// So this waits for the thread itself. If it sleeps with SIGSYS alone blocked, it will stay so.
#[cfg(target_os = "linux")]
#[track_caller]
fn assert_unblocks_sigsys(status: &std::path::Path) {
    const SIGSYS_BIT: u64 = 1 << (libc::SIGSYS - 1);
    let mut asleep_since = None;
    loop {
        let status = std::fs::read_to_string(status).unwrap();
        let value = |key| {
            let mut lines = status.lines();
            lines
                .find_map(|line| line.strip_prefix(key))
                .unwrap()
                .trim()
        };
        let blocked = u64::from_str_radix(value("SigBlk:"), 16).unwrap();
        if blocked & SIGSYS_BIT == 0 {
            return;
        }
        // The kernel writes these lines one after another, and the thread may wake up between them. If this
        // number is the same in two texts, it has slept from one to the other.
        let sleeps = value("voluntary_ctxt_switches:").to_owned();
        let is_asleep = value("State:").starts_with('S') && blocked == SIGSYS_BIT;
        let asleep = is_asleep.then_some(sleeps);
        assert!(asleep.is_none() || asleep != asleep_since, "{status}");
        asleep_since = asleep;
        std::thread::yield_now();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
/// `how`: what the system does then, and with which error.
fn refuse(call: libc::c_long, how: u32) -> std::io::Result<()> {
    const fn step(code: u32, jump: u8, k: u32) -> libc::sock_filter {
        libc::sock_filter {
            code: code as u16,
            jt: 0,
            jf: jump,
            k,
        }
    }
    let mut steps = [
        // The number of the system call.
        step(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0),
        step(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, 1, call as u32),
        step(libc::BPF_RET | libc::BPF_K, 0, how),
        step(libc::BPF_RET | libc::BPF_K, 0, libc::SECCOMP_RET_ALLOW),
    ];
    let program = libc::sock_fprog {
        len: steps.len() as u16,
        filter: steps.as_mut_ptr(),
    };
    // SAFETY: `program` and its steps live until the calls return.
    let refused = unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
            || libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program) != 0
    };
    if refused {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Such a process is there before its tenant. Whenever that comes, its runs find what they always find.
#[test]
fn a_process_started_ahead_takes_runs_at_once() {
    for round in 0..5 {
        let mut command = command();
        command.arg("--ahead");
        // The runs are in the pipe before the worker is up, or come while it warms up.
        let mut service = Service::with(command);
        if round % 2 == 1 {
            assert!(matches!(service.next(), Message::Hello));
        }
        // All that the runs of one process may claim, so nothing is left for the warming up.
        let job = Job {
            heap_mib: 1744,
            ..Job::new("export default typeof globalThis.kept + (globalThis.kept = 1)")
        };
        let runs = [service.start(&job), service.start(&job)];
        if round % 2 == 0 {
            assert!(matches!(service.next(), Message::Hello));
        }
        for run in runs {
            service.end_of(run).assert_value("\"undefined1\"");
        }
        service.close().assert_quiet();
    }
}

/// It made one to warm up, and that is for the first run. One of another kind gets a thread of its own meanwhile.
#[cfg(target_os = "linux")]
#[test]
fn a_process_started_ahead_keeps_an_isolate_for_the_first_run() {
    let mut command = command();
    command.arg("--ahead");
    let mut service = Service::with(command);
    assert!(matches!(service.next(), Message::Hello));
    let threads = format!("/proc/{}/task", service.id());
    let states = || -> Vec<_> {
        let threads = std::fs::read_dir(&threads).unwrap().map(|it| it.unwrap());
        threads
            .filter_map(|thread| std::fs::read_to_string(thread.path().join("stat")).ok())
            .filter_map(|stat| Some(stat.split_once("(isotape-run) ")?.1.starts_with('S')))
            .collect()
    };
    // Once it is warm. A thread can sleep for a moment before that, so once in a while this would not see that no isolate is
    // kept. It is never red without a reason.
    let latest = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while states() != [true] {
        assert!(std::time::Instant::now() < latest, "it does not warm up");
        std::thread::yield_now();
    }
    let run = service.start(&Job {
        heap_mib: 65,
        host: &["ask"],
        ..Job::new("export default (_, { ask }) => ask()")
    });
    let Message::Call(call) = service.next() else {
        panic!("no call");
    };
    assert_eq!(states().len(), 2, "the thread that warmed up was free");
    service.answer(&call, &Model::Null);
    service.end_of(run).assert_value("null");
    service.close().assert_quiet();
}

/// The service has no need for it any more: before it is up, while it warms up, or while a state is to take the place of its
/// isolate.
#[test]
fn a_process_started_ahead_ends_at_any_moment() {
    let mut setup = Service::new();
    let state = setup.prepare(&Job::new("globalThis.one = 1"));
    let Outcome::Environment(state) = setup.end_of(state).outcome else {
        panic!("no state");
    };
    for round in 0..12 {
        let mut command = command();
        command.arg("--ahead");
        let mut service = Service::with(command);
        if round % 3 > 0 {
            assert!(matches!(service.next(), Message::Hello));
        }
        if round % 3 > 1 {
            let environment = service.environment(&state);
            let job = Job {
                environment,
                keep_ready: 2,
                ..Job::new("export default one")
            };
            service.load_ahead(environment, &job);
            // Or it is taken back first.
            if round % 2 == 1 {
                service.release(environment);
            }
        }
        service.close().assert_quiet();
    }
}

/// The service sends that as soon as such a process is up, so mostly while it still warms up.
#[test]
fn a_process_started_ahead_loads_the_state_it_is_sent() {
    let mut setup = Service::new();
    let state = setup.prepare(&Job::new("globalThis.one = 1"));
    let Outcome::Environment(state) = setup.end_of(state).outcome else {
        panic!("no state");
    };
    for _ in 0..5 {
        let mut command = command();
        command.arg("--ahead");
        let mut service = Service::with(command);
        assert!(matches!(service.next(), Message::Hello));
        let environment = service.environment(&state);
        let job = Job {
            environment,
            keep_ready: 2,
            ..Job::new("export default one")
        };
        service.load_ahead(environment, &job);
        service.run(&job).assert_value("1");
        service.run(&Job::new("export default 1")).assert_value("1");
        service.close().assert_quiet();
    }
}

#[test]
fn an_option_nobody_knows_starts_nothing() {
    for options in [&["--later"][..], &["--ahead", "--shared-process"]] {
        let output = service::command().args(options).output().unwrap();
        assert!(!output.status.success(), "{options:?}");
        assert!(output.stdout.is_empty(), "{options:?}");
    }
}
