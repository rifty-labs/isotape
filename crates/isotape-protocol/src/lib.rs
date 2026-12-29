//! The worker's side of the wire protocol. The format and its reasons are in `docs/protocol.md`;
//! the service's side is `packages/isotape/src/protocol/`.
//!
//! Knows nothing of V8. [`Source`] and [`Sink`] are where a JavaScript engine plugs in: values go
//! straight from its objects into the message and back, with no tree in between.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod error;
mod frame;
mod message;
mod session;
mod value;
mod wire;

pub use error::{ReadError, Violation};
pub use frame::{Frame, FrameReader, HEADER_BYTES, Header, MAX_PAYLOAD, READ_BYTES, frames};
pub use message::{
    Answer, Code, Ended, ErrorText, HeapLimits, KeepReady, Kind, Limit, Outcome,
    PREPARE_OUTPUT_BYTES, PROTOCOL_VERSION, Prepare, SetupLimits, Start, TAKEN_STEP, ToWorker,
    Unavailable, Usage, write_call, write_hello, write_taken, write_unavailable, write_worn_out,
};
pub use session::Session;
pub use value::{
    DecodeError, Elements, EncodeError, EncodedValue, MAX_DEPTH, Members, Problem, Refusal, Shape,
    Sink, Source, Step, put_text_head, write_value,
};
pub use wire::{ALIGNED_FROM, ALIGNMENT, Str};
