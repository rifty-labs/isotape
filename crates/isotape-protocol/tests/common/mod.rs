//! Values without V8: a model of JavaScript's, with the `Source` and `Sink` over it, a seeded
//! generator and a mutator. Shared by the tests and the fuzz targets.
#![allow(dead_code, reason = "each test uses a part")]

use std::collections::{HashMap, HashSet};

use isotape_protocol::{
    Answer, DecodeError, Elements, EncodeError, EncodedValue, FrameReader, Header, Members,
    Problem, Session, Shape, Sink, Source, Str, ToWorker, write_hello, write_value,
};

/// Numbers compare by their bits, so that `-0` is not `0` and NaN is NaN.
#[derive(Debug, Clone)]
pub enum Model {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    BigInt(bool, Vec<u64>),
    String(Vec<u16>),
    Date(f64),
    Bytes(Vec<u8>),
    Array(Vec<Model>),
    Object(Vec<(Vec<u16>, Model)>),
    /// Stands for whatever does not cross.
    Bad(Problem),
}

impl PartialEq for Model {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Undefined, Self::Undefined) | (Self::Null, Self::Null) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Number(a), Self::Number(b)) | (Self::Date(a), Self::Date(b)) => {
                a.to_bits() == b.to_bits()
            }
            (Self::BigInt(a, x), Self::BigInt(b, y)) => a == b && x == y,
            (Self::String(a), Self::String(b)) => a == b,
            (Self::Bytes(a), Self::Bytes(b)) => a == b,
            (Self::Array(a), Self::Array(b)) => a == b,
            (Self::Object(a), Self::Object(b)) => a == b,
            (Self::Bad(a), Self::Bad(b)) => a == b,
            _ => false,
        }
    }
}

pub fn units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

pub fn object(entries: Vec<(&str, Model)>) -> Model {
    Model::Object(entries.into_iter().map(|(k, v)| (units(k), v)).collect())
}

/// A value or a key: both are values in V8.
#[derive(Clone, Copy)]
pub enum Handle<'a> {
    Value(&'a Model),
    Text(&'a [u16]),
}

impl<'a> Handle<'a> {
    fn text(self) -> &'a [u16] {
        match self {
            Self::Text(text) => text,
            Self::Value(Model::String(text)) => text,
            Self::Value(_) => unreachable!("the shape was a string"),
        }
    }
}

/// Reads models.
#[derive(Default)]
pub struct ModelSource<'a>(std::marker::PhantomData<&'a Model>);

impl<'a> Source for ModelSource<'a> {
    type Value = Handle<'a>;
    type Keys = &'a [(Vec<u16>, Model)];

    fn shape(&mut self, value: &Handle<'a>) -> Shape<Self::Keys> {
        let text = |text: &[u16]| Shape::String {
            units: text.len(),
            two_byte: text.iter().any(|&unit| unit > 0xff),
        };
        match *value {
            Handle::Text(key) => text(key),
            Handle::Value(model) => match model {
                Model::Undefined => Shape::Undefined,
                Model::Null => Shape::Null,
                Model::Bool(value) => Shape::Bool(*value),
                // V8 knows some whole numbers as such; the bytes are the same. Here the even ones.
                Model::Number(value) => match *value as i32 {
                    int if int % 2 == 0 && f64::from(int).to_bits() == value.to_bits() => {
                        Shape::Int(int)
                    }
                    _ => Shape::Number(*value),
                },
                Model::BigInt(negative, words) => Shape::BigInt {
                    negative: *negative,
                    words: words.len(),
                },
                Model::String(value) => text(value),
                Model::Date(time) => Shape::Date(*time),
                Model::Bytes(bytes) => Shape::Bytes(bytes.len()),
                Model::Array(elements) => Shape::Array {
                    length: elements.len() as u32,
                },
                Model::Object(entries) => Shape::Object {
                    count: entries.len() as u32,
                    keys: entries,
                },
                Model::Bad(problem) => Shape::Refused(problem.clone()),
            },
        }
    }

    fn copy_bigint(&mut self, value: &Handle<'a>, into: &mut [u64]) {
        let Handle::Value(Model::BigInt(_, words)) = value else {
            unreachable!("the shape was a bigint")
        };
        into.copy_from_slice(words);
    }

    fn copy_string(&mut self, value: &Handle<'a>, into: &mut [u8]) {
        let text = value.text();
        if into.len() == text.len() {
            for (byte, &unit) in into.iter_mut().zip(text) {
                *byte = unit as u8;
            }
        } else {
            for (pair, unit) in into.as_chunks_mut::<2>().0.iter_mut().zip(text) {
                *pair = unit.to_le_bytes();
            }
        }
    }

    fn copy_bytes(&mut self, value: &Handle<'a>, into: &mut [u8]) {
        let Handle::Value(Model::Bytes(bytes)) = value else {
            unreachable!("the shape was bytes")
        };
        into.copy_from_slice(bytes);
    }

    fn element(&mut self, array: &Handle<'a>, index: u32) -> Result<Handle<'a>, Problem> {
        let Handle::Value(Model::Array(elements)) = array else {
            unreachable!("the shape was an array")
        };
        match &elements[index as usize] {
            Model::Bad(Problem::Hole) => Err(Problem::Hole),
            element => Ok(Handle::Value(element)),
        }
    }

    fn key(&mut self, keys: &Self::Keys, index: u32) -> Handle<'a> {
        Handle::Text(&keys[index as usize].0)
    }

    fn property(&mut self, object: &Handle<'a>, key: &Handle<'a>) -> Result<Handle<'a>, Problem> {
        let Handle::Value(Model::Object(entries)) = object else {
            unreachable!("the shape was an object")
        };
        let key = key.text();
        match entries.iter().find(|(name, _)| name == key) {
            Some((_, Model::Bad(problem @ (Problem::Accessor | Problem::NotEnumerable)))) => {
                Err(problem.clone())
            }
            Some((_, value)) => Ok(Handle::Value(value)),
            None => unreachable!("the key came from this object"),
        }
    }
}

pub fn encode(model: &Model, most: u32) -> Result<Vec<u8>, EncodeError> {
    let mut message = Vec::new();
    let size = encode_into(&mut message, model, most)?;
    assert!(message.len() <= size as usize, "larger than its charge");
    Ok(message)
}

/// The size `valueBytes` counts.
pub fn size(model: &Model) -> u32 {
    encode_into(&mut Vec::new(), model, u32::MAX).expect("crosses")
}

/// The handle a [`ModelSource`] starts from.
pub fn source(model: &Model) -> Handle<'_> {
    Handle::Value(model)
}

pub fn encode_into(message: &mut Vec<u8>, model: &Model, most: u32) -> Result<u32, EncodeError> {
    write_value(message, &mut ModelSource::default(), &source(model), most)
}

/// Builds models, and checks the promise that all counts together are backed by bytes.
#[derive(Default)]
pub struct ModelSink {
    pub promised: usize,
    pub shared: HashMap<u32, Vec<u8>>,
    /// What stands in the file. Without one no place is right.
    pub file: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SharedBytesRefused(pub u32);

pub fn text(value: Str<'_>) -> Vec<u16> {
    match value {
        Str::OneByte(bytes) => bytes.iter().map(|&byte| byte.into()).collect(),
        Str::TwoByte(bytes) => bytes
            .as_chunks()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect(),
    }
}

/// JavaScript lists array indexes first, in their order.
fn ordered(mut object: Vec<(Vec<u16>, Model)>) -> Model {
    object.sort_by_key(|(key, _)| array_index(key).map_or(u64::MAX, u64::from));
    Model::Object(object)
}

/// The number, if `key` is an array index as JavaScript writes it.
fn array_index(key: &[u16]) -> Option<u32> {
    let text = String::from_utf16(key).ok()?;
    let index: u32 = text.parse().ok()?;
    (index != u32::MAX && index.to_string() == text).then_some(index)
}

impl Sink for ModelSink {
    type Value = Model;
    type Error = SharedBytesRefused;

    fn undefined(&mut self) -> Model {
        Model::Undefined
    }
    fn null(&mut self) -> Model {
        Model::Null
    }
    fn bool(&mut self, value: bool) -> Model {
        Model::Bool(value)
    }
    fn int(&mut self, value: i32) -> Model {
        Model::Number(value.into())
    }
    fn number(&mut self, value: f64) -> Model {
        Model::Number(value)
    }
    fn bigint(&mut self, negative: bool, words: &[u64]) -> Result<Model, SharedBytesRefused> {
        Ok(Model::BigInt(negative, words.to_vec()))
    }
    fn string(&mut self, value: Str<'_>) -> Result<Model, SharedBytesRefused> {
        Ok(Model::String(text(value)))
    }
    fn date(&mut self, time: f64) -> Result<Model, SharedBytesRefused> {
        Ok(Model::Date(time))
    }
    fn bytes(&mut self, value: &[u8]) -> Result<Model, SharedBytesRefused> {
        Ok(Model::Bytes(value.to_vec()))
    }
    fn shared_bytes(&mut self, id: u32) -> Result<Model, SharedBytesRefused> {
        let bytes = self.shared.get(&id).ok_or(SharedBytesRefused(id))?;
        Ok(Model::Bytes(bytes.clone()))
    }
    fn bytes_in_file(&mut self, at: u32, length: u32) -> Result<Model, SharedBytesRefused> {
        let rest = self.file.get(at as usize..);
        let bytes = rest.and_then(|rest| rest.get(..length as usize));
        Ok(Model::Bytes(bytes.ok_or(SharedBytesRefused(at))?.to_vec()))
    }

    fn array(
        &mut self,
        elements: &mut Elements<'_, '_>,
    ) -> Result<Model, DecodeError<SharedBytesRefused>> {
        self.promised += elements.left() as usize;
        let mut array = Vec::with_capacity(elements.left() as usize);
        while let Some(value) = elements.next(self)? {
            array.push(value);
        }
        Ok(Model::Array(array))
    }
    fn object(
        &mut self,
        members: &mut Members<'_, '_>,
    ) -> Result<Model, DecodeError<SharedBytesRefused>> {
        self.promised += 2 * members.left() as usize;
        let mut object: Vec<(Vec<u16>, Model)> = Vec::with_capacity(members.left() as usize);
        while let Some((key, value)) = members.next(self)? {
            let key = text(key);
            match object.iter_mut().find(|(name, _)| *name == key) {
                Some((_, old)) => *old = value,
                None => object.push((key, value)),
            }
        }
        Ok(ordered(object))
    }
}

pub fn decode(bytes: &[u8]) -> Result<Model, DecodeError<SharedBytesRefused>> {
    let mut sink = ModelSink::default();
    let result = EncodedValue::at(bytes, 0).read(&mut sink);
    assert!(sink.promised <= bytes.len(), "counts not backed by bytes");
    result
}

/// The value inside a message.
pub fn decode_value(value: &EncodedValue<'_>) -> Result<Model, DecodeError<SharedBytesRefused>> {
    value.read(&mut ModelSink::default())
}

/// The name both languages use for what is wrong with `bytes`.
pub fn error_name(error: &DecodeError<SharedBytesRefused>) -> &'static str {
    match error {
        DecodeError::Violation(violation) => violation.name(),
        DecodeError::Sink(SharedBytesRefused(_)) => "bad-shared-bytes",
    }
}

/// What a fuzz target and the mutation test ask of any bytes.
pub fn check_value(bytes: &[u8]) {
    if let Ok(model) = decode(bytes) {
        let again = encode(&model, u32::MAX).expect("what was read can be written");
        assert_eq!(decode(&again).as_ref(), Ok(&model));
    }
}

/// A session in which the worker has the texts 1, 5 and 200, the environment 9 and the run 1, which
/// waits for the calls 5 and 200.
pub fn opened() -> Session {
    opened_with(true)
}

/// Where a message of this kind can come next.
pub fn before(kind: u16) -> Session {
    match kind {
        1 => Session::new(),
        // Only before the first run.
        10 => opened_with(false),
        _ => opened(),
    }
}

fn opened_with(has_run: bool) -> Session {
    let mut session = Session::new();
    // The last is the input, `undefined`, at a multiple of 8.
    let start = [1, 0, 1, 8, 0, 1, 1, 0, 0x80, 8, 1, 1, 0, 0, 0, 0, 0];
    let text = [2, b'x'];
    let messages: [(u16, u32, &[u8]); 6] = [
        (1, 0, &write_hello()),
        (6, 1, &text),
        (6, 5, &text),
        (6, 200, &text),
        (8, 9, b"state"),
        (2, 1, &start),
    ];
    for (kind, id, body) in messages {
        if kind == 2 && !has_run {
            continue;
        }
        let header = Header {
            kind,
            id,
            length: 0,
            offset: 0,
            total: 0,
        };
        assert!(session.receive(&header, body).unwrap().is_some());
    }
    assert_eq!(session.called(1, 5) && session.called(1, 200), has_run);
    session
}

/// The same for any bytes as the body of any message to the worker. Whether they are one.
pub fn check_message(kind: u16, body: &[u8]) -> bool {
    let header = Header {
        kind,
        // The run that is there, an object that is there, or an id not in use.
        id: match kind {
            3 | 4 | 9 => 1,
            10 => 9,
            _ => 2,
        },
        length: 0,
        offset: 0,
        total: 0,
    };
    let mut session = before(kind);
    let received = session.receive(&header, body);
    match &received {
        Ok(Some(ToWorker::Start(start))) => {
            assert!(2 * start.modules.len() + start.host.len() <= body.len());
            let _ = decode_value(&start.input);
        }
        Ok(Some(ToWorker::Answer {
            answer: Answer::Value(value),
            ..
        })) => {
            let _ = decode_value(value);
        }
        _ => {}
    }
    received.is_ok()
}

/// The same for any bytes that come out of a pipe.
pub fn check_frames(bytes: &[u8]) {
    let mut reader = FrameReader::new(bytes);
    let mut collected = 0;
    while let Ok(Some(header)) = reader.next_frame() {
        match reader.body(header, 1 << 20) {
            Ok(Some(body)) => {
                assert_eq!(body.len(), header.total as usize);
                collected += body.len();
            }
            Ok(None) => assert!(!header.is_last()),
            Err(_) => break,
        }
    }
    assert!(collected <= bytes.len());
}

/// The same for any bytes that a service sends after its greeting: frames, messages and what the
/// worker keeps of them, one after the other as `isotape-worker` reads them. Runs call twice at
/// once, and every third ends at once. How many messages were taken, and how many of them were
/// answers to a call.
pub fn check_session(bytes: &[u8]) -> (usize, usize) {
    let mut wire = Vec::new();
    for frame in isotape_protocol::frames(1, 0, &write_hello()) {
        frame.write_to(&mut wire).unwrap();
    }
    wire.extend(bytes);
    let mut reader = FrameReader::new(&wire[..]);
    let mut session = Session::new();
    let mut texts = HashSet::new();
    let mut runs = HashSet::new();
    let (mut taken, mut answers) = (0, 0);
    while let Ok(Some(header)) = reader.next_frame() {
        if session.check(&header).is_err() {
            break;
        }
        let body = match reader.body(header, 1 << 20) {
            Ok(Some(body)) => body,
            Ok(None) => continue,
            Err(_) => break,
        };
        let id = header.id;
        match session.receive(&header, &body) {
            Err(_) => break,
            Ok(None) => assert!(!runs.contains(&id), "a run that is going hears everything"),
            Ok(Some(ToWorker::Text(_))) => assert!(texts.insert(id)),
            Ok(Some(ToWorker::Release)) => {
                texts.remove(&id);
            }
            Ok(Some(ToWorker::Start(start))) => {
                // The worker takes them without another look.
                assert!(texts.contains(&start.code));
                assert!(start.modules.iter().all(|(_, text)| texts.contains(text)));
                // The calls that the answers of the vectors name.
                assert!(session.called(id, 5) && session.called(id, 200));
                assert!(runs.insert(id));
            }
            Ok(Some(ToWorker::Prepare(_))) => assert!(runs.insert(id)),
            Ok(Some(ToWorker::Answer { .. })) => {
                assert!(runs.contains(&id));
                answers += 1;
            }
            Ok(Some(_)) => {}
        }
        if id % 3 == 0 && runs.remove(&id) {
            assert!(session.ended(id));
        }
        taken += 1;
    }
    (taken, answers)
}

/// SplitMix64: the same numbers for the same seed, on every machine.
pub struct Random(pub u64);

impl Random {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, end: usize) -> usize {
        (self.next() % end as u64) as usize
    }

    pub fn pick<T: Clone>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())].clone()
    }

    pub fn bytes(&mut self, most: usize) -> Vec<u8> {
        let length = self.below(most + 1);
        (0..length).map(|_| self.next() as u8).collect()
    }

    fn text(&mut self) -> Vec<u16> {
        let length = self.pick(&[0, 1, 2, 5, 23, 24, 63, 64, 200]);
        let highest = self.pick(&[0x7f, 0xff, 0x100, 0xffff]);
        (0..length)
            .map(|_| self.below(highest + 1) as u16)
            .collect()
    }

    fn key(&mut self) -> Vec<u16> {
        match self.below(4) {
            0 => units(self.pick(&[
                "__proto__",
                "constructor",
                "toString",
                "0",
                "7",
                "01",
                "",
                "a",
            ])),
            1 => self.text(),
            _ => vec![b'a' as u16 + self.below(26) as u16; 1 + self.below(3)],
        }
    }

    /// Any value that crosses, in the form it has on arrival.
    pub fn model(&mut self, depth: usize) -> Model {
        let kinds = if depth == 0 { 9 } else { 12 };
        match self.below(kinds) {
            0 => Model::Undefined,
            1 => Model::Null,
            2 => Model::Bool(self.below(2) == 0),
            3 => Model::Number(self.pick(&[
                0.0,
                -0.0,
                f64::NAN,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::MIN_POSITIVE,
                -1.0,
                0.1,
                2147483647.0,
                2147483648.0,
                -2147483648.0,
                -2147483649.0,
                9007199254740993.0,
            ])),
            4 => {
                let number = f64::from_bits(self.next());
                Model::Number(if number.is_nan() { f64::NAN } else { number })
            }
            5 => {
                let words = self.below(4);
                let words: Vec<u64> = (0..words).map(|_| self.next() | 1).collect();
                Model::BigInt(!words.is_empty() && self.below(2) == 0, words)
            }
            6 => Model::String(self.text()),
            7 => Model::Date(self.pick(&[0.0, f64::NAN, 8.64e15, -8.64e15, 1.7e12])),
            8 => Model::Bytes(self.bytes(100)),
            9 => Model::Array((0..self.below(6)).map(|_| self.model(depth - 1)).collect()),
            _ => {
                let mut entries: Vec<(Vec<u16>, Model)> = Vec::new();
                for _ in 0..self.below(6) {
                    let key = self.key();
                    if entries.iter().all(|(name, _)| *name != key) {
                        entries.push((key, self.model(depth - 1)));
                    }
                }
                ordered(entries)
            }
        }
    }

    /// Damages valid bytes in one to four places.
    pub fn mutate(&mut self, bytes: &mut Vec<u8>) {
        for _ in 0..=self.below(4) {
            let at = self.below(bytes.len() + 1);
            match self.below(6) {
                0 => bytes.truncate(at),
                1 => bytes.insert(at, self.below(15) as u8),
                2 => {
                    let run = self.pick(&[
                        &[0xff, 0xff, 0xff, 0xff, 0x0f][..],
                        &[0xff, 0xff, 0xff, 0xff, 0x10],
                        &[0x80, 0x00],
                        &[10, 0xff, 0x7f],
                        &[11, 0xff, 0x7f],
                    ]);
                    bytes.splice(at..at, run.iter().copied());
                }
                3 if at < bytes.len() => {
                    bytes.remove(at);
                }
                4 if at < bytes.len() => bytes[at] ^= 1 << self.below(8),
                _ if at < bytes.len() => bytes[at] = self.next() as u8,
                _ => {}
            }
        }
    }
}

/// How many cases a randomized test does and from which seed: a fixed number, unless the long run
/// of docs/protocol.md asks for so many times more.
pub fn cases(fixed: u64) -> (u64, Random) {
    let read = |name| {
        std::env::var(name)
            .ok()
            .map(|text| text.parse().expect("a number"))
    };
    let times = read("ISOTAPE_TIMES").unwrap_or(1);
    let seed = read("ISOTAPE_SEED").unwrap_or(1);
    (fixed * times, Random(seed))
}
