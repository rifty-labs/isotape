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
//! use isotape_core::{Lost, Outlet, Program};
//! use isotape_protocol::Violation;
//!
//! struct End(mpsc::Sender<Vec<u8>>);
//!
//! impl Outlet for End {
//!     fn call(&self, _: u32, _: &mut Vec<u8>) {
//!         unreachable!("the program has no host functions");
//!     }
//!     fn leaving(&self, why: Lost) {
//!         // Enough here, where `main` returns after this one program. A service that goes on has to
//!         // end the process itself: the documentation of `Outlet::leaving` says how.
//!         eprintln!("this process has to end soon: {}", why.reason());
//!     }
//!     fn worn_out(&self, _: u32) {
//!         eprintln!("the next programs need a new process");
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
//! [`prepare`] runs a [`Setup`], trusted code, once and stores the state it leaves, in a process of its
//! own. Programs start from it as a [`Snapshot`], each with a copy of its own.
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
//! The JavaScript language with `WebAssembly`, and what "What a program finds" in `docs/api.md`
//! lists: `console`, timers, `queueMicrotask`, `performance`, `crypto.getRandomValues`, `TextEncoder`,
//! `TextDecoder`, and `isotape` with `write`, `onUnhandledRejection` and `onMissingImport`. The time
//! zone and the locale are those of the process.
//!
//! WebAssembly is compiled on the program's thread. A program can make 256 modules and 16,384 instances and
//! define about 26,000 types or 1,008 tags. All its modules together can have 1,310,720 functions, one instance
//! 1,500 imports, and all together 65,536. The names of the functions in all modules can take 120 MiB. It gets a `RangeError` for one more, or if there is no room for more functions in the process. Attempts that fail
//! count too, but not the functions, names and imports of those that isotape refuses. `WebAssembly.promising` and `Suspending` throw: we cannot suspend it yet. V8 keeps types until the process ends, see [`Outlet::worn_out`].
//!
//! ```
//! # use std::sync::mpsc;
//! # use isotape_core::{Lost, Outlet, Program};
//! # struct End(mpsc::Sender<Vec<u8>>);
//! # impl Outlet for End {
//! #     fn call(&self, _: u32, _: &mut Vec<u8>) {}
//! #     fn leaving(&self, _: Lost) {}
//! #     fn worn_out(&self, _: u32) {}
//! #     fn ended(&self, body: Vec<u8>) { self.0.send(body).unwrap() }
//! #     fn broken(&self, _: isotape_protocol::Violation) -> ! { panic!() }
//! # }
//! # let (end, ended) = mpsc::channel();
//! let program = Program::new(
//!     "isotape.onUnhandledRejection((reason) => console.warn('nobody caught', reason));
//!      Promise.reject([1, { two: 2 }]);
//!      setTimeout(() => isotape.write('stdout', 'no end of line'), 5);
//!      export default new Promise((done) => setTimeout(done, 10))",
//! );
//! isotape_core::start(program, End(end))?; // `End` as in the example above
//! let body = String::from_utf8_lossy(&ended.recv()?).into_owned();
//! assert!(body.contains("no end of line"));
//! assert!(body.contains("nobody caught [ 1, { two: 2 } ]\n"));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

mod addresses;
mod allocator;
mod choose;
mod classes;
mod clock;
// V8 without compressed pointers has a range for each isolate, and nothing is counted.
#[cfg_attr(not(feature = "ptrcomp"), allow(dead_code))]
mod code;
mod codec;
mod control;
mod counts;
mod cpp_heap;
mod encoding;
mod engine;
mod error;
mod file;
mod garbage;
mod guest_error;
mod heap;
mod host;
mod in_place;
mod inspect;
mod isolate;
mod json;
mod kept_pages;
mod kept_text;
mod late_names;
mod limits;
mod lost;
// Without a way to count, most of it has no use: see `malloc/none.rs`.
#[cfg_attr(not(feature = "ptrcomp"), allow(dead_code))]
mod malloc;
mod modules;
mod ops;
mod outcome;
mod output;
mod own_script;
mod pages;
mod platform;
mod priority;
mod process;
mod program;
mod run;
mod setup;
mod shapes;
mod shared_bytes;
mod snapshot;
mod spare;
mod sys;
mod text;
mod threads;
mod timers;
mod to_stop;
mod views;
mod wasm;
mod wasm_places;
mod wasm_size;
mod watchdog;

pub use control::{LOST_AFTER, STOP_GRACE};
#[doc(hidden)]
pub use counts::{Counts, counts};
#[doc(hidden)]
pub use engine::{Identity, set_up as set_up_v8, v8_identity};
pub use engine::{V8_FLAGS, allow_uncounted_malloc, start as start_v8, v8_version};
pub use error::Error;
pub use file::BytesFile;
#[doc(hidden)]
pub use heap::{heap_has_a_piece, heap_range, heap_sums};
pub use kept_pages::{
    is_looking_after_kept_pages, look_after_kept_pages, look_after_kept_pages_every,
    look_after_the_spare,
};
pub use kept_text::KeptText;
pub use limits::{HEAP_CUSHION, Limits};
pub use lost::Lost;
pub use outcome::GuestError;
#[doc(hidden)]
pub use pages::{javascript_code, javascript_code_reserved};
pub use priority::programs_give_way;
#[doc(hidden)]
pub use process::places;
pub use process::{Part, bound_process};
#[doc(hidden)]
pub use process::{bound_process_at, breaks_after};
pub use program::{Answer, Answered, Input, Program};
#[doc(hidden)]
pub use run::has_its_threads;
pub use run::{Outlet, Run, start, warm_up};
pub use setup::{Setup, prepare};
pub use shared_bytes::{SharedBytes, SharedBytesById, SharedBytesInParts};
pub use snapshot::Snapshot;
#[doc(hidden)]
pub use spare::{has_spare, is_making_a_spare, keep_a_spare_beside};
pub use spare::{keep_a_spare, load_ahead};
pub use text::Text;
#[doc(hidden)]
pub use watchdog::looks;
