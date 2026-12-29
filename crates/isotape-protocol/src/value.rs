use std::{borrow::Cow, fmt};

use crate::{
    Str, Violation,
    wire::{ALIGNED_FROM, ALIGNMENT, Reader, name_charge, put_padding, put_varint},
};

/// Arrays and objects one inside the other, at most.
pub const MAX_DEPTH: usize = 100;
/// V8's own limit for a bigint: 2^30 bits.
const MAX_BIGINT_WORDS: usize = 1 << 24;
const MAX_DATE: f64 = 8.64e15;

mod tag {
    pub const UNDEFINED: u8 = 0;
    pub const NULL: u8 = 1;
    pub const FALSE: u8 = 2;
    pub const TRUE: u8 = 3;
    pub const INT: u8 = 4;
    pub const F64: u8 = 5;
    pub const BIGINT: u8 = 6;
    pub const STRING: u8 = 7;
    pub const DATE: u8 = 8;
    pub const BYTES: u8 = 9;
    pub const ARRAY: u8 = 10;
    pub const OBJECT: u8 = 11;
    pub const SHARED_BYTES: u8 = 12;
    pub const BYTES_IN_FILE: u8 = 13;
    pub const LONG_INSIDE: u8 = 14;
}

/// What a value takes in the service's memory, roughly and never much less: the unit of
/// `valueBytes`. Text and bytes count as they are on top of these. Each is at least what the kind
/// takes in the message, so that a message is never longer than its value is large.
mod charge {
    pub const OTHER: u32 = 40;
    pub const OBJECT: u32 = 160;
    pub const BYTES: u32 = 256;
}

/// What a value of a [`Source`] is, and how much room its content needs.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs, reason = "the names say it")]
pub enum Shape<Keys> {
    Undefined,
    Null,
    Bool(bool),
    /// A number V8 holds as a small integer. Any other goes as `Number`, integers included.
    Int(i32),
    Number(f64),
    BigInt {
        negative: bool,
        words: usize,
    },
    String {
        units: usize,
        two_byte: bool,
    },
    Date(f64),
    Bytes(usize),
    Array {
        length: u32,
    },
    /// `keys` must be all own keys, also those that make the object unfit to cross.
    Object {
        count: u32,
        keys: Keys,
    },
    /// Does not cross.
    Refused(Problem),
}

/// Where values are read from when a message is written: V8's heap, in the worker.
///
/// The codec walks the value, checks depth and size before it asks for content, and keeps track
/// of the place for a refusal. The source runs no getter and no proxy of the program, and has no
/// string or bigint beyond V8's own limits, which the reader has too.
pub trait Source {
    /// A handle, such as `v8::Local<v8::Value>`.
    type Value;
    /// The keys of one object, such as `v8::Local<v8::Array>`.
    type Keys;

    /// What `value` is.
    fn shape(&mut self, value: &Self::Value) -> Shape<Self::Keys>;
    /// Fills `into` with the magnitude, lowest word first.
    fn copy_bigint(&mut self, value: &Self::Value, into: &mut [u64]);
    /// Fills `into`: Latin-1, or UTF-16 little-endian if the shape said `two_byte`. The latter
    /// starts at an even offset of the message.
    fn copy_string(&mut self, value: &Self::Value, into: &mut [u8]);
    /// Fills `into` with the content of a `Uint8Array`.
    fn copy_bytes(&mut self, value: &Self::Value, into: &mut [u8]);
    /// The element at `index`, below the length the shape gave.
    fn element(&mut self, array: &Self::Value, index: u32) -> Result<Self::Value, Problem>;
    /// The key at `index`, below the count the shape gave. Its shape must be a string.
    fn key(&mut self, keys: &Self::Keys, index: u32) -> Self::Value;
    /// The value under `key`.
    fn property(&mut self, object: &Self::Value, key: &Self::Value)
    -> Result<Self::Value, Problem>;

    /// The key at `index`, if the source has it ready: its units, all of them Latin-1, and how it stands in a message, made
    /// with [`put_text_head`]. Then nobody asks for [`Self::key`] and [`Self::property`], but for
    /// [`Self::known_property`].
    fn known_key<'k>(&self, _keys: &'k Self::Keys, _index: u32) -> Option<(usize, &'k [u8])> {
        None
    }
    /// The value under the key at `index` that [`Self::known_key`] gave.
    fn known_property(
        &mut self,
        _object: &Self::Value,
        _keys: &Self::Keys,
        _index: u32,
    ) -> Result<Self::Value, Problem> {
        unreachable!("only a source that knows keys is asked")
    }

    /// Makes room for `bytes` more in a message that has become large. For a source that has to
    /// know where such memory goes.
    fn make_room(&mut self, message: &mut Vec<u8>, bytes: usize) {
        message.reserve_exact(bytes);
    }
}

/// Why a value does not cross. Reads on after the place: "`orders[3]` is a Map. …".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// Holds what it is instead: `a Map`, `a function`, `an instance of Order`.
    NotPlain(Cow<'static, str>),
    /// An array element that is not there.
    Hole,
    /// A getter or setter.
    Accessor,
    /// The property is not enumerable.
    NotEnumerable,
    /// The object has a symbol as a key.
    SymbolKey,
    /// The object has a key that V8 would not hash by its text.
    LongKey,
    /// Deeper than [`MAX_DEPTH`], which a cycle always is.
    TooDeep,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotPlain(what) => {
                return write!(f, "is {what}. Only plain values cross; convert it first.");
            }
            Self::Hole => "is a hole in an array. Put a value there, or `undefined`.",
            Self::Accessor => "is a getter or setter. Pass its value instead.",
            Self::NotEnumerable => "is not enumerable. Only ordinary properties cross.",
            Self::SymbolKey => "has a symbol as a key. Only string keys cross.",
            Self::LongKey => "has a key longer than 16,383 characters. Put long text in a value.",
            Self::TooDeep => "is nested deeper than 100, or contains itself.",
        })
    }
}

/// One step from an array or object to something in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// `[3]`
    Index(u32),
    /// `.total`, in UTF-16: a key may hold half of a surrogate pair, which a `String` cannot.
    Key(Vec<u16>),
}

/// A value that does not cross, and where it is. As text:
/// `` `orders[3].total` is a Map. Only plain values cross; convert it first. ``
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// From the innermost step to the outermost.
    steps: Vec<Step>,
    /// What is wrong there.
    pub problem: Problem,
}

/// A place is cut after this many characters: the program chooses its names.
const MAX_PATH: usize = 200;

impl Refusal {
    /// `orders[3].total`, or empty for the value itself.
    pub fn path(&self) -> String {
        let mut path = String::new();
        for step in self.steps.iter().rev() {
            match step {
                Step::Index(index) => path += &format!("[{index}]"),
                Step::Key(key) => match String::from_utf16(key) {
                    Ok(name) if is_name(&name) => {
                        if !path.is_empty() {
                            path.push('.');
                        }
                        path += &name;
                    }
                    _ => {
                        path.push('[');
                        push_quoted(&mut path, key);
                        path.push(']');
                    }
                },
            }
        }
        if let Some((end, _)) = path.char_indices().nth(MAX_PATH) {
            path.truncate(end);
            path.push('…');
        }
        path
    }
}

/// Appends `key` as `JSON.stringify` writes it, which the service's writer shows its keys with.
fn push_quoted(path: &mut String, key: &[u16]) {
    path.push('"');
    for unit in char::decode_utf16(key.iter().copied()) {
        match unit {
            Ok('"') => *path += "\\\"",
            Ok('\\') => *path += "\\\\",
            Ok('\u{8}') => *path += "\\b",
            Ok('\t') => *path += "\\t",
            Ok('\n') => *path += "\\n",
            Ok('\u{c}') => *path += "\\f",
            Ok('\r') => *path += "\\r",
            Ok(char @ ..'\u{20}') => *path += &format!("\\u{:04x}", u32::from(char)),
            Ok(char) => path.push(char),
            Err(half) => *path += &format!("\\u{:04x}", half.unpaired_surrogate()),
        }
    }
    path.push('"');
}

fn is_name(key: &str) -> bool {
    let mut chars = key.chars();
    chars
        .next()
        .is_some_and(|char| char.is_alphabetic() || char == '$' || char == '_')
        && chars.all(|char| char.is_alphanumeric() || char == '$' || char == '_')
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = self.path();
        if path.is_empty() {
            write!(f, "The value {}", self.problem)
        } else {
            write!(f, "`{path}` {}", self.problem)
        }
    }
}

/// Why a value was not written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodeError {
    /// It holds something that does not cross.
    Refused(Refusal),
    /// It takes more memory than allowed. Found before what would pass the limit is copied.
    TooLarge,
}

impl From<Problem> for EncodeError {
    fn from(problem: Problem) -> Self {
        Self::Refused(Refusal {
            steps: Vec::new(),
            problem,
        })
    }
}

impl EncodeError {
    fn inside(mut self, step: impl FnOnce() -> Step) -> Self {
        if let Self::Refused(refusal) = &mut self {
            refusal.steps.push(step());
        }
        self
    }
}

/// Appends `value` and returns its size: what it takes in the service, by the charges of
/// docs/protocol.md. Never more than `most`, and never less than the bytes appended. `message` is
/// the body from its beginning. On an error it is as before.
pub fn write_value<S: Source>(
    message: &mut Vec<u8>,
    source: &mut S,
    value: &S::Value,
    most: u32,
) -> Result<u32, EncodeError> {
    write(message, source, value, most, false)
}

/// Like [`write_value`], for the service. In front of a value that may hold a long `Uint8Array` stands where the
/// longest one is, so that the service can put its bytes where they stay while they arrive.
pub(crate) fn write_value_for_service<S: Source>(
    message: &mut Vec<u8>,
    source: &mut S,
    value: &S::Value,
    most: u32,
) -> Result<u32, EncodeError> {
    write(message, source, value, most, true)
}

fn write<S: Source>(
    message: &mut Vec<u8>,
    source: &mut S,
    value: &S::Value,
    most: u32,
    says_longest: bool,
) -> Result<u32, EncodeError> {
    let start = message.len();
    let mut encoder = Encoder {
        room: most,
        message,
        source,
        says_longest,
        longest: None,
    };
    match encoder.value(value, 0) {
        Ok(()) => Ok(most - encoder.room),
        Err(error) => {
            message.truncate(start);
            Err(error)
        }
    }
}

struct Encoder<'a, S> {
    message: &'a mut Vec<u8>,
    source: &'a mut S,
    /// What the rest of the value may take.
    room: u32,
    /// Whether the value begins with where its longest `Uint8Array` is.
    says_longest: bool,
    longest: Option<Longest>,
}

/// The longest `Uint8Array` of [`ALIGNED_FROM`] bytes or more so far.
struct Longest {
    /// Where the message says it.
    said_at: usize,
    length: usize,
}

impl<S: Source> Encoder<'_, S> {
    fn value(&mut self, value: &S::Value, depth: usize) -> Result<(), EncodeError> {
        match self.source.shape(value) {
            Shape::Undefined => self.plain(tag::UNDEFINED),
            Shape::Null => self.plain(tag::NULL),
            Shape::Bool(false) => self.plain(tag::FALSE),
            Shape::Bool(true) => self.plain(tag::TRUE),
            Shape::Int(int) => self.int(int),
            Shape::Number(number) => {
                let int = number as i32;
                if f64::from(int).to_bits() == number.to_bits() {
                    return self.int(int);
                }
                self.plain(tag::F64)?;
                self.message.extend(number.to_le_bytes());
                Ok(())
            }
            Shape::Date(time) => {
                self.charge(charge::OBJECT, 0)?;
                self.message.push(tag::DATE);
                self.message.extend(time.to_le_bytes());
                Ok(())
            }
            Shape::BigInt { negative, words } => {
                self.charge(charge::OTHER, words * 8)?;
                self.head(tag::BIGINT, words as u32 * 2 + u32::from(negative));
                let mut magnitude = vec![0; words];
                self.source.copy_bigint(value, &mut magnitude);
                self.message
                    .extend(magnitude.into_iter().flat_map(u64::to_le_bytes));
                Ok(())
            }
            Shape::String { units, two_byte } => {
                self.charge_text(charge::OTHER, units, two_byte)?;
                self.message.push(tag::STRING);
                self.text(value, units, two_byte);
                Ok(())
            }
            Shape::Bytes(length) => {
                if length >= ALIGNED_FROM {
                    // First, or the room that is made for the content is too small by this.
                    self.leave_room_for_longest(depth);
                }
                self.charge(charge::BYTES, length)?;
                self.head(tag::BYTES, length as u32);
                if length >= ALIGNED_FROM {
                    put_padding(self.message, ALIGNMENT);
                    self.may_be_longest(length);
                }
                let into = self.space(length);
                self.source.copy_bytes(value, &mut self.message[into..]);
                Ok(())
            }
            Shape::Array { length } => {
                self.container(tag::ARRAY, length, depth)?;
                for index in 0..length {
                    self.source
                        .element(value, index)
                        .map_err(EncodeError::from)
                        .and_then(|element| self.value(&element, depth + 1))
                        .map_err(|error| error.inside(|| Step::Index(index)))?;
                }
                Ok(())
            }
            Shape::Object { count, keys } => {
                self.container(tag::OBJECT, count, depth)?;
                for index in 0..count {
                    let at = self.message.len();
                    let property = if let Some((units, key)) = self.source.known_key(&keys, index) {
                        let fixed = name_charge(units).ok_or(Problem::LongKey)?;
                        self.charge_text(fixed, units, false)?;
                        self.message.extend_from_slice(key);
                        self.source.known_property(value, &keys, index)
                    } else {
                        let key = self.source.key(&keys, index);
                        let Shape::String { units, two_byte } = self.source.shape(&key) else {
                            return Err(Problem::SymbolKey.into());
                        };
                        let fixed = name_charge(units).ok_or(Problem::LongKey)?;
                        self.charge_text(fixed, units, two_byte)?;
                        self.text(&key, units, two_byte);
                        self.source.property(value, &key)
                    };
                    let written = property
                        .map_err(EncodeError::from)
                        .and_then(|property| self.value(&property, depth + 1));
                    if let Err(error) = written {
                        return Err(error.inside(|| Step::Key(key_at(self.message, at))));
                    }
                }
                Ok(())
            }
            Shape::Refused(problem) => Err(problem.into()),
        }
    }

    fn plain(&mut self, tag: u8) -> Result<(), EncodeError> {
        self.charge(charge::OTHER, 0)?;
        self.message.push(tag);
        Ok(())
    }

    /// The sign goes into the lowest bit, so that small negative numbers are short too.
    fn int(&mut self, int: i32) -> Result<(), EncodeError> {
        self.plain(tag::INT)?;
        put_varint(self.message, ((int << 1) ^ (int >> 31)) as u32);
        Ok(())
    }

    fn container(&mut self, tag: u8, count: u32, depth: usize) -> Result<(), EncodeError> {
        if depth == MAX_DEPTH {
            return Err(Problem::TooDeep.into());
        }
        self.charge(charge::OBJECT, 0)?;
        self.leave_room_for_longest(depth);
        self.head(tag, count);
        Ok(())
    }

    /// Before the whole value, if it may hold a long `Uint8Array`.
    fn leave_room_for_longest(&mut self, depth: usize) {
        if depth == 0 && self.says_longest {
            self.message.push(tag::LONG_INSIDE);
            self.longest = Some(Longest {
                said_at: self.message.len(),
                length: 0,
            });
            self.message.extend([0; 8]);
        }
    }

    /// The content of a long one begins here.
    fn may_be_longest(&mut self, length: usize) {
        let at = self.message.len();
        if let Some(longest) = self.longest.as_mut().filter(|it| it.length < length) {
            longest.length = length;
            // Both fit: no value is larger than `most`.
            let said = [at as u32, length as u32].map(u32::to_le_bytes);
            self.message[longest.said_at..][..8].copy_from_slice(said.as_flattened());
        }
    }

    fn head(&mut self, tag: u8, number: u32) {
        self.message.push(tag);
        put_varint(self.message, number);
    }

    fn text(&mut self, value: &S::Value, units: usize, two_byte: bool) {
        put_varint(self.message, units as u32 * 2 + u32::from(two_byte));
        if two_byte {
            put_padding(self.message, 2);
        }
        let into = self.space(if two_byte { units * 2 } else { units });
        self.source.copy_string(value, &mut self.message[into..]);
    }

    /// Appends `bytes` zeros for the source to write over, and says where.
    fn space(&mut self, bytes: usize) -> usize {
        let at = self.message.len();
        if self.message.capacity() - at < bytes {
            // Without room for the end, the message would grow, and be copied, once more for that.
            self.message.reserve(bytes + ENDED_TAIL);
        }
        self.message.resize(at + bytes, 0);
        at
    }

    fn charge_text(&mut self, fixed: u32, units: usize, two_byte: bool) -> Result<(), EncodeError> {
        self.charge(fixed, if two_byte { units * 2 } else { units })
    }

    /// Before anything of this size is written: lengths that pass fit in 32 bits.
    fn charge(&mut self, fixed: u32, content: usize) -> Result<(), EncodeError> {
        let left = u32::try_from(content)
            .ok()
            .and_then(|content| self.room.checked_sub(content)?.checked_sub(fixed));
        self.room = left.ok_or(EncodeError::TooLarge)?;
        self.keep_room(content);
        Ok(())
    }

    /// A `Vec` that is full doubles. So does this one, but it never gets more than the rest of the value can fill: that would be up to
    /// twice what the limit allows. And the source hears of it.
    fn keep_room(&mut self, content: usize) {
        /// 1,024 calls of this size, the most that a service lets wait together, are no large part of what V8 may hold for a program.
        const LARGE: usize = 16 << 10;
        /// What a tag, a number, the padding and [`ENDED_TAIL`] take at most.
        const HEAD: usize = 1 + 5 + (ALIGNMENT - 1) + ENDED_TAIL;
        /// For small values that follow a large one. Without it the first of them would double the message.
        const SPARE: usize = 1024;
        let next = content + HEAD;
        let (size, capacity) = (self.message.len(), self.message.capacity());
        if size + next > LARGE && capacity - size < next {
            let doubled = 2 * capacity - size;
            let bytes = doubled.max(content + SPARE).min(self.room as usize + next);
            self.source.make_room(self.message, bytes);
        }
    }
}

/// What [`Ended::finish`](crate::Ended::finish) adds for a program that printed nothing and left no call
/// unsent: two lengths, a flag and three times.
const ENDED_TAIL: usize = 1 + 1 + 1 + 24;

/// What stands in front of a text of so many units that are all Latin-1.
pub fn put_text_head(message: &mut Vec<u8>, units: usize) {
    put_varint(message, units as u32 * 2);
}

/// The key written at `at`, for the text of a refusal, which cuts it once more.
fn key_at(message: &[u8], at: usize) -> Vec<u16> {
    // A character has at most two units.
    const MOST: usize = 2 * (MAX_PATH + 1);
    let mut key: Vec<u16> = match Reader::at(message, at).string() {
        Ok(Str::OneByte(bytes)) => bytes.iter().take(MOST).map(|&byte| byte.into()).collect(),
        Ok(Str::TwoByte(bytes)) => bytes
            .as_chunks()
            .0
            .iter()
            .take(MOST)
            .map(|&unit| u16::from_le_bytes(unit))
            .collect(),
        Err(_) => vec![u16::from(b'?')],
    };
    // Half a character, left by this cut, would make a name look like a key to be quoted.
    if key.len() == MOST && matches!(key.last(), Some(0xd800..=0xdbff)) {
        key.pop();
    }
    key
}

/// Where a value goes when a message is read: V8's heap, in the worker.
///
/// Lengths and counts given here are backed by bytes that have arrived: all of one message
/// together never pass its size. Room for them may be made at once.
pub trait Sink {
    /// A handle, such as `v8::Local<v8::Value>`.
    type Value;
    /// Why a value cannot be made, such as a full heap.
    type Error;

    /// `undefined`
    fn undefined(&mut self) -> Self::Value;
    /// `null`
    fn null(&mut self) -> Self::Value;
    /// `true` or `false`
    fn bool(&mut self, value: bool) -> Self::Value;
    /// A number that fits.
    fn int(&mut self, value: i32) -> Self::Value;
    /// Any number. There is one NaN, whatever the bytes were.
    fn number(&mut self, value: f64) -> Self::Value;
    /// `words` is the magnitude, lowest first, the last one not 0; empty for `0n`.
    fn bigint(&mut self, negative: bool, words: &[u64]) -> Result<Self::Value, Self::Error>;
    /// A string.
    fn string(&mut self, value: Str<'_>) -> Result<Self::Value, Self::Error>;
    /// Whole milliseconds in the range of `Date`, or NaN.
    fn date(&mut self, time: f64) -> Result<Self::Value, Self::Error>;
    /// A new `Uint8Array` with a copy of `value`.
    fn bytes(&mut self, value: &[u8]) -> Result<Self::Value, Self::Error>;
    /// The `Uint8Array` over the shared bytes with this id. An id nobody sent is an error.
    fn shared_bytes(&mut self, id: u32) -> Result<Self::Value, Self::Error>;
    /// A new `Uint8Array` with a copy of the `length` bytes at `at` of the file. `at` is a multiple of 8, and there are at
    /// least [`ALIGNED_FROM`]. Whether the file is so long the reader does not know: a place outside is an error.
    fn bytes_in_file(&mut self, at: u32, length: u32) -> Result<Self::Value, Self::Error>;

    /// An array of `elements`: all of them, or the error that came instead of one. After a value for
    /// some of them the rest would be read as something else, so [`EncodedValue::read`] panics.
    fn array(
        &mut self,
        elements: &mut Elements<'_, '_>,
    ) -> Result<Self::Value, DecodeError<Self::Error>>;
    /// An object with `members`: all of them or an error, as in [`Self::array`]. Each becomes an own
    /// property, whatever its name: `__proto__` is an ordinary key. A key that comes again replaces
    /// the value and keeps the place.
    fn object(
        &mut self,
        members: &mut Members<'_, '_>,
    ) -> Result<Self::Value, DecodeError<Self::Error>>;
}

const AFTER_AN_ERROR: &str = "the sink went on after an error";

/// The elements of an array that is being read.
///
/// The sink asks for them, so it can make each part of a value in a place of its own, such as a
/// `v8::HandleScope`, and give that back before the next part.
pub struct Elements<'r, 'a> {
    /// `None` after an error: the rest cannot be read then.
    reader: Option<&'r mut Reader<'a>>,
    left: u32,
    depth: usize,
}

impl Elements<'_, '_> {
    /// How many are still to come.
    pub fn left(&self) -> u32 {
        self.left
    }

    /// Makes the next one in `sink`. `None` after the last. Panics if called again after an error.
    pub fn next<S: Sink>(
        &mut self,
        sink: &mut S,
    ) -> Result<Option<S::Value>, DecodeError<S::Error>> {
        let Some(left) = self.left.checked_sub(1) else {
            return Ok(None);
        };
        let reader = self.reader.take().expect(AFTER_AN_ERROR);
        reader.paid(1);
        let value = read(reader, sink, self.depth)?;
        self.reader = Some(reader);
        self.left = left;
        Ok(Some(value))
    }
}

/// The properties of an object that is being read, as [`Elements`] are those of an array.
pub struct Members<'r, 'a> {
    /// `None` after an error: the rest cannot be read then.
    reader: Option<&'r mut Reader<'a>>,
    left: u32,
    depth: usize,
}

impl<'a> Members<'_, 'a> {
    /// How many are still to come.
    pub fn left(&self) -> u32 {
        self.left
    }

    /// The next key, and its value made in `sink`. `None` after the last. Panics if called again
    /// after an error.
    #[allow(clippy::type_complexity, reason = "it is what the text says")]
    pub fn next<S: Sink>(
        &mut self,
        sink: &mut S,
    ) -> Result<Option<(Str<'a>, S::Value)>, DecodeError<S::Error>> {
        let Some(left) = self.left.checked_sub(1) else {
            return Ok(None);
        };
        let reader = self.reader.take().expect(AFTER_AN_ERROR);
        reader.paid(2);
        let key = reader.name()?;
        let value = read(reader, sink, self.depth)?;
        self.reader = Some(reader);
        self.left = left;
        Ok(Some((key, value)))
    }
}

/// Why a value was not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError<E> {
    /// The bytes are not the protocol.
    Violation(Violation),
    /// The sink could not make it.
    Sink(E),
}

impl<E> From<Violation> for DecodeError<E> {
    fn from(violation: Violation) -> Self {
        Self::Violation(violation)
    }
}

/// A value at the end of a message, not looked at yet: the thread that owns the isolate reads it.
///
/// An id of shared bytes in it means what it named when the message came. By the time the value is
/// read, the id may name other bytes, those of another tenant too.
#[derive(Clone)]
pub struct EncodedValue<'a>(Reader<'a>);

impl fmt::Debug for EncodedValue<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EncodedValue({} bytes)", self.byte_length())
    }
}

impl<'a> EncodedValue<'a> {
    pub(crate) fn new(rest: Reader<'a>) -> Self {
        Self(rest)
    }

    /// The value that starts at `at` and goes to the end of `message`. For a body that is kept
    /// while its value waits: [`Self::offset`] says where.
    pub fn at(message: &'a [u8], at: usize) -> Self {
        Self(Reader::at(message, at.min(message.len())))
    }

    /// Where in the message it starts.
    pub fn offset(&self) -> usize {
        self.0.position()
    }

    /// Bytes it takes in the message.
    pub fn byte_length(&self) -> usize {
        self.0.body().len() - self.0.position()
    }

    /// Builds the value in `sink`. Checks each byte before it uses it, and recurses at most
    /// [`MAX_DEPTH`] deep.
    pub fn read<S: Sink>(&self, sink: &mut S) -> Result<S::Value, DecodeError<S::Error>> {
        let mut reader = self.0.clone();
        let value = read(&mut reader, sink, 0)?;
        reader.end()?;
        Ok(value)
    }
}

fn read<S: Sink>(
    reader: &mut Reader<'_>,
    sink: &mut S,
    depth: usize,
) -> Result<S::Value, DecodeError<S::Error>> {
    let value = match reader.u8()? {
        tag::UNDEFINED => return Ok(sink.undefined()),
        tag::NULL => return Ok(sink.null()),
        tag::FALSE => return Ok(sink.bool(false)),
        tag::TRUE => return Ok(sink.bool(true)),
        tag::INT => {
            let zigzag = reader.varint()?;
            return Ok(sink.int((zigzag >> 1) as i32 ^ -((zigzag & 1) as i32)));
        }
        tag::F64 => return Ok(sink.number(reader.f64()?)),
        tag::BIGINT => {
            let head = reader.varint()?;
            let count = (head / 2) as usize;
            if count > MAX_BIGINT_WORDS || head == 1 {
                return Err(Violation::BadBigInt.into());
            }
            let words: Vec<u64> = reader
                .take(count * 8)?
                .as_chunks()
                .0
                .iter()
                .map(|&word| u64::from_le_bytes(word))
                .collect();
            if words.last() == Some(&0) {
                return Err(Violation::BadBigInt.into());
            }
            sink.bigint(head % 2 == 1, &words)
        }
        tag::STRING => sink.string(reader.string()?),
        tag::DATE => {
            let time = reader.f64()?;
            let whole = time.trunc() == time && time.abs() <= MAX_DATE;
            if !time.is_nan() && (!whole || time.to_bits() == (-0.0_f64).to_bits()) {
                return Err(Violation::BadDate.into());
            }
            sink.date(time)
        }
        tag::BYTES => sink.bytes(reader.bytes()?),
        tag::SHARED_BYTES => sink.shared_bytes(reader.varint()?),
        tag::BYTES_IN_FILE => {
            let (at, length) = reader.bytes_in_file()?;
            sink.bytes_in_file(at, length)
        }
        tag::ARRAY => {
            if depth == MAX_DEPTH {
                return Err(Violation::TooDeep.into());
            }
            let mut elements = Elements {
                left: reader.count(1)?,
                reader: Some(reader),
                depth: depth + 1,
            };
            let array = sink.array(&mut elements)?;
            assert_eq!(elements.left, 0, "the sink gave a value for half an array");
            return Ok(array);
        }
        tag::OBJECT => {
            if depth == MAX_DEPTH {
                return Err(Violation::TooDeep.into());
            }
            let mut members = Members {
                left: reader.count(2)?,
                reader: Some(reader),
                depth: depth + 1,
            };
            let object = sink.object(&mut members)?;
            assert_eq!(members.left, 0, "the sink gave a value for half an object");
            return Ok(object);
        }
        _ => return Err(Violation::UnknownTag.into()),
    };
    value.map_err(DecodeError::Sink)
}
