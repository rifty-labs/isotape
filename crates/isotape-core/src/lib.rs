//! The core of isotape: runs untrusted JavaScript in V8 isolates under hard limits.
//!
//! [`Worker::run`] takes a [`Program`] and gives back a [`Report`]: a value, an error of the
//! program, or the [`Limit`] that stopped it. This is the only crate that depends on `v8`.
//!
//! What gets past the limits is described at [`Limits`], and what ends the process at
//! [`Worker`].
//!
//! # What a program finds
//!
//! The JavaScript language without `WebAssembly` and resizable buffers, and an object `isotape`
//! with functions to build a friendlier environment from. They never convert an argument.
//! One of the wrong type throws a `TypeError`; only `repeat` counts as `false` then, and `id`
//! as unknown.
//!
//! | Function | What it does |
//! |---|---|
//! | `write(stream, data)` | Appends a string (as UTF-8) or a `Uint8Array` to stdout, `stream` 1, or stderr, 2. Beyond [`Limits::output_bytes`] it is dropped |
//! | `now()` | Milliseconds since the program started; never goes back |
//! | `timeOrigin()` | When the program started, in milliseconds since 1970 |
//! | `fillRandom(bytes)` | Fills a `Uint8Array` with random bytes fit for secrets |
//! | `startTimer(callback, ms, repeat)` | Calls `callback` once after `ms` milliseconds, 0 to 2147483647, or again and again if `repeat` is `true`. Returns an id |
//! | `clearTimer(id)` | Stops a timer. Does nothing for an unknown id |
//! | `sharedBytes(name)` | The [`SharedBytes`] of that name as a `Uint8Array`, the same one every time, or `undefined` |
//!
//! ```
//! use isotape_core::{Outcome, Program, Worker};
//!
//! let program = Program::new(
//!     "new Promise((done) => isotape.startTimer(() => {
//!        isotape.write(1, 'waited');
//!        done(isotape.now() >= 5);
//!      }, 5))",
//! );
//! let report = Worker::new().run(&program)?;
//! assert_eq!(report.outcome, Outcome::Value(Some("true".into())));
//! assert_eq!(report.output.stdout, b"waited");
//! # Ok::<(), isotape_core::Error>(())
//! ```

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

pub use engine::{V8_FLAGS, v8_version};
pub use error::Error;
pub use limits::{HEAP_CUSHION, Limits};
pub use outcome::{GuestError, GuestErrorKind, Limit, Outcome, Output, Report};
pub use program::Program;
pub use shared_bytes::SharedBytes;
pub use snapshot::Snapshot;
pub use worker::{STOP_GRACE, Worker};
