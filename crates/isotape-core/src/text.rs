use std::fmt;
use std::ops::Range;
use std::slice;
use std::sync::Arc;

use isotape_protocol::Str;

/// Source text or a name, in one of the two forms V8 holds strings in. Cheap to clone.
///
/// ```
/// use isotape_core::Text;
///
/// assert_eq!(Text::from("a.js").to_string(), "a.js");
/// ```
#[derive(Clone)]
pub struct Text {
    /// Holds the text at `place`, and maybe more: a message is kept as it came.
    bytes: Arc<Vec<u8>>,
    place: Range<usize>,
    two_byte: bool,
}

impl Text {
    /// The part `text` of `message`, which is kept as a whole.
    ///
    /// # Panics
    ///
    /// If `text` was not read from `message`.
    pub fn in_message(message: &Arc<Vec<u8>>, text: Str<'_>) -> Self {
        let (part, two_byte) = match text {
            Str::OneByte(part) => (part, false),
            Str::TwoByte(part) => (part, true),
        };
        let place = if part.is_empty() {
            0..0
        } else {
            let start = (part.as_ptr() as usize)
                .checked_sub(message.as_ptr() as usize)
                .expect("the text is a part of the message");
            start..start + part.len()
        };
        assert!(
            message.get(place.clone()) == Some(part),
            "the text is a part of the message"
        );
        Self {
            bytes: message.clone(),
            place,
            two_byte,
        }
    }

    pub(crate) fn as_str(&self) -> Str<'_> {
        assert!(self.place.end <= self.bytes.len());
        // Not a slice of all bytes: a program may be writing to another part of the message, see
        // `Input::in_place`.
        // SAFETY: the place is inside the bytes, and `self` keeps them. Nobody writes to a text.
        let bytes = unsafe {
            slice::from_raw_parts(self.bytes.as_ptr().add(self.place.start), self.place.len())
        };
        if self.two_byte {
            Str::TwoByte(bytes)
        } else {
            Str::OneByte(bytes)
        }
    }
}

impl From<&str> for Text {
    fn from(text: &str) -> Self {
        let latin1: Option<Vec<u8>> = text
            .chars()
            .map(|char| u8::try_from(u32::from(char)).ok())
            .collect();
        let two_byte = latin1.is_none();
        let bytes =
            latin1.unwrap_or_else(|| text.encode_utf16().flat_map(u16::to_ne_bytes).collect());
        Self {
            place: 0..bytes.len(),
            bytes: Arc::new(bytes),
            two_byte,
        }
    }
}

impl From<String> for Text {
    fn from(text: String) -> Self {
        text.as_str().into()
    }
}

/// Half of a surrogate pair becomes `U+FFFD`.
impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_str().to_string_lossy())
    }
}

impl fmt::Debug for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.as_str().to_string_lossy(), f)
    }
}
