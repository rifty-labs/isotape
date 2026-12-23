//! The core of isotape: runs untrusted JavaScript in V8 isolates under hard limits.
//!
//! [`start`] takes a [`Program`] and an [`Outlet`] and returns at once. What the service must hear
//! goes to the outlet, already as messages of `isotape-protocol`: the calls of host functions, and
//! once, at the end, a value, an error of the program, or the limit that stopped it. [`Run`] answers
//! the calls and cancels. This is the only crate that depends on `v8`.
//!
//! What gets past the limits is described at [`Limits`], and what ends the process at
//! [`Outlet::leaving`] and [`start_v8`].
//!
//! ```
//! use std::sync::mpsc;
//!
//! use isotape_core::{Outlet, Program};
//! use isotape_protocol::Violation;
//!
//! struct End(mpsc::Sender<Vec<u8>>);
//!
//! impl Outlet for End {
//!     fn call(&self, _: u32, _: &mut Vec<u8>) {
//!         unreachable!("the program has no host functions");
//!     }
//!     fn leaving(&self) {
//!         eprintln!("a program does not stop: this process has to end soon");
//!     }
//!     fn ended(&self, body: Vec<u8>) {
//!         self.0.send(body).expect("somebody waits");
//!     }
//!     fn broken(&self, violation: Violation) -> ! {
//!         panic!("the input is not what the protocol says: {violation}");
//!     }
//! }
//!
//! let program = Program::new("import { two } from 'numbers'; export default () => two + two")
//!     .module("numbers", "export const two = 2");
//! let (end, ended) = mpsc::channel();
//! isotape_core::start(program, End(end))?;
//! // Finished, with a whole number: 4, which is written as 8. See docs/protocol.md.
//! assert_eq!(ended.recv()?[..3], [0, 4, 8]);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # What a program is
//!
//! An ES module. It may import the modules it was given, by their exact names, with `import` or
//! `import()`. Its default export is the result, or a function that is called with the input and an
//! object `host` and returns it. Promises are waited for. If one waits for something that cannot
//! come any more, the run ends at once with an error that says so.
//!
//! # What a program finds
//!
//! The JavaScript language with `WebAssembly`, and an object `isotape`
//! with functions to build a friendlier environment from. There is no `console` and no
//! `setTimeout` yet. The functions never convert an argument. One of the wrong type throws a
//! `TypeError`; only `repeat` counts as `false` then, and `id` as unknown.
//!
//! WebAssembly is compiled on the program's thread. A program can make 256 modules and 16,384 instances and
//! define about 26,000 types or 1,008 tags, and gets a `RangeError` for one more. Attempts that fail count too. `WebAssembly.promising` and `Suspending`
//! throw: we cannot suspend it yet. V8 keeps types until the process ends, see [`Outlet::worn_out`].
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

mod allocator;
mod codec;
mod control;
mod engine;
mod error;
mod guest_error;
mod heap;
mod host;
mod isolate;
mod limits;
// Without a way to count, most of it has no use: see `malloc/none.rs`.
#[cfg_attr(not(feature = "ptrcomp"), allow(dead_code))]
mod malloc;
mod modules;
mod ops;
mod outcome;
mod pages;
mod platform;
mod program;
mod run;
mod shared_bytes;
mod snapshot;
mod sys;
mod text;
mod threads;
mod timers;
mod wasm;
mod wasm_size;
mod watchdog;

pub use control::STOP_GRACE;
#[doc(hidden)]
pub use engine::set_up as set_up_v8;
pub use engine::{V8_FLAGS, allow_uncounted_malloc, start as start_v8, v8_version};
pub use error::Error;
#[doc(hidden)]
pub use heap::heap_range;
pub use limits::{HEAP_CUSHION, Limits};
pub use outcome::GuestError;
pub use program::{Answer, Input, Program};
pub use run::{Outlet, Run, start};
pub use shared_bytes::SharedBytes;
pub use snapshot::Snapshot;
pub use text::Text;
