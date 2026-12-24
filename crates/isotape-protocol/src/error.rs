use std::{fmt, io};

macro_rules! violations {
    ($($(#[$doc:meta])* $variant:ident $name:literal $text:literal,)*) => {
        /// Every way bytes from the other side can be wrong. The TypeScript side uses the same
        /// names. The connection is over after the first one.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Violation {
            $(#[doc = $text] $variant,)*
        }

        impl Violation {
            /// The name both languages use.
            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)*
                }
            }

            fn text(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)*
                }
            }
        }
    };
}

violations! {
    Truncated "truncated" "the bytes end in the middle of something, or a count is larger than what follows",
    TrailingBytes "trailing-bytes" "the message goes on after its end",
    BadNumber "bad-number" "a length or count does not fit in 32 bits",
    BadField "bad-field" "a field has a value the format does not have",
    BadFrame "bad-frame" "a frame header breaks the format",
    TooLarge "too-large" "the message or value is larger than its limit",
    UnknownTag "unknown-tag" "no value starts with this byte",
    TooDeep "too-deep" "arrays and objects are nested deeper than 100",
    TooLong "too-long" "a string is longer than V8 allows, or a key longer than 16,383 characters",
    BadBigInt "bad-bigint" "a bigint is too long or not in its shortest form",
    BadDate "bad-date" "a date is outside the range of `Date`",
    NoHello "no-hello" "the first bytes are not isotape's greeting",
    WrongVersion "wrong-version" "the worker and the npm package come from different releases of isotape; install both from the same one",
    UnknownKind "unknown-kind" "no message of this kind goes in this direction",
    UnknownCall "unknown-call" "the host call is not waiting for an answer",
    OutOfOrder "out-of-order" "the message cannot come at this point",
    RunInUse "run-in-use" "a run with this id has not ended",
    UnknownObject "unknown-object" "no text, shared bytes or environment with this id was sent, or bytes are not in the file",
    ObjectInUse "object-in-use" "an object with this id was sent before and not released",
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "The other side broke the protocol ({}): {}.",
            self.name(),
            self.text()
        )
    }
}

impl std::error::Error for Violation {}

/// Why no more frames can be read.
#[derive(Debug)]
pub enum ReadError {
    /// The pipe failed.
    Io(io::Error),
    /// The bytes are not the protocol.
    Violation(Violation),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "The pipe failed: {error}."),
            Self::Violation(violation) => violation.fmt(f),
        }
    }
}

impl std::error::Error for ReadError {}

impl From<io::Error> for ReadError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<Violation> for ReadError {
    fn from(violation: Violation) -> Self {
        Self::Violation(violation)
    }
}
