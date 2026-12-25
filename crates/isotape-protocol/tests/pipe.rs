//! A whole session over real pipes, both ways in frames cut at arbitrary points. Node is the
//! service, with the client's own `Session`; this test plays the worker. Needs `node`.

mod common;

use std::{
    collections::HashMap,
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
    sync::mpsc::{Receiver, channel},
    thread,
};

use common::{Model, ModelSink, ModelSource, Random, source, text, units};
use isotape_protocol::{
    Answer, Code, Ended, FrameReader, Kind, Outcome, Session, ToWorker, Usage, frames, write_call,
    write_hello,
};

const PEER: &str = "../../packages/isotape/test/protocol/session-peer.ts";

/// Sends messages in turns, those with the same id one after the other.
fn send_all(messages: Receiver<(u16, u32, Vec<u8>)>, mut pipe: impl Write) {
    let mut random = Random(5);
    let mut lanes: Vec<(u32, Vec<Vec<u8>>)> = Vec::new();
    loop {
        let arrived = match lanes.is_empty() {
            true => match messages.recv() {
                Ok(message) => Some(message),
                Err(_) => return,
            },
            false => messages.try_recv().ok(),
        };
        if let Some((kind, id, body)) = arrived {
            let mut cut: Vec<_> = frames(kind, id, &body)
                .map(|frame| [&frame.header[..], frame.payload].concat())
                .collect();
            match lanes.iter_mut().find(|lane| lane.0 == id) {
                Some(lane) => lane.1.append(&mut cut),
                None => lanes.push((id, cut)),
            }
        }
        let (id, mut lane) = lanes.remove(0);
        let frame = lane.remove(0);
        if !lane.is_empty() {
            lanes.push((id, lane));
        }
        let mut rest = frame.as_slice();
        while !rest.is_empty() {
            let most = random.pick(&[20, 90_000]);
            let (piece, after) = rest.split_at(rest.len().min(1 + random.below(most)));
            if pipe.write_all(piece).is_err() {
                return; // Node has ended; its exit code says whether it was content.
            }
            rest = after;
        }
    }
}

fn finish(ended: Ended<'_>) {
    let usage = Usage {
        waited_ms: 0.0,
        wall_ms: 1.0,
        cpu_ms: 0.5,
    };
    ended.finish(b"out", b"", false, usage);
}

fn other(outcome: Outcome<'_>) -> Vec<u8> {
    let mut body = Vec::new();
    finish(Ended::other(&mut body, outcome));
    body
}

fn ok(value: &Model) -> Vec<u8> {
    let mut body = Vec::new();
    let mut from = ModelSource::default();
    finish(Ended::ok(&mut body, &mut from, &source(value), 8 << 20).unwrap());
    body
}

#[test]
fn a_session_with_node_over_pipes() {
    let mut node = Command::new("node")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join(PEER))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("this test needs Node 24 as `node`");
    let to_node = node.stdin.take().unwrap();
    let mut from_node = FrameReader::new(node.stdout.take().unwrap());
    let (send, messages) = channel();
    let sender = thread::spawn(move || send_all(messages, to_node));
    let say = |kind: Kind, id: u32, body: Vec<u8>| send.send((kind as u16, id, body)).unwrap();

    let mut session = Session::new();
    let mut texts = HashMap::new();
    let mut sink = ModelSink::default();
    let mut state = Vec::new();
    // The answers to the calls 10, 11 and 12 of the run that asks.
    let mut answers = vec![Model::Undefined; 3];
    let mut missing = 3;

    while let Some(header) = from_node.next_frame().unwrap() {
        let id = header.id;
        // Shared bytes are read straight to their place.
        let body = if session.check(&header).unwrap() == Kind::Bytes {
            let place = sink.shared.entry(id).or_default();
            place.resize(header.total as usize, 0);
            let start = header.offset as usize;
            let end = start + usize::from(header.length);
            from_node.read_exact(&mut place[start..end]).unwrap();
            header.is_last().then(Vec::new)
        } else {
            from_node.body(header, u32::MAX).unwrap()
        };
        let Some(body) = body else { continue };
        let Some(message) = session.receive(&header, &body).unwrap() else {
            continue;
        };
        match message {
            ToWorker::Hello => say(Kind::Hello, 0, write_hello()),
            ToWorker::Text(source) => {
                texts.insert(id, String::from_utf16(&text(source)).unwrap());
            }
            ToWorker::Bytes => {}
            ToWorker::Environment => state.clone_from(&body),
            ToWorker::Release => state.clear(),
            ToWorker::LoadAhead(_) => unreachable!("there are runs before it"),
            ToWorker::Prepare(_) => {
                assert!(session.ended(id));
                let state = vec![6; 300_000];
                let ended = other(Outcome::Environment(&state));
                say(Kind::Ended, id, ended);
            }
            ToWorker::Start(start) => match texts[&start.code].as_str() {
                "echo" => {
                    let input = start.input.read(&mut sink).unwrap();
                    assert!(session.ended(id));
                    say(Kind::Ended, id, ok(&input));
                }
                "ask" => {
                    for index in 0..3 {
                        let call = 10 + index;
                        assert!(session.called(id, call));
                        let value = Model::Number(index.into());
                        let mut from = ModelSource::default();
                        let mut body = Vec::new();
                        write_call(&mut body, call, 1, &mut from, &source(&value), 1000).unwrap();
                        say(Kind::Call, id, body);
                    }
                }
                "wait €" => {}
                "state" => {
                    assert_eq!(start.environment, Some(10));
                    assert!(session.ended(id));
                    say(Kind::Ended, id, ok(&Model::Number(state.len() as f64)));
                }
                "damage" => {
                    assert!(state.is_empty(), "it was released");
                    say(Kind::Release, id, Vec::new());
                }
                other => panic!("unknown program {other}"),
            },
            ToWorker::Answer { call, answer } => {
                answers[call as usize - 10] = match answer {
                    Answer::Value(value) => value.read(&mut sink).unwrap(),
                    Answer::Error {
                        message,
                        code: Code::Number(code),
                    } => Model::Array(vec![Model::String(text(message)), Model::Number(code)]),
                    Answer::Error { .. } => panic!("the code is a number"),
                    Answer::Failed => Model::String(units("failed")),
                };
                missing -= 1;
                if missing == 0 {
                    assert!(session.ended(id));
                    say(
                        Kind::Ended,
                        id,
                        ok(&Model::Array(std::mem::take(&mut answers))),
                    );
                }
            }
            ToWorker::Cancel => {
                assert!(session.ended(id));
                let ended = other(Outcome::Cancelled);
                say(Kind::Ended, id, ended);
            }
        }
    }
    drop(send);
    assert!(node.wait().unwrap().success(), "Node found a fault");
    sender.join().unwrap();
}
