//! Shared bytes on their way through the pipe of the real worker, and what hostile programs can do to
//! the ones who read them too.

mod service;

use isotape_protocol::{MAX_PAYLOAD, frames};
use service::{BYTES, Job, LONG, Service};

fn echo<'a>(ids: &'a [u32]) -> Job<'a> {
    Job {
        shared_bytes: ids,
        ..Job::new("export default (input) => input")
    }
}

#[test]
fn shared_bytes_of_any_length_arrive_whole() {
    // Around the ends of frames, of pages and of the buffer in front of the pipe.
    for length in [0, 1, 4096, 65_524, 65_525, 131_048, 16_384 * 9 + 1] {
        let bytes: Vec<u8> = (0..length as u32).map(|i| (i % 251) as u8).collect();
        let mut service = Service::new();
        let id = service.shared_bytes(&bytes);
        let ended = service.run(&echo(&[id]));
        let expected = service::Model::Array(vec![service::Model::Bytes(bytes)]);
        assert_eq!(ended.outcome, service::Outcome::Ok(expected), "{length}");
        service.close().assert_quiet();
    }
}

#[test]
fn other_messages_go_between_the_parts() {
    let mut service = Service::new();
    let [a, b] = [vec![1; 200_000], vec![2; 300_000]];
    let mut a = frames(BYTES, 101, &a);
    let mut b = frames(BYTES, 102, &b);
    loop {
        let two = [a.next(), b.next()];
        if two.iter().all(Option::is_none) {
            break;
        }
        for frame in two.into_iter().flatten() {
            let mut wire = Vec::new();
            frame.write_to(&mut wire).unwrap();
            service.write(&wire);
        }
        service.run(&Job::new("export default 1")).assert_value("1");
    }
    let program = Job {
        shared_bytes: &[101, 102],
        ..Job::new(
            "export default (all) => all.map((bytes) => [bytes.length, new Set(bytes).size, bytes[0]])",
        )
    };
    service
        .run(&program)
        .assert_value("[[200000,1,1],[300000,1,2]]");
    service.close().assert_quiet();
}

#[test]
fn released_bytes_stay_with_the_run_that_has_them_and_their_id_is_free() {
    let mut service = Service::new();
    service.send(BYTES, 100, b"old");
    let job = Job {
        host: &["ask"],
        shared_bytes: &[100],
        ..Job::new("export default async ([a], { ask }) => [a, ...await ask()]")
    };
    let run = service.start(&job);
    let call = service.call_of(run);
    service.release(100);
    service.send(BYTES, 100, b"new");
    service.answer_shared_bytes(&call, &[100]);
    service
        .end_of(run)
        .assert_value("[bytes[111, 108, 100],bytes[110, 101, 119]]");
    service.release(100);
    service.start(&job);
    service.end().assert_said(1, "unknown-object");
}

#[test]
fn an_answer_may_not_name_bytes_that_never_came() {
    let mut service = Service::new();
    let run = service.start(&Job {
        host: &["ask"],
        ..Job::new("export default (_, { ask }) => ask()")
    });
    let call = service.call_of(run);
    service.answer_shared_bytes(&call, &[100]);
    service.end().assert_said(1, "unknown-object");
}

#[test]
fn a_wrong_message_of_shared_bytes_ends_the_process_with_the_name_of_the_error() {
    let mut service = Service::new();
    service.send(BYTES, 100, b"one");
    service.send(BYTES, 100, b"two");
    service.end().assert_said(1, "object-in-use");

    let mut service = Service::new();
    let mut wire = Vec::new();
    for frame in frames(BYTES, 100, &[1; 100_000]) {
        frame.write_to(&mut wire).unwrap();
    }
    wire.pop();
    service.write(&wire);
    service.close().assert_said(1, "truncated");
}

/// The protocol lets a whole message overtake the parts of one with its kind and id.
#[test]
fn a_whole_message_is_not_mixed_with_the_parts_of_another() {
    let first = [1; 100_000];
    // The last one is as long as what is missing of the other.
    for length in [3, 50_000, first.len() - MAX_PAYLOAD] {
        let mut service = Service::new();
        let mut parts = frames(BYTES, 100, &first).map(|frame| {
            let mut wire = Vec::new();
            frame.write_to(&mut wire).unwrap();
            wire
        });
        service.write(&parts.next().unwrap());
        service.send(BYTES, 100, &vec![2; length]);
        let program = Job {
            shared_bytes: &[100],
            ..Job::new("export default ([bytes]) => [bytes.length, new Set(bytes).size, bytes[0]]")
        };
        let expected = format!("[{length},1,2]");
        service.run(&program).assert_value(&expected);
        service.write(&parts.next().unwrap());
        service.end().assert_said(1, "object-in-use");
    }
}

/// Its process keeps the mapping of the lost program, and the others read what the service sent.
#[test]
fn a_program_that_is_lost_with_shared_bytes_leaves_them_to_the_others() {
    let mut service = Service::new();
    let id = service.shared_bytes(&[7; 100_000]);
    let ids = [id];
    let other = service.start(&Job {
        host: &["ask"],
        shared_bytes: &ids,
        ..Job::new(
            "export default async ([b], { ask }) => { await ask().catch(() => 0); return [b[0], b[99999], new Set(b).size]; }",
        )
    });
    let call = service.call_of(other);
    let lost = service.start(&Job {
        shared_bytes: &ids,
        // Not wall time: on a busy machine that could be over before the program gets there.
        cpu_ms: 200,
        ..Job::new(
            "export default ([b]) => { b.fill(1); [].indexOf.call({ length: 2 ** 53 - 1 }, b); }",
        )
    });
    service.end_of(lost).assert_limit("cpu");
    service.leaving();
    service.release(id);
    service.answer_failed(&call);
    service.end_of(other).assert_value("[7,7,1]");
    drop(service);
}

/// All that programs side by side do to their arrays stays theirs.
#[test]
fn programs_side_by_side_do_not_see_each_others_writes() {
    let mut service = Service::new();
    let id = service.shared_bytes(&[7; 300_000]);
    let ids = [id];
    let runs: Vec<u32> = (0..32)
        .map(|i| {
            let code = format!(
                "export default ([b]) => {{
                   let mine = 7;
                   for (let round = 0; round < 20; round++) {{
                     if (b.some((x) => x !== mine)) return 'seen';
                     mine = {i};
                     b.fill(mine);
                   }}
                   return 'own';
                 }}"
            );
            service.start(&Job {
                shared_bytes: &ids,
                wall_ms: LONG,
                heap_mib: 16,
                ..Job::new(&code)
            })
        })
        .collect();
    for run in runs {
        service.end_of(run).assert_value("\"own\"");
    }
    service.close().assert_quiet();
}
