//! The core of isotape: runs untrusted JavaScript in V8 isolates under hard limits.
//!
//! [`Worker::run`] takes a [`Program`] and gives back a [`Report`]: a value, an error of the
//! program, or the [`Limit`] that stopped it. This is the only crate that depends on `v8`.

mod allocator;
mod control;
mod engine;
mod error;
mod guest_error;
mod isolate;
mod limits;
mod ops;
mod outcome;
mod program;
mod run;
mod shared_bytes;
mod snapshot;
mod sys;
mod timers;
mod uncounted;
mod worker;

pub use engine::v8_version;
pub use error::Error;
pub use limits::{HEAP_CUSHION, Limits};
pub use outcome::{GuestError, GuestErrorKind, Limit, Outcome, Output, Report};
pub use program::Program;
pub use shared_bytes::SharedBytes;
pub use snapshot::Snapshot;
pub use worker::{STOP_GRACE, Worker};
