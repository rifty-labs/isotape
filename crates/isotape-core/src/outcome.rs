//! What a run ends in.

use std::fmt;

/// Everything the host gets back from one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub outcome: Outcome,
    pub output: Output,
    /// V8 could not stop this program cleanly. Its thread and its memory may stay taken until
    /// the process ends, and the thread may be busy. Other programs go on, but replace the
    /// process when it suits you.
    ///
    /// Two kinds of program do this: one that fills the heap inside a single call of V8's own
    /// code, such as `Array.from({ length: 2 ** 30 })` or `JSON.parse` of a very long text,
    /// and one that is busy in such calls for longer than [`STOP_GRACE`](crate::STOP_GRACE):
    /// a long one, such as `[].indexOf.call({ length: 2 ** 53 }, 1)`, or a loop of short ones,
    /// such as `while (true) bytes.fill(1)`. V8 looks for the stop only after many turns of a
    /// loop, so that thread does end, but maybe minutes later. Just below the heap limit a loop
    /// of very short calls can be enough, such as `while (true) new Array(3000).fill(1.5)`,
    /// since V8 collects garbage so often there.
    ///
    /// If they add up, [`Error::NoHeapLeft`](crate::Error::NoHeapLeft) is what comes next.
    pub leaked: bool,
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The program finished. The text is what `JSON.stringify` gives for its result, or
    /// `None` where JSON has no text for it (`undefined`, a function, a symbol).
    Value(Option<String>),
    /// The program failed by itself.
    Error(GuestError),
    /// The program was stopped because it reached a limit.
    Limit(Limit),
}

/// The limit a run was stopped at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    /// [`Limits::heap_bytes`](crate::Limits::heap_bytes).
    Heap,
    /// [`Limits::wall_time`](crate::Limits::wall_time).
    WallTime,
    /// [`Limits::result_bytes`](crate::Limits::result_bytes).
    ResultSize,
    /// The process could not get more memory from the system while this program ran. This
    /// program is not necessarily the one that used it up.
    ProcessMemory,
}

impl Limit {
    /// A fixed name, for logs and for the worker's output.
    pub fn name(self) -> &'static str {
        match self {
            Limit::Heap => "heap",
            Limit::WallTime => "wall-time",
            Limit::ResultSize => "result-size",
            Limit::ProcessMemory => "process-memory",
        }
    }
}

/// An error the program did not catch.
///
/// It is read without running guest code: getters, `toString` and Proxy traps on the thrown
/// value are not called.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestError {
    pub kind: GuestErrorKind,
    /// For example `TypeError: x is not a function`. Cut at 8192 UTF-16 units.
    pub message: String,
    /// One `at function (file:line:column)` per line, innermost first. Empty if V8 has none.
    /// The outermost lines are left out if it gets longer than 8192 bytes.
    pub stack: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestErrorKind {
    /// The source is not valid JavaScript.
    Syntax,
    /// The program threw, or the promise it returned was rejected.
    Thrown,
    /// Some other promise was rejected and nothing handled it.
    UnhandledRejection,
    /// The program returned a promise that nothing is left to settle. Only timers and promise
    /// jobs count: a program that waits with `Atomics.waitAsync` ends in this too, because
    /// nothing here wakes such a wait yet: <https://github.com/rifty-labs/isotape/issues/12>.
    NeverSettles,
}

impl GuestErrorKind {
    /// A fixed name, for logs and for the worker's output.
    pub fn name(self) -> &'static str {
        match self {
            GuestErrorKind::Syntax => "syntax",
            GuestErrorKind::Thrown => "thrown",
            GuestErrorKind::UnhandledRejection => "unhandled-rejection",
            GuestErrorKind::NeverSettles => "never-settles",
        }
    }
}

impl fmt::Display for GuestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)?;
        if !self.stack.is_empty() {
            write!(f, "\n{}", self.stack)?;
        }
        Ok(())
    }
}

/// What the program wrote with `isotape.write`, kept whatever the outcome.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// The program wrote more than [`Limits::output_bytes`](crate::Limits::output_bytes);
    /// the rest was dropped.
    pub truncated: bool,
}
