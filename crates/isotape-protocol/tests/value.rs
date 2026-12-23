//! The value codec against the shared vectors, random values and damaged bytes.

mod common;

use common::{
    Model, cases, check_value, decode, encode, encode_into, error_name, object, size, units,
};
use isotape_protocol::{EncodeError, MAX_DEPTH, Problem, Shape, Source, write_value};
use serde_json::Value as Json;

fn vectors() -> Json {
    serde_json::from_str(include_str!("../vectors.json")).unwrap()
}

fn hex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text
        .bytes()
        .filter(|byte| *byte != b' ')
        .map(|byte| char::from(byte).to_digit(16).unwrap() as u8)
        .collect();
    let (pairs, rest) = digits.as_chunks::<2>();
    assert!(rest.is_empty(), "an odd number of digits: {text}");
    pairs.iter().map(|[high, low]| high << 4 | low).collect()
}

fn model(json: &Json) -> Model {
    let (kind, content) = match json {
        Json::String(kind) => (kind, &Json::Null),
        Json::Object(entries) => entries.iter().next().unwrap(),
        _ => panic!("not a value of the vectors: {json}"),
    };
    let float = |json: &Json| match json.as_str() {
        Some(bits) => f64::from_bits(u64::from_str_radix(bits, 16).unwrap()),
        None => json.as_f64().unwrap(),
    };
    let text = |json: &Json| match json.as_str() {
        Some(text) => units(text),
        None => list(json)
            .iter()
            .map(|unit| unit.as_u64().unwrap() as u16)
            .collect(),
    };
    match kind.as_str() {
        "undefined" => Model::Undefined,
        "null" => Model::Null,
        "bool" => Model::Bool(content.as_bool().unwrap()),
        "number" => Model::Number(float(content)),
        "bigint" => {
            let digits = content.as_str().unwrap();
            let (negative, digits) = match digits.strip_prefix('-') {
                Some(digits) => (true, digits),
                None => (false, digits),
            };
            let words = digits
                .as_bytes()
                .rchunks(16)
                .map(|word| u64::from_str_radix(str::from_utf8(word).unwrap(), 16).unwrap())
                .collect::<Vec<_>>();
            Model::BigInt(negative, if words == [0] { vec![] } else { words })
        }
        "string" => Model::String(text(content)),
        "date" => Model::Date(float(content)),
        "bytes" => Model::Bytes(hex(content.as_str().unwrap())),
        "array" => Model::Array(list(content).iter().map(model).collect()),
        "object" => Model::Object(
            list(content)
                .iter()
                .map(|entry| (text(&entry[0]), model(&entry[1])))
                .collect(),
        ),
        _ => panic!("unknown kind {kind}"),
    }
}

fn list(json: &Json) -> &[Json] {
    json.as_array().unwrap()
}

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
    let long = "Ω".repeat(1000);
    let cut = text(object(vec![(long.as_str(), map())]));
    assert!(
        cut.starts_with(&format!("`{}…` is a Map", "Ω".repeat(200))),
        "{cut}"
    );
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
