use std::fmt;
use std::ops::Range;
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

    /// How many bytes it keeps: the whole message.
    pub(crate) fn held(&self) -> usize {
        self.bytes.len()
    }

    /// How large the block is that they lie in.
    pub(crate) fn of_block(&self) -> usize {
        self.bytes.capacity()
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes[self.place.clone()]
    }

    pub(crate) fn as_str(&self) -> Str<'_> {
        let bytes = self.bytes();
        if self.two_byte {
            Str::TwoByte(bytes)
        } else {
            Str::OneByte(bytes)
        }
    }
}

/// Copies the text, so that it keeps no message.
///
/// ```
/// use isotape_core::Text;
/// use isotape_protocol::Str;
///
/// assert_eq!(Text::from(Str::OneByte(b"a.js")).to_string(), "a.js");
/// ```
impl From<Str<'_>> for Text {
    fn from(text: Str<'_>) -> Self {
        let (bytes, two_byte) = match text {
            Str::OneByte(bytes) => (bytes, false),
            Str::TwoByte(bytes) => (bytes, true),
        };
        Self {
            place: 0..bytes.len(),
            bytes: Arc::new(bytes.to_vec()),
            two_byte,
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
