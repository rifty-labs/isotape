//! Rust and TypeScript read the same bytes and must agree: on the value and its size, or on what is wrong.
//! Over real pipes, with the frames of this crate, cut at arbitrary points. Needs `node`.

mod common;

use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
    thread,
};

use common::{Model, Random, cases, decode, encode, error_name, size, units};
use isotape_protocol::{FrameReader, frames};

const PEER: &str = "../../packages/isotape/test/protocol/differential-peer.ts";

fn case(random: &mut Random, index: u64) -> Vec<u8> {
    let value = match index % 500 {
        // Longer than a frame, now and then.
        0 => Model::Array(vec![
            Model::String(units(random.pick(&["é", "Ω"])).repeat(70_000)),
            random.model(3),
        ]),
        // Long enough to be padded, at any offset: one stays as it is, the other is damaged below.
        248 | 250 => {
            let length = 64 * 1024 + random.below(9);
            Model::Array(vec![
                random.model(3),
                Model::Bytes(vec![random.below(256) as u8; length]),
                random.model(3),
            ])
        }
        _ => random.model(4),
    };
    let mut bytes = encode(&value, u32::MAX).unwrap();
    match index % 4 {
        0 => {}
        1 => bytes = random.bytes(40).iter().map(|byte| byte % 15).collect(),
        _ => random.mutate(&mut bytes),
    }
    bytes
}

#[test]
fn both_languages_read_the_same() {
    let (count, mut random) = cases(20_000);
    let mut node = Command::new("node")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join(PEER))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("this test needs Node 24 as `node`");
    let mut to_node = node.stdin.take().unwrap();
    let mut from_node = FrameReader::new(node.stdout.take().unwrap());

    let seed = random.0;
    let sender = thread::spawn(move || {
        let mut random = Random(seed);
        let mut cuts = Random(!seed);
        let mut waiting = Vec::new();
        for index in 0..count {
            for frame in frames(1, index as u32, &case(&mut random, index)) {
                frame.write_to(&mut waiting).unwrap();
            }
            if waiting.len() < 100_000 && index + 1 < count {
                continue;
            }
            let mut rest = waiting.as_slice();
            while !rest.is_empty() {
                let most = cuts.pick(&[20, 5_000, 90_000]);
                let (piece, after) = rest.split_at(rest.len().min(1 + cuts.below(most)));
                if to_node.write_all(piece).is_err() {
                    return; // Node has ended; the reader says so.
                }
                rest = after;
            }
            waiting.clear();
        }
    });

    let (mut values, mut errors) = (0, 0);
    for index in 0..count {
        let bytes = case(&mut random, index);
        let answer = loop {
            let header = from_node.next_frame().unwrap().expect("Node ended early");
            assert_eq!(header.id, index as u32);
            if let Some(body) = from_node.body(header, u32::MAX).unwrap() {
                break (header.kind, body);
            }
        };
        let expected = match decode(&bytes) {
            Ok(value) => {
                values += 1;
                let mut answer = f64::from(size(&value)).to_le_bytes().to_vec();
                answer.extend(encode(&value, u32::MAX).unwrap());
                (1, answer)
            }
            Err(error) => {
                errors += 1;
                (2, error_name(&error).as_bytes().to_vec())
            }
        };
        assert!(
            answer == expected,
            "case {index}, bytes {bytes:02x?}\n  Node: {answer:02x?}\n  Rust: {expected:02x?}"
        );
    }
    sender.join().unwrap();
    assert!(node.wait().unwrap().success());
    println!("{values} values and {errors} errors agreed");
    assert!(values > count / 4 && errors > count / 4, "one-sided cases");
}
