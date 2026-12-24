//! `TextEncoder` and `TextDecoder`, for UTF-8.
//!
//! What a decoder remembers between two calls is one small number in the object itself. So a decoder
//! can be stored in a snapshot like any object.

use crate::ops::{is_stopped, throw};

type Scope<'s, 'i, 'a> = &'a mut v8::PinScope<'s, 'i>;

/// Bytes decoded at once. The text goes to V8's heap in pieces of this size, so that V8 sees early
/// when the heap is full, and the program can be stopped between two of them.
const PIECE: usize = 1024 * 1024;

const BOM: &[u8] = b"\xef\xbb\xbf";

/// The state of a decoder.
#[derive(Clone, Copy, Default)]
struct Decoder {
    fatal: bool,
    ignore_bom: bool,
    /// Something of the text was decoded, so there is no byte order mark any more.
    begun: bool,
    /// The beginning of a character whose rest has not come yet.
    pending: [u8; 3],
    pending_count: usize,
}

impl Decoder {
    /// Fits into 29 bits, a small integer of V8.
    fn to_number(self) -> u32 {
        let [a, b, c] = self.pending.map(u32::from);
        u32::from(self.fatal)
            | u32::from(self.ignore_bom) << 1
            | u32::from(self.begun) << 2
            | (self.pending_count as u32) << 3
            | a << 5
            | b << 13
            | c << 21
    }

    fn from_number(number: u32) -> Self {
        let bit = |at: u32| number >> at & 1 == 1;
        let byte = |at: u32| (number >> at) as u8;
        Self {
            fatal: bit(0),
            ignore_bom: bit(1),
            begun: bit(2),
            pending_count: (number >> 3 & 3) as usize,
            pending: [byte(5), byte(13), byte(21)],
        }
    }

    fn of(scope: &v8::PinScope<'_, '_>, object: v8::Local<v8::Object>) -> Option<Self> {
        let number = object.get_internal_field(scope, 0)?;
        let number = v8::Local::<v8::Value>::try_from(number).ok()?;
        Some(Self::from_number(
            number.try_cast::<v8::Uint32>().ok()?.value(),
        ))
    }

    fn keep(self, scope: &v8::PinScope<'_, '_>, object: v8::Local<v8::Object>) {
        let number = v8::Integer::new_from_unsigned(scope, self.to_number());
        object.set_internal_field(0, number.into());
    }

    /// Ready for the next text.
    fn reset(&mut self) {
        *self = Self {
            fatal: self.fatal,
            ignore_bom: self.ignore_bom,
            ..Self::default()
        };
    }

    fn hold_back(&mut self, rest: &[u8]) {
        self.pending[..rest.len()].copy_from_slice(rest);
        self.pending_count = rest.len();
    }
}

/// How many bytes at the end are the beginning of a character, and no error so far.
fn unfinished(bytes: &[u8]) -> usize {
    let is_beginning = |&count: &usize| {
        let end = &bytes[bytes.len() - count..];
        std::str::from_utf8(end)
            .is_err_and(|error| error.valid_up_to() == 0 && error.error_len().is_none())
    };
    (1..=bytes.len().min(3)).find(is_beginning).unwrap_or(0)
}

/// `new TextEncoder()`
pub(crate) fn new_encoder(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _: v8::ReturnValue,
) {
    if args.new_target().is_undefined() {
        throw(scope, v8::Exception::type_error, "TextEncoder needs `new`");
    }
}

/// `new TextDecoder(encoding, { fatal, ignoreBOM })`
pub(crate) fn new_decoder(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _: v8::ReturnValue,
) {
    if args.new_target().is_undefined() {
        return throw(scope, v8::Exception::type_error, "TextDecoder needs `new`");
    }
    let encoding = args.get(0);
    if !encoding.is_undefined() {
        let Some(name) = encoding.to_string(scope) else {
            return;
        };
        match is_utf8(scope, name) {
            Some(true) => {}
            Some(false) => {
                const LONGEST: usize = 100;
                let more = if name.length() > LONGEST { "..." } else { "" };
                let name = crate::guest_error::cut(scope, name, LONGEST);
                let message = format!("TextDecoder knows only UTF-8, not \"{name}{more}\"");
                return throw(scope, v8::Exception::range_error, &message);
            }
            // V8 goes on with the end of the program.
            None => return,
        }
    }
    let Some(fatal) = option(scope, args.get(1), "fatal") else {
        return;
    };
    let Some(ignore_bom) = option(scope, args.get(1), "ignoreBOM") else {
        return;
    };
    let decoder = Decoder {
        fatal,
        ignore_bom,
        ..Decoder::default()
    };
    decoder.keep(scope, args.this());
}

/// Whether the label of an encoding is one of UTF-8. `None` if the program was stopped: a label may have
/// any number of spaces around it.
fn is_utf8(scope: &v8::PinScope<'_, '_>, label: v8::Local<v8::String>) -> Option<bool> {
    const KNOWN: [&str; 6] = [
        "unicode-1-1-utf-8",
        "unicode11utf8",
        "unicode20utf8",
        "utf-8",
        "utf8",
        "x-unicode20utf8",
    ];
    let longest = KNOWN.map(str::len).into_iter().max().unwrap_or(0);
    let mut wanted = String::new();
    let mut has_ended = false;
    let mut units = [0; 4096];
    for start in (0..label.length()).step_by(units.len()) {
        if is_stopped(scope) {
            return None;
        }
        let units = &mut units[..(label.length() - start).min(4096)];
        label.write_v2(scope, start as u32, units, v8::WriteFlags::empty());
        for &unit in &*units {
            match u8::try_from(unit) {
                Ok(b'\t' | b'\n' | b'\x0c' | b'\r' | b' ') => has_ended = !wanted.is_empty(),
                Ok(byte) if byte.is_ascii() && !has_ended && wanted.len() < longest => {
                    wanted.push(byte.to_ascii_lowercase().into());
                }
                _ => return Some(false),
            }
        }
    }
    Some(KNOWN.contains(&&*wanted))
}

/// A yes or no in an object of options. `None` if asking for it threw.
fn option(
    scope: Scope<'_, '_, '_>,
    options: v8::Local<v8::Value>,
    name: &'static str,
) -> Option<bool> {
    if options.is_null_or_undefined() {
        return Some(false);
    }
    let Ok(options) = options.try_cast::<v8::Object>() else {
        let message = "TextDecoder: the options must be an object";
        throw(scope, v8::Exception::type_error, message);
        return None;
    };
    let name = v8::String::new(scope, name)?;
    let value = options.get(scope, name.into())?;
    Some(value.boolean_value(scope))
}

pub(crate) fn encoding(
    scope: &mut v8::PinScope<'_, '_>,
    _: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    if let Some(name) = v8::String::new(scope, "utf-8") {
        result.set(name.into());
    }
}

pub(crate) fn fatal(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    if let Some(decoder) = Decoder::of(scope, args.this()) {
        result.set_bool(decoder.fatal);
    }
}

pub(crate) fn ignore_bom(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    if let Some(decoder) = Decoder::of(scope, args.this()) {
        result.set_bool(decoder.ignore_bom);
    }
}

/// `encode(string)`: a new `Uint8Array`.
pub(crate) fn encode(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    let text = if args.get(0).is_undefined() {
        v8::String::empty(scope)
    } else {
        match args.get(0).to_string(scope) {
            Some(text) => text,
            None => return,
        }
    };
    let length = text.utf8_length(scope);
    let Some(buffer) = v8::ArrayBuffer::maybe_new(scope, length) else {
        let message = "Array buffer allocation failed";
        return throw(scope, v8::Exception::range_error, message);
    };
    if let Some(data) = buffer.data() {
        // SAFETY: the new buffer has `length` bytes there, and nobody else knows it yet.
        let bytes = unsafe { std::slice::from_raw_parts_mut(data.as_ptr().cast::<u8>(), length) };
        let flags = v8::WriteFlags::kReplaceInvalidUtf8;
        text.write_utf8_v2(scope, bytes, flags, None);
    }
    if let Some(array) = v8::Uint8Array::new(scope, buffer, 0, length) {
        result.set(array.into());
    }
}

/// `encodeInto(string, Uint8Array)`: `{ read, written }`. Writes whole characters only.
pub(crate) fn encode_into(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    // It may run code of the program, so it comes before anything is known about the bytes.
    let Some(text) = args.get(0).to_string(scope) else {
        return;
    };
    let Ok(array) = args.get(1).try_cast::<v8::Uint8Array>() else {
        let message = "TextEncoder.encodeInto: the second argument must be a Uint8Array";
        return throw(scope, v8::Exception::type_error, message);
    };
    let length = array.byte_length();
    let (mut read, mut written) = (0, 0);
    if length > 0 {
        // SAFETY: `data` moves a small array off V8's heap, so the bytes stay where they are.
        // `length` bytes from there belong to the array, and no JavaScript runs until we return.
        let bytes = unsafe { std::slice::from_raw_parts_mut(array.data().cast::<u8>(), length) };
        let flags = v8::WriteFlags::kReplaceInvalidUtf8;
        written = text.write_utf8_v2(scope, bytes, flags, Some(&mut read));
    }
    let object = v8::Object::new(scope);
    for (name, count) in [("read", read), ("written", written)] {
        let Some(name) = v8::String::new(scope, name) else {
            return;
        };
        let count = v8::Number::new(scope, count as f64);
        if object
            .create_data_property(scope, name.into(), count.into())
            .is_none()
        {
            return;
        }
    }
    result.set(object.into());
}

/// `decode(bytes, { stream })`
pub(crate) fn decode(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    // It may run code of the program, which may take the bytes away. So it comes first.
    let Some(stream) = option(scope, args.get(1), "stream") else {
        return;
    };
    let Some(mut decoder) = Decoder::of(scope, args.this()) else {
        return;
    };
    let mut small = [0; v8::TYPED_ARRAY_MAX_SIZE_IN_HEAP];
    let input = args.get(0);
    let (view, store);
    let bytes: &[u8] = if input.is_undefined() {
        &[]
    } else if input.is_array_buffer_view() {
        view = input.cast::<v8::ArrayBufferView>();
        view.get_contents(&mut small)
    } else {
        store = if let Ok(buffer) = input.try_cast::<v8::ArrayBuffer>() {
            buffer.get_backing_store()
        } else if let Ok(buffer) = input.try_cast::<v8::SharedArrayBuffer>() {
            buffer.get_backing_store()
        } else {
            let message = "TextDecoder.decode: the first argument must be an ArrayBuffer or a \
                           view of one";
            return throw(scope, v8::Exception::type_error, message);
        };
        match store.data() {
            // SAFETY: the store is `byte_length` bytes from there and lives as long as `store`.
            // Only this thread runs the program, and no JavaScript runs until we return.
            Some(data) => unsafe {
                std::slice::from_raw_parts(data.as_ptr().cast::<u8>(), store.byte_length())
            },
            None => &[],
        }
    };
    let text = decode_all(scope, &mut decoder, bytes, stream);
    if !stream || text.is_err() {
        decoder.reset();
    }
    decoder.keep(scope, args.this());
    match text {
        Ok(text) => result.set(text.into()),
        Err(NoText::NotUtf8) => {
            let message = "TextDecoder.decode: the bytes are not valid UTF-8";
            throw(scope, v8::Exception::type_error, message);
        }
        Err(NoText::TooLong) => {
            let message = "TextDecoder.decode: the text is longer than a string can be";
            throw(scope, v8::Exception::range_error, message);
        }
        // V8 goes on with the end of the program.
        Err(NoText::Stopped) => {}
    }
}

enum NoText {
    NotUtf8,
    TooLong,
    Stopped,
}

fn decode_all<'s>(
    scope: Scope<'s, '_, '_>,
    decoder: &mut Decoder,
    mut bytes: &[u8],
    stream: bool,
) -> Result<v8::Local<'s, v8::String>, NoText> {
    let running = scope
        .get_slot::<std::cell::RefCell<crate::run::RunState>>()
        .map(|state| state.borrow().running.clone());
    let mut text = v8::String::empty(scope);
    loop {
        if running
            .as_ref()
            .is_some_and(|running| running.control.is_stopped())
        {
            return Err(NoText::Stopped);
        }
        // What an earlier call held back is put before a small piece, so that little is copied.
        let size = if decoder.pending_count == 0 {
            PIECE
        } else {
            64
        };
        let (piece, after) = bytes.split_at(bytes.len().min(size));
        let last = after.is_empty();
        let joined;
        let text_bytes = if decoder.pending_count == 0 {
            piece
        } else {
            joined = [&decoder.pending[..decoder.pending_count], piece].concat();
            &joined
        };
        let count = if last && !stream {
            0
        } else {
            unfinished(text_bytes)
        };
        let (mut whole, rest) = text_bytes.split_at(text_bytes.len() - count);
        if last {
            decoder.hold_back(rest);
        } else {
            // It is the end of `piece`, which is longer than any character: the next piece begins there.
            decoder.hold_back(&[]);
            bytes = &bytes[piece.len() - count..];
        }
        if !whole.is_empty() && !decoder.begun {
            decoder.begun = true;
            if !decoder.ignore_bom {
                whole = whole.strip_prefix(BOM).unwrap_or(whole);
            }
        }
        if decoder.fatal && std::str::from_utf8(whole).is_err() {
            return Err(NoText::NotUtf8);
        }
        let more = v8::String::new_from_utf8(scope, whole, v8::NewStringType::Normal)
            .ok_or(NoText::TooLong)?;
        if text.length() + more.length() > v8::String::MAX_LENGTH {
            return Err(NoText::TooLong);
        }
        text = v8::String::concat(scope, text, more).ok_or(NoText::TooLong)?;
        if last {
            return Ok(text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_state_of_a_decoder_fits_into_a_small_integer() {
        let decoder = Decoder {
            fatal: true,
            ignore_bom: false,
            begun: true,
            pending: [0xf4, 0x8f, 0xbf],
            pending_count: 3,
        };
        let number = decoder.to_number();
        assert!(number < 1 << 30);
        let again = Decoder::from_number(number);
        assert_eq!(
            (again.fatal, again.ignore_bom, again.begun),
            (true, false, true)
        );
        assert_eq!((again.pending, again.pending_count), (decoder.pending, 3));
    }

    #[test]
    fn only_the_beginning_of_a_character_is_held_back() {
        for (bytes, count) in [
            (&b""[..], 0),
            (b"a", 0),
            (b"a\xc3", 1),
            (b"\xc3\xa9", 0),
            (b"\xe2\x82", 2),
            (b"\xf0\x9f\x98", 3),
            (b"\xf0\x9f\x98\x80", 0),
            // Errors already, whatever follows.
            (b"\x80", 0),
            (b"\xff", 0),
            (b"\xe0\x80", 0),
            (b"\xed\xa0", 0),
            (b"\xf4\x90", 0),
        ] {
            assert_eq!(unfinished(bytes), count, "{bytes:x?}");
        }
    }
}
