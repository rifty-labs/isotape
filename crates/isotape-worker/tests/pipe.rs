//! Damaged bytes on the pipe of the real worker, while programs run in it. Each layer that reads them
//! has a test of its own in `isotape-protocol`; here they go through all of it, V8 included.

mod service;

use isotape_protocol::frames;
use service::run_end::model::{Random, cases, encode_into};
use service::{ANSWER, BYTES, CANCEL, Job, RELEASE, START, Service, TEXT, put_string, put_varint};

const PROGRAMS: [&str; 5] = [
    "export default 1",
    "export default async (input, { ask }) => [input, await ask(input)]",
    "export default async (_, { ask }) => { await ask(1).catch(() => 0); return ask([2]) }",
    "import { x } from 'm'; export default (await import('m')).x + x",
    "export default new Promise((done) => setTimeout(done, 1))",
];

#[test]
fn damaged_bytes_end_the_process_with_a_word_or_not_at_all() {
    let (count, mut random) = cases(200);
    let mut refused = 0;
    for case in 0..count {
        let mut service = Service::new();
        // Two runs that wait for an answer, so that the bytes find something to be about.
        for _ in 0..2 {
            let run = service.start(&Job {
                host: &["ask"],
                ..Job::new(PROGRAMS[2])
            });
            service.call_of(run);
        }
        let mut messages = session(&mut service, &mut random);
        // Half of the cases damage what is in the messages, half the frames, some nothing.
        let inside = random.below(2) == 0;
        for _ in 0..random.below(4) {
            let which = random.below(messages.len());
            let (_, _, body) = &mut messages[which];
            if inside {
                random.mutate(body);
            }
        }
        let mut wire = Vec::new();
        for (kind, id, body) in &messages {
            for frame in frames(*kind, *id, body) {
                frame.write_to(&mut wire).unwrap();
            }
        }
        if !inside {
            random.mutate(&mut wire);
        }
        service.write(&wire);
        // Behind whole messages the worker still takes a run, unless they end it.
        let ended = inside.then(|| {
            let last = service.start(&Job::new("export default 42"));
            service.end_of_if_alive(last)
        });
        let end = service.close();
        assert_eq!(end.signal, None, "case {case}: {end:?}");
        match ended {
            Some(Some(ended)) => ended.assert_value("42"),
            // The other way round does not hold: a run reads its input on its own thread, and may
            // find it damaged after the last one has ended.
            Some(None) => assert_ne!(end.code, Some(0), "case {case}: {end:?}"),
            None => {}
        }
        if end.code != Some(0) {
            end.assert_said(1, "");
            let named = [
                "The other side broke the protocol (",
                "a run could not start: ",
            ];
            let is_named = named.iter().any(|name| end.said.contains(name));
            assert!(is_named, "case {case}: {end:?}");
            refused += 1;
        }
    }
    assert!(refused > 0 && refused < count, "{refused} of {count}");
}

/// Messages of every kind that this version takes, right by themselves.
fn session(service: &mut Service, random: &mut Random) -> Vec<(u16, u32, Vec<u8>)> {
    let program = random.pick(&PROGRAMS);
    let text = service.text(program);
    let modules: &[_] = match program.contains("import") {
        true => &[("m", "export const x = 1")],
        false => &[],
    };
    let mut messages = Vec::new();
    for turn in 0..=random.below(10) as u32 {
        let mut body = Vec::new();
        match random.below(10) {
            0..3 => {
                let job = Job {
                    host: &["ask"],
                    modules,
                    input: random.model(3),
                    heap_mib: 16,
                    ..Job::default()
                };
                // One in eight names a text that never came, one in eight a run that may be going.
                let code = if random.below(8) == 0 { 999 } else { text };
                let run = if random.below(8) == 0 { 1 } else { 10 + turn };
                body = service.start_body(code, &job);
                messages.push((START, run, body));
            }
            3..6 => {
                put_varint(&mut body, random.pick(&[1, 1, 1, 2, 7]));
                match random.below(3) {
                    0 => {
                        body.push(0);
                        encode_into(&mut body, &random.model(3), u32::MAX).unwrap();
                    }
                    1 => {
                        body.push(1);
                        put_string(&mut body, "no");
                        body.push(0);
                    }
                    _ => body.push(2),
                }
                messages.push((ANSWER, 1 + random.below(2) as u32, body));
            }
            6 => messages.push((CANCEL, 1 + random.below(12) as u32, body)),
            7..9 => {
                // Some never came, and some are there no more when the run reads its input.
                let id = 2000 + turn;
                messages.push((BYTES, id, vec![7; random.pick(&[0, 9, 70_000])]));
                let ids = [id, if random.below(8) == 0 { 999 } else { id }];
                let job = Job {
                    shared_bytes: &ids,
                    heap_mib: 16,
                    ..Job::default()
                };
                messages.push((START, 100 + turn, service.start_body(text, &job)));
                messages.push((RELEASE, id, Vec::new()));
            }
            _ => {
                put_string(&mut body, "export default 2");
                messages.push((TEXT, 1000 + turn, body));
                messages.push((RELEASE, 1000 + turn, Vec::new()));
            }
        }
    }
    messages
}
