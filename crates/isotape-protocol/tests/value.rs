//! The value codec against the shared vectors, random values and damaged bytes.

mod common;
#[path = "common/vectors.rs"]
mod vectors;

use common::{
    Model, cases, check_value, decode, decode_value, encode, encode_into, error_name, object, size,
    units,
};
use isotape_protocol::{
    DecodeError, Elements, EncodeError, EncodedValue, MAX_DEPTH, Members, Problem, Shape, Sink,
    Source, Str, write_value,
};
use vectors::{hex, list, model, vectors};

#[test]
fn vectors_read_and_write_the_same() {
    for vector in list(&vectors()["values"]) {
        let name = &vector["name"];
        let bytes = hex(vector["bytes"].as_str().unwrap());
        let value = model(&vector["value"]);
        assert_eq!(decode(&bytes).as_ref(), Ok(&value), "reading {name}");
        assert_eq!(encode(&value, u32::MAX), Ok(bytes), "writing {name}");
        assert_eq!(size(&value), vector["size"], "size of {name}");
    }
}

#[test]
fn vectors_only_read() {
    for vector in list(&vectors()["alsoRead"]) {
        let name = &vector["name"];
        let bytes = hex(vector["bytes"].as_str().unwrap());
        assert_eq!(decode(&bytes), Ok(model(&vector["value"])), "{name}");
    }
}

#[test]
fn vectors_of_wrong_bytes_have_the_same_error() {
    for vector in list(&vectors()["wrong"]) {
        let name = &vector["name"];
        let mut bytes = hex(vector["bytes"].as_str().unwrap());
        if let Some(times) = vector["repeat"].as_u64() {
            bytes = bytes.repeat(times as usize);
        }
        let error = decode(&bytes).expect_err(&format!("{name} was accepted"));
        assert_eq!(
            error_name(&error),
            vector["error"].as_str().unwrap(),
            "{name}"
        );
    }
}

#[test]
fn random_values_arrive_as_they_were() {
    let (count, mut random) = cases(20_000);
    for case in 0..count {
        let value = random.model(4);
        let bytes = encode(&value, u32::MAX).unwrap();
        assert_eq!(decode(&bytes), Ok(value), "case {case}");
    }
}

#[test]
fn damaged_bytes_give_a_value_or_an_error() {
    let (count, mut random) = cases(50_000);
    for _ in 0..count {
        let mut bytes = encode(&random.model(3), u32::MAX).unwrap();
        random.mutate(&mut bytes);
        check_value(&bytes);
    }
}

#[test]
fn two_byte_text_is_at_an_even_offset_wherever_the_value_starts() {
    for before in 0..4 {
        let mut message = vec![0xee; before];
        encode_into(&mut message, &Model::String(units("Ω")), u32::MAX).unwrap();
        let text = message.len() - 2;
        assert_eq!(&message[text..], [0xa9, 0x03]);
        assert_eq!(text % 2, 0);
    }
}

/// An `ArrayBuffer` can lie there. Shorter ones take no byte more than they did.
#[test]
fn long_bytes_are_at_a_multiple_of_8_wherever_the_value_starts() {
    for (length, is_long) in [(64 * 1024 - 1, false), (64 * 1024, true)] {
        for before in 0..8 {
            let mut message = vec![0xee; before];
            let bytes = Model::Bytes(vec![0xdd; length]);
            encode_into(&mut message, &bytes, u32::MAX).unwrap();
            // A tag, and a length of three bytes.
            let head = before + 1 + 3;
            let content = if is_long {
                head.next_multiple_of(8)
            } else {
                head
            };
            assert_eq!(message.len(), content + length, "{before} before");
            assert_eq!(
                decode_value(&EncodedValue::at(&message, before)),
                Ok(bytes),
                "{before} before"
            );
        }
    }
}

/// The place takes the content's part in the message, and moves nothing that comes after it off its even offset.
#[test]
fn long_bytes_in_the_file_are_as_those_in_the_message() {
    const LONG: usize = 64 * 1024;
    let file: Vec<u8> = (0..3 * LONG).map(|i| (i % 251) as u8).collect();
    for length in LONG..LONG + 9 {
        for before in 0..8 {
            // [bytes, "Ω"]
            let start = before + 2;
            let mut message = [vec![0xee; before], vec![10, 2, 13]].concat();
            message.extend(4096_u32.to_le_bytes());
            message.extend((length as u32).to_le_bytes());
            while message.len() % 8 != length % 8 {
                message.push(0);
            }
            let end = message.len();
            assert!((9..17).contains(&(end - start)));
            encode_into(&mut message, &Model::String(units("Ω")), u32::MAX).unwrap();
            let mut sink = common::ModelSink {
                file: file.clone(),
                ..Default::default()
            };
            let value = EncodedValue::at(&message, before).read(&mut sink);
            let bytes = Model::Bytes(file[4096..4096 + length].to_vec());
            let expected = Model::Array(vec![bytes.clone(), Model::String(units("Ω"))]);
            assert_eq!(value, Ok(expected.clone()));

            let mut whole = vec![0xee; before];
            encode_into(&mut whole, &expected, u32::MAX).unwrap();
            assert_eq!(whole[whole.len() - (message.len() - end)..], message[end..]);
        }
    }
}

fn nested(depth: usize) -> Model {
    (0..depth).fold(Model::Null, |inner, _| Model::Array(vec![inner]))
}

#[test]
fn nesting_ends_at_the_same_depth_both_ways() {
    let deepest = nested(MAX_DEPTH);
    let bytes = encode(&deepest, u32::MAX).unwrap();
    assert_eq!(decode(&bytes), Ok(deepest));

    let error = encode(&nested(MAX_DEPTH + 1), u32::MAX).unwrap_err();
    let EncodeError::Refused(refusal) = error else {
        panic!("{error:?}")
    };
    assert_eq!(refusal.problem, Problem::TooDeep);
    assert_eq!(
        refusal.path(),
        "[0]".repeat(100).chars().take(200).collect::<String>() + "…"
    );
}

#[test]
fn a_refusal_names_the_place() {
    let map = || Model::Bad(Problem::NotPlain("a Map".into()));
    let text = |value: Model| match encode(&value, u32::MAX) {
        Err(EncodeError::Refused(refusal)) => refusal.to_string(),
        other => panic!("{other:?}"),
    };

    let order = |total| object(vec![("id", Model::Null), ("total", total)]);
    assert_eq!(
        text(object(vec![(
            "orders",
            Model::Array(vec![order(Model::Null), order(map())])
        )])),
        "`orders[1].total` is a Map. Only plain values cross; convert it first."
    );
    assert_eq!(
        text(map()),
        "The value is a Map. Only plain values cross; convert it first."
    );
    assert_eq!(
        text(Model::Array(vec![Model::Null, Model::Bad(Problem::Hole)])),
        "`[1]` is a hole in an array. Put a value there, or `undefined`."
    );
    assert_eq!(
        text(object(vec![("a b", Model::Bad(Problem::Accessor))])),
        "`[\"a b\"]` is a getter or setter. Pass its value instead."
    );
    // The same texts as in the test of the service's writer.
    for (key, shown) in [
        (vec![0x78, 0xd800], r#"["x\ud800"]"#.to_owned()),
        (
            vec![0xdc00, 0xd83d, 0xde00],
            "[\"\\udc00\u{1f600}\"]".into(),
        ),
        (
            units("\"\\\n\u{1}\u{feff}"),
            "[\"\\\"\\\\\\n\\u0001\u{feff}\"]".into(),
        ),
    ] {
        assert_eq!(
            text(Model::Object(vec![(key, map())])),
            format!("`{shown}` is a Map. Only plain values cross; convert it first.")
        );
    }
    let long = "Ω".repeat(1000);
    let cut = text(object(vec![(long.as_str(), map())]));
    assert!(
        cut.starts_with(&format!("`{}…` is a Map", "Ω".repeat(200))),
        "{cut}"
    );
    // Two units a character: the cut falls between characters, and says so.
    for first in ["", "a"] {
        let long = format!("{first}{}", "\u{20000}".repeat(300));
        let cut = text(object(vec![(long.as_str(), map())]));
        let shown: String = long.chars().take(200).collect();
        assert!(cut.starts_with(&format!("`{shown}…` is a Map")), "{cut}");
    }
}

/// The limit is on the size, to the byte, and a value that fails leaves nothing behind.
#[test]
fn a_value_over_the_limit_is_not_written() {
    let (count, mut random) = cases(2_000);
    for _ in 0..count {
        let value = random.model(3);
        let size = common::size(&value);
        assert_eq!(encode(&value, size), encode(&value, u32::MAX));
        for most in [size - 1, random.below(size as usize) as u32] {
            let mut message = b"before".to_vec();
            assert_eq!(
                encode_into(&mut message, &value, most),
                Err(EncodeError::TooLarge)
            );
            assert_eq!(message, b"before");
        }
    }
}

/// V8 hashes a longer name by its length alone, and many of them, in however many messages, stop the
/// service.
#[test]
fn a_key_longer_than_16_383_characters_does_not_cross() {
    for (char, width) in [("a", 1), ("Ω", 2)] {
        let named = |length| {
            object(vec![
                ("b", Model::Null),
                (&char.repeat(length), Model::Null),
            ])
        };
        let longest = named(16_383);
        let bytes = encode(&longest, u32::MAX).unwrap();
        assert_eq!(decode(&bytes).as_ref(), Ok(&longest));
        assert_eq!(size(&longest), 160 + 129 + 40 + 128 + width * 16_383 + 40);
        // The limit is that of names, not of strings.
        let string = Model::String(units(&char.repeat(16_384)));
        assert_eq!(size(&string), 40 + width * 16_384);

        let list = object(vec![("list", Model::Array(vec![named(16_384)]))]);
        let Err(EncodeError::Refused(refusal)) = encode(&list, u32::MAX) else {
            panic!("was accepted");
        };
        assert_eq!(
            refusal.to_string(),
            "`list[0]` has a key longer than 16,383 characters. Put long text in a value."
        );
    }
}

/// Else a program makes the worker copy a value of any size, to find out that it is too large.
#[test]
fn nothing_over_the_limit_is_copied() {
    struct Untouched;
    impl Source for Untouched {
        type Value = Shape<()>;
        type Keys = ();

        fn shape(&mut self, value: &Shape<()>) -> Shape<()> {
            value.clone()
        }
        fn copy_bigint(&mut self, _: &Shape<()>, _: &mut [u64]) {
            panic!("copies a bigint");
        }
        fn copy_string(&mut self, _: &Shape<()>, _: &mut [u8]) {
            panic!("copies a string");
        }
        fn copy_bytes(&mut self, _: &Shape<()>, _: &mut [u8]) {
            panic!("copies bytes");
        }
        fn element(&mut self, _: &Shape<()>, _: u32) -> Result<Shape<()>, Problem> {
            unreachable!()
        }
        fn key(&mut self, (): &(), _: u32) -> Shape<()> {
            Shape::String {
                units: 1000,
                two_byte: false,
            }
        }
        fn property(&mut self, _: &Shape<()>, _: &Shape<()>) -> Result<Shape<()>, Problem> {
            unreachable!()
        }
    }

    let text = |two_byte| Shape::String {
        units: 1000,
        two_byte,
    };
    let bigint = Shape::BigInt {
        negative: false,
        words: 125,
    };
    let object = Shape::Object { count: 1, keys: () };
    for value in [text(false), text(true), bigint, Shape::Bytes(1000), object] {
        assert_eq!(
            write_value(&mut Vec::new(), &mut Untouched, &value, 1000),
            Err(EncodeError::TooLarge),
            "{value:?}"
        );
    }
}

/// Counts what it reads, and makes mistakes with arrays.
struct Careless {
    /// Asks again after an error. Otherwise it is content with the first element.
    retries: bool,
}

impl Sink for Careless {
    type Value = u32;
    type Error = ();

    fn undefined(&mut self) -> u32 {
        1
    }
    fn null(&mut self) -> u32 {
        1
    }
    fn bool(&mut self, _: bool) -> u32 {
        1
    }
    fn int(&mut self, _: i32) -> u32 {
        1
    }
    fn number(&mut self, _: f64) -> u32 {
        1
    }
    fn bigint(&mut self, _: bool, _: &[u64]) -> Result<u32, ()> {
        Ok(1)
    }
    fn string(&mut self, _: Str<'_>) -> Result<u32, ()> {
        Ok(1)
    }
    fn date(&mut self, _: f64) -> Result<u32, ()> {
        Ok(1)
    }
    fn bytes(&mut self, _: &[u8]) -> Result<u32, ()> {
        Ok(1)
    }
    fn shared_bytes(&mut self, _: u32) -> Result<u32, ()> {
        Err(())
    }
    fn bytes_in_file(&mut self, _: u32, _: u32) -> Result<u32, ()> {
        Err(())
    }
    fn array(&mut self, elements: &mut Elements<'_, '_>) -> Result<u32, DecodeError<()>> {
        let first = elements.next(self);
        if self.retries && first.is_err() && elements.left() == 1 {
            return Ok(elements.next(self)?.unwrap_or(0));
        }
        Ok(first?.unwrap_or(0))
    }
    fn object(&mut self, members: &mut Members<'_, '_>) -> Result<u32, DecodeError<()>> {
        Ok(members.next(self)?.map_or(0, |(_, value)| value))
    }
}

/// What follows would be read as the rest of the array.
#[test]
#[should_panic = "half an array"]
fn a_sink_cannot_stop_halfway() {
    // [[null, null]]
    _ = EncodedValue::at(&[10, 1, 10, 2, 1, 1], 0).read(&mut Careless { retries: false });
}

/// `true` would be taken for the inner array.
#[test]
#[should_panic = "went on after an error"]
fn a_sink_cannot_go_on_after_an_error() {
    // [[shared bytes 7, true]]
    _ = EncodedValue::at(&[10, 1, 10, 2, 12, 7, 3], 0).read(&mut Careless { retries: true });
}
