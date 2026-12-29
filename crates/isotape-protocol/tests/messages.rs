//! Messages and the session: the shared vectors, damaged bytes, and a service that breaks the order.

mod common;
#[path = "common/vectors.rs"]
mod vectors;

use common::{
    Model, ModelSource, before, cases, check_message, check_session, decode_value, opened, source,
    text,
};
use isotape_protocol::{
    Answer, Code, EncodeError, EncodedValue, Ended, ErrorText, Header, KeepReady, Kind, Limit,
    Outcome, Session, SetupLimits, Str, ToWorker, Unavailable, Usage, Violation, frames,
    write_call, write_hello, write_taken, write_unavailable, write_worn_out,
};
use serde_json::{Value as Json, json};
use vectors::{hex, list, model, vectors};

fn header(kind: u16, id: u32) -> Header {
    Header {
        kind,
        id,
        length: 0,
        offset: 0,
        total: 0,
    }
}

fn string(value: Str<'_>) -> String {
    String::from_utf16(&text(value)).unwrap()
}

fn code(value: Code<Str<'_>>) -> Json {
    match value {
        Code::None => Json::Null,
        Code::Text(text) => string(text).into(),
        Code::Number(number) => number.into(),
    }
}

fn limits(limits: SetupLimits) -> Json {
    json!({
        "heapMiB": limits.heap_mib,
        "buffersMiB": limits.buffers_mib,
        "cpuMs": limits.cpu_ms,
        "wallMs": limits.wall_ms,
    })
}

/// The message in the notation of the vectors, and the value in it.
fn describe(message: ToWorker<'_>) -> (Json, Option<Model>) {
    let json = match message {
        ToWorker::Hello => json!({"type": "hello"}),
        ToWorker::Start(start) => {
            let mut all = limits(start.limits);
            all["outputBytes"] = start.output_bytes.into();
            all["valueBytes"] = start.value_bytes.into();
            all["hostCalls"] = start.host_calls.into();
            let mut json = json!({
                "type": "start",
                "tenant": start.tenant,
                "keepReady": match start.keep_ready {
                    KeepReady::Nothing => "nothing",
                    KeepReady::Auto => "auto",
                    KeepReady::Everything => "everything",
                },
                "limits": all,
                "code": start.code,
                "modules": start.modules.iter().map(|&(name, id)| json!([string(name), id])).collect::<Vec<_>>(),
                "host": start.host.iter().map(|&name| string(name)).collect::<Vec<_>>(),
            });
            if let Some(environment) = start.environment {
                json["environment"] = environment.into();
            }
            return (json, Some(decode_value(&start.input).unwrap()));
        }
        ToWorker::Answer { call, answer } => match answer {
            Answer::Value(value) => {
                let json = json!({"type": "answer", "call": call, "answer": "value"});
                return (json, Some(decode_value(&value).unwrap()));
            }
            Answer::Error { message, code: c } => json!({
                "type": "answer", "call": call, "answer": "error",
                "message": string(message), "code": code(c),
            }),
            Answer::Failed => json!({"type": "answer", "call": call, "answer": "failed"}),
        },
        ToWorker::Cancel => json!({"type": "cancel"}),
        ToWorker::Prepare(prepare) => json!({
            "type": "prepare",
            "limits": limits(prepare.limits),
            "trustedCode": string(prepare.trusted_code),
            "modules": prepare.modules.iter().map(|&(name, source)| json!([string(name), string(source)])).collect::<Vec<_>>(),
        }),
        ToWorker::Text(source) => json!({"type": "text", "source": string(source)}),
        ToWorker::Release => json!({"type": "release"}),
        ToWorker::LoadAhead(limits) => json!({
            "type": "load-ahead",
            "heapMiB": limits.heap_mib,
            "buffersMiB": limits.buffers_mib,
        }),
        ToWorker::Bytes | ToWorker::Environment => unreachable!("no vector has them"),
    };
    (json, None)
}

/// The run, or the object, that a vector of this kind is about.
fn id(kind: u16) -> u32 {
    match kind {
        1 => 0,
        3 | 4 => 1,
        9 => 200,
        10 => 9,
        _ => 100,
    }
}

#[test]
fn messages_of_the_service_are_read() {
    for vector in list(&vectors()["toWorker"]) {
        let name = &vector["name"];
        let kind = vector["kind"].as_u64().unwrap() as u16;
        let body = hex(vector["body"].as_str().unwrap());
        let mut session = before(kind);
        let message = session
            .receive(&header(kind, id(kind)), &body)
            .unwrap_or_else(|error| panic!("{name}: {error}"))
            .unwrap();
        let (json, value) = describe(message);

        let mut expected = vector["message"].clone();
        let place = expected.as_object_mut().unwrap();
        let input = place.remove("input").or_else(|| place.remove("value"));
        assert_eq!(json, expected, "{name}");
        assert_eq!(value, input.as_ref().map(model), "{name}");
    }
}

#[test]
fn wrong_messages_of_the_service_have_the_same_error() {
    for vector in list(&vectors()["wrongToWorker"]) {
        let kind = vector["kind"].as_u64().unwrap() as u16;
        let body = hex(vector["body"].as_str().unwrap());
        let mut session = before(kind);
        let error = session.receive(&header(kind, id(kind)), &body).unwrap_err();
        assert_eq!(error.name(), vector["error"], "{}", vector["name"]);
    }
}

fn write(message: &Json) -> Vec<u8> {
    let str = |json: &'_ Json| json.as_str().unwrap().to_owned();
    let u32 = |json: &Json| json.as_u64().unwrap() as u32;
    match message["type"].as_str().unwrap() {
        "hello" => write_hello(),
        "unavailable" => {
            let what = match message["what"].as_str().unwrap() {
                "sandbox" => Unavailable::Sandbox,
                _ => Unavailable::Other,
            };
            write_unavailable(what, &str(&message["message"]))
        }
        "call" => {
            let value = model(&message["value"]);
            let mut body = b"what was there".to_vec();
            let size = write_call(
                &mut body,
                u32(&message["call"]),
                u32(&message["fn"]),
                &mut ModelSource::default(),
                &source(&value),
                u32::MAX,
            )
            .unwrap();
            assert_eq!(size, message["size"]);
            body
        }
        "ended" => {
            let outcome = &message["outcome"];
            let mut body = b"what was there".to_vec();
            let to = &mut body;
            let ended = match outcome["type"].as_str().unwrap() {
                "ok" => {
                    let value = model(&outcome["value"]);
                    Ended::ok(to, &mut ModelSource::default(), &source(&value), u32::MAX).unwrap()
                }
                "error" => {
                    let error = &outcome["error"];
                    Ended::other(
                        to,
                        Outcome::Error(ErrorText {
                            name: error["name"].as_str().unwrap(),
                            message: error["message"].as_str().unwrap(),
                            stack: error["stack"].as_str().unwrap(),
                            code: match &error["code"] {
                                Json::String(code) => Code::Text(code),
                                Json::Number(code) => Code::Number(code.as_f64().unwrap()),
                                _ => Code::None,
                            },
                        }),
                    )
                }
                "limit" => Ended::other(
                    to,
                    Outcome::Limit(match outcome["limit"].as_str().unwrap() {
                        "memory" => Limit::Memory,
                        "cpu" => Limit::Cpu,
                        "wall" => Limit::Wall,
                        "process-memory" => Limit::ProcessMemory,
                        "process-memory-of-all" => Limit::ProcessMemoryOfAll,
                        _ => Limit::Value,
                    }),
                ),
                "cancelled" => Ended::other(to, Outcome::Cancelled),
                "input-too-large" => Ended::other(to, Outcome::InputTooLarge),
                "limits-too-small" => Ended::other(
                    to,
                    Outcome::LimitsTooSmall {
                        heap_mib: u32(&outcome["heapMiB"]),
                        buffers_mib: u32(&outcome["buffersMiB"]),
                    },
                ),
                "environment" => {
                    Ended::other(to, Outcome::Environment(&hex(&str(&outcome["state"]))))
                }
                "cannot-be-kept" => {
                    Ended::other(to, Outcome::CannotBeKept(&str(&outcome["message"])))
                }
                "not-begun" => Ended::other(to, Outcome::NotBegun),
                "no-room" => Ended::other(to, Outcome::NoRoom),
                other => panic!("{other} is no outcome"),
            };
            let ended = match message["stays"].as_bool() {
                Some(true) => ended.staying(),
                _ => ended,
            };
            let ended = match message["makesForms"].as_bool() {
                Some(true) => ended.making_forms(),
                _ => ended,
            };
            let ended = match message["clearsUp"].as_bool() {
                Some(true) => ended.clearing_up(),
                _ => ended,
            };
            let ended = match message.get("callsNotSent") {
                Some(calls) => ended.calls_not_sent(u32(calls)),
                None => ended,
            };
            ended.finish(
                &hex(&str(&message["stdout"])),
                &hex(&str(&message["stderr"])),
                message["truncated"].as_bool().unwrap(),
                Usage {
                    waited_ms: message["waitedMs"].as_f64().unwrap(),
                    wall_ms: message["wallMs"].as_f64().unwrap(),
                    cpu_ms: message["cpuMs"].as_f64().unwrap(),
                },
            );
            body
        }
        "worn-out" => write_worn_out(message["tenant"].as_u64().unwrap() as u32),
        "leaving" | "back" => Vec::new(),
        "taken" => {
            let mut body = Vec::new();
            write_taken(&mut body, u32(&message["bytes"]));
            body
        }
        other => panic!("{other} does not go to the service"),
    }
}

#[test]
fn messages_to_the_service_are_written() {
    for vector in list(&vectors()["toService"]) {
        let expected = hex(vector["body"].as_str().unwrap());
        let written = write(&vector["message"]);
        assert!(
            written == expected,
            "{}: wrote {written:02x?}",
            vector["name"]
        );
    }
}

#[test]
fn arguments_and_results_keep_to_their_limit() {
    let value = Model::Null;
    let call = |most| {
        let mut from = ModelSource::default();
        write_call(&mut Vec::new(), 1, 0, &mut from, &source(&value), most)
    };
    let ok = |most| {
        let mut from = ModelSource::default();
        Ended::ok(&mut Vec::new(), &mut from, &source(&value), most).map(|_| ())
    };
    assert_eq!((call(40), ok(40)), (Ok(40), Ok(())));
    assert_eq!(call(39), Err(EncodeError::TooLarge));
    assert_eq!(ok(39), Err(EncodeError::TooLarge));
}

/// The two flags exclude each other, so the number is left out.
#[test]
fn an_end_whose_thread_goes_on_says_no_number_of_calls() {
    let body = |calls| {
        let usage = Usage {
            waited_ms: 4.0,
            wall_ms: 2.5,
            cpu_ms: 1.0,
        };
        let mut body = Vec::new();
        let ended = Ended::other(&mut body, Outcome::Cancelled).staying();
        ended.calls_not_sent(calls).finish(b"", b"", false, usage);
        body
    };
    assert_eq!(body(3), body(0));
}

#[test]
fn error_texts_are_cut_between_characters() {
    let body = |message: &str| {
        let outcome = Outcome::Error(ErrorText {
            name: "",
            message,
            stack: "",
            code: Code::None,
        });
        let usage = Usage {
            waited_ms: f64::NEG_INFINITY,
            wall_ms: f64::NAN,
            cpu_ms: -1.0,
        };
        let mut body = Vec::new();
        Ended::other(&mut body, outcome).finish(b"", b"", false, usage);
        body
    };
    // The end, an empty name, then the length: 8192 units, 8191, and 8192 wide ones.
    let a = |count| "a".repeat(count);
    assert_eq!(body(&a(8193))[..6], [1, 0, 0x80, 0x80, 1, b'a']);
    assert_eq!(body(&(a(8191) + "😀"))[..5], [1, 0, 0xfe, 0x7f, b'a']);
    assert_eq!(body(&(a(8190) + "😀"))[..7], [1, 0, 0x81, 0x80, 1, 0, b'a']);
    assert!(
        body("").ends_with(&[0; 24]),
        "a time is never NaN or below 0"
    );
}

#[test]
fn nothing_comes_before_the_greeting_and_it_comes_once() {
    let mut session = Session::new();
    assert_eq!(session.check(&header(4, 1)), Err(Violation::NoHello));
    assert_eq!(session.check(&header(1, 0)), Ok(Kind::Hello));
    session.receive(&header(1, 0), &write_hello()).unwrap();
    assert_eq!(session.check(&header(1, 0)), Err(Violation::OutOfOrder));
    assert_eq!(session.check(&header(4, 1)), Ok(Kind::Cancel));
    for kind in [0, 11, 16, 17, 18, 19, 20, u16::MAX] {
        assert_eq!(session.check(&header(kind, 1)), Err(Violation::UnknownKind));
    }
}

const FAILED: [u8; 2] = [7, 2];

#[test]
fn an_answer_needs_a_call_that_waits() {
    let mut session = opened();
    let answer = header(3, 1);
    assert_eq!(
        session.receive(&answer, &FAILED).unwrap_err(),
        Violation::UnknownCall
    );

    let mut session = opened();
    assert!(session.called(1, 7));
    assert!(!session.called(1, 7), "still waiting");
    assert!(session.receive(&answer, &FAILED).unwrap().is_some());
    assert!(session.called(1, 7), "free again");
    assert!(session.receive(&answer, &FAILED).unwrap().is_some());
    assert_eq!(
        session.receive(&answer, &FAILED).unwrap_err(),
        Violation::UnknownCall
    );
}

#[test]
fn what_comes_after_the_end_of_a_run_goes_nowhere() {
    let mut session = opened();
    assert!(session.called(1, 7));
    assert!(session.ended(1));
    assert!(!session.ended(1));
    assert!(!session.called(1, 8));
    assert!(session.receive(&header(3, 1), &FAILED).unwrap().is_none());
    assert!(session.receive(&header(4, 1), &[]).unwrap().is_none());
    // But it is read all the same.
    assert_eq!(
        session.receive(&header(4, 1), &[0]).unwrap_err(),
        Violation::TrailingBytes
    );
}

fn start(environment: u8, code: u8, module: u8) -> Vec<u8> {
    vec![
        1,
        environment,
        1,
        8,
        0,
        1,
        1,
        0,
        0x80,
        8,
        1,
        code,
        1,
        2,
        b'a',
        module,
        0, // No host functions. Then the padding, and the input: `undefined`.
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
    ]
}

#[test]
fn a_run_names_objects_that_were_sent() {
    // `opened` has the texts 1, 5 and 200 and the environment 9.
    let begin = |body: Vec<u8>| {
        let mut session = opened();
        session.receive(&header(7, 6), b"shared").unwrap();
        session.receive(&header(2, 100), &body).map(|_| ())
    };
    assert_eq!(begin(start(0, 1, 5)), Ok(()));
    assert_eq!(begin(start(9, 1, 1)), Ok(()));
    for wrong in [
        start(8, 1, 1),
        start(1, 1, 1),
        start(0, 2, 1),
        start(0, 9, 1),
        start(0, 6, 1),
        start(0, 1, 2),
        start(0, 1, 9),
        start(0, 0, 1),
    ] {
        assert_eq!(begin(wrong), Err(Violation::UnknownObject));
    }
}

#[test]
fn an_environment_is_loaded_ahead_once_and_before_any_run() {
    let limits = [8, 0];
    let new = || {
        let mut session = before(10);
        session.receive(&header(7, 6), b"shared").unwrap();
        session
    };
    let start = start(9, 1, 1);
    for wrong in [1, 6, 7] {
        assert_eq!(
            new().receive(&header(10, wrong), &limits).unwrap_err(),
            Violation::UnknownObject
        );
    }
    let mut session = new();
    session.receive(&header(10, 9), &limits).unwrap();
    let mut again = new();
    again.receive(&header(10, 9), &limits).unwrap();
    session.receive(&header(2, 100), &start).unwrap();
    let mut after_a_run = new();
    after_a_run.receive(&header(2, 100), &start).unwrap();
    assert!(after_a_run.ended(100));
    for mut session in [session, again, after_a_run] {
        assert_eq!(
            session.receive(&header(10, 9), &limits).unwrap_err(),
            Violation::OutOfOrder
        );
    }
}

#[test]
fn an_id_names_one_thing_at_a_time() {
    let mut session = opened();
    for kind in [6, 7, 8] {
        let body: &[u8] = &[2, b'x'];
        for taken in [1, 9] {
            assert_eq!(
                session.receive(&header(kind, taken), body).unwrap_err(),
                Violation::ObjectInUse
            );
        }
        assert!(session.receive(&header(9, 1), &[]).unwrap().is_some());
        assert_eq!(
            session.receive(&header(9, 1), &[]).unwrap_err(),
            Violation::UnknownObject
        );
        assert!(session.receive(&header(kind, 1), body).unwrap().is_some());
    }
    for (kind, body) in [(2, start(0, 5, 5)), (5, vec![8, 0, 1, 1, 0, 0])] {
        assert_eq!(
            session.receive(&header(kind, 1), &body).unwrap_err(),
            Violation::RunInUse
        );
    }
    assert!(session.ended(1));
    let prepare = [8, 0, 1, 1, 0, 0];
    assert!(session.receive(&header(5, 1), &prepare).unwrap().is_some());
    assert!(session.ended(1));
    assert!(
        session
            .receive(&header(2, 1), &start(0, 5, 5))
            .unwrap()
            .is_some()
    );
}

#[test]
fn a_process_says_once_that_it_is_leaving_and_still_ends_what_was_under_way() {
    let mut session = opened();
    assert!(session.leave());
    assert!(!session.leave());
    let start = start(0, 1, 5);
    let under_way = session.receive(&header(2, 100), &start).unwrap();
    assert!(matches!(under_way, Some(ToWorker::Start(_))));
    assert!(session.ended(100));
}

#[test]
fn a_process_says_once_that_it_is_worn_out_and_not_after_it_is_leaving() {
    let mut session = opened();
    // First nobody knows by whom.
    assert!(session.wear_out(0));
    assert!(!session.wear_out(0));
    assert!(session.wear_out(7));
    assert!(!session.wear_out(7));
    assert!(!session.wear_out(0));
    // A program is lost after all.
    assert!(session.leave());
    assert!(!session.leave());
    let mut session = opened();
    assert!(session.leave());
    assert!(!session.wear_out(7));
    let mut session = opened();
    assert!(session.wear_out(7));
    assert!(!session.wear_out(0));
}

#[test]
fn a_damaged_session_goes_on_or_ends_with_an_error() {
    let vectors = vectors();
    let bodies: Vec<(u16, Vec<u8>)> = list(&vectors["toWorker"])
        .iter()
        .map(|vector| {
            let kind = vector["kind"].as_u64().unwrap() as u16;
            (kind, hex(vector["body"].as_str().unwrap()))
        })
        .filter(|(kind, _)| *kind != 1)
        .collect();
    let (count, mut random) = cases(20_000);
    let (mut taken, mut answers) = (0, 0);
    for _ in 0..count {
        let mut wire = Vec::new();
        // What the messages of the vectors name.
        for (kind, id, body) in [
            (6, 1, &[2, b'x'][..]),
            (6, 5, &[2, b'x']),
            (6, 200, &[2, b'x']),
            (8, 9, b"state"),
        ] {
            put_message(&mut wire, kind, id, body);
        }
        for _ in 0..random.below(12) {
            let (kind, body) = random.pick(&bodies);
            put_message(&mut wire, kind, random.below(8) as u32, &body);
        }
        if random.below(4) > 0 {
            random.mutate(&mut wire);
        }
        let (more, of_them) = check_session(&wire);
        taken += more;
        answers += of_them;
    }
    // Most of it gets far, and is not refused at the first message.
    assert!(taken as u64 > 4 * count, "{taken} of {count}");
    assert!(answers > 0);
}

fn put_message(wire: &mut Vec<u8>, kind: u16, id: u32, body: &[u8]) {
    for frame in frames(kind, id, body) {
        frame.write_to(wire).unwrap();
    }
}

#[test]
fn damaged_messages_give_a_message_or_an_error() {
    let vectors = vectors();
    let bodies: Vec<_> = list(&vectors["toWorker"])
        .iter()
        .map(|vector| {
            let kind = vector["kind"].as_u64().unwrap() as u16;
            (kind, hex(vector["body"].as_str().unwrap()))
        })
        .collect();
    for (kind, body) in &bodies {
        assert!(check_message(*kind, body), "kind {kind}, not damaged yet");
    }
    let (count, mut random) = cases(50_000);
    for _ in 0..count {
        let (kind, mut body) = random.pick(&bodies);
        random.mutate(&mut body);
        check_message(kind, &body);
    }
}

/// The service puts the bytes that are named into memory of their own while they arrive.
#[test]
fn a_value_for_the_service_begins_with_where_its_longest_bytes_are() {
    const LONG: usize = 64 * 1024;
    let (count, mut random) = cases(300);
    for _ in 0..count {
        let mut lengths = Vec::new();
        let mut items = Vec::new();
        for number in 0..random.below(4) as u8 {
            items.push(random.model(2));
            let length = LONG - 1 + random.below(10);
            lengths.extend((length >= LONG).then_some((length, number)));
            items.push(Model::Bytes(vec![0xf0 | number; length]));
        }
        let value = match (random.below(3), items.pop()) {
            (0, Some(alone)) => {
                lengths.retain(|&(_, number)| {
                    alone == Model::Bytes(vec![0xf0 | number; length_of(&alone)])
                });
                alone
            }
            (_, last) => Model::Array([items, last.into_iter().collect()].concat()),
        };
        let mut from = ModelSource::default();
        let (mut call, mut end) = (Vec::new(), Vec::new());
        let size = write_call(&mut call, 300, 1, &mut from, &source(&value), u32::MAX).unwrap();
        assert_eq!(size, common::size(&value), "it does not count");
        assert!(call.len() <= size as usize + 3);
        Ended::ok(&mut end, &mut from, &source(&value), u32::MAX).unwrap();
        for (body, before) in [(call, 3), (end, 1)] {
            let may_have_one = !matches!(&value, Model::Bytes(bytes) if bytes.len() < LONG);
            assert_eq!(body[before] == 14, may_have_one);
            let start = before + if may_have_one { 9 } else { 0 };
            assert_eq!(
                decode_value(&EncodedValue::at(&body, start)).as_ref(),
                Ok(&value)
            );
            if !may_have_one {
                continue;
            }
            let [at, length] = [1, 5]
                .map(|i| u32::from_le_bytes(body[before + i..][..4].try_into().unwrap()) as usize);
            // The first, if several are the longest.
            let longest = lengths
                .iter()
                .copied()
                .max_by_key(|&(length, number)| (length, u8::MAX - number));
            match longest {
                None => assert_eq!((at, length), (0, 0)),
                Some((longest, number)) => {
                    assert_eq!((at % 8, length), (0, longest));
                    assert!(
                        body[at..at + length]
                            .iter()
                            .all(|&byte| byte == 0xf0 | number)
                    );
                }
            }
        }
    }
}

fn length_of(value: &Model) -> usize {
    match value {
        Model::Bytes(bytes) => bytes.len(),
        _ => 0,
    }
}

/// A value that cannot hold long bytes is not longer for it, and neither is one that is not for the service.
#[test]
fn a_plain_value_has_nothing_in_front() {
    for (value, bytes) in [
        (Model::Undefined, &[0_u8][..]),
        (Model::String(common::units("a")), &[7, 2, b'a']),
        (Model::Bytes(vec![5]), &[9, 1, 5]),
    ] {
        let mut body = Vec::new();
        let mut from = ModelSource::default();
        Ended::ok(&mut body, &mut from, &source(&value), u32::MAX).unwrap();
        assert_eq!(body, [&[0], bytes].concat());
    }
}
