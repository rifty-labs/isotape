//! The file both languages check, and its notation.

use serde_json::Value as Json;

use crate::common::{Model, units};

pub fn vectors() -> Json {
    serde_json::from_str(include_str!("../../vectors.json")).unwrap()
}

pub fn hex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text
        .bytes()
        .filter(|byte| *byte != b' ')
        .map(|byte| char::from(byte).to_digit(16).unwrap() as u8)
        .collect();
    let (pairs, rest) = digits.as_chunks::<2>();
    assert!(rest.is_empty(), "an odd number of digits: {text}");
    pairs.iter().map(|[high, low]| high << 4 | low).collect()
}

pub fn model(json: &Json) -> Model {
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

pub fn list(json: &Json) -> &[Json] {
    json.as_array().unwrap()
}
