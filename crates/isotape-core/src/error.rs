use std::fmt;
use std::io;

use crate::limits::Limits;
use crate::outcome::GuestError;

/// The host's side failed: the program did not run, or its outcome is not known. What a
/// program does by itself is never an `Error`, it is in the message its
/// [`Outlet`](crate::Outlet) gets.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// [`Limits::heap_bytes`] is out of range.
    HeapLimit(usize),
    /// [`Limits::host_calls`] is 0. A call would wait for ever.
    NoHostCalls,
    /// The programs running in this process could need all the memory V8 has for heaps, which
    /// is 4 GiB per process. Each counts with its limit, not with what it uses. Wait until one
    /// ends, lower the limits, or use another process.
    NoHeapLeft { asked: usize, left: usize },
    /// [`Limits::heap_bytes`] is too small to start a program from the snapshot. An empty
    /// program was run with `needed`; add what yours takes.
    ///
    /// [`Snapshot::build`](crate::Snapshot::build) returns it with a `needed` above
    /// [`Limits::MAX_HEAP_BYTES`] if that is too little for any program. Keep less in the
    /// snapshot then.
    SnapshotHeap { needed: usize, limit: usize },
    /// The snapshot holds more bytes in `ArrayBuffer`s than
    /// [`Limits::array_buffer_bytes`] allows. Allow at least `needed`.
    SnapshotBuffers { needed: usize, limit: usize },
    /// The system refused a thread or memory.
    System(&'static str, io::Error),
    /// The source of a snapshot failed.
    SnapshotSource(GuestError),
    /// V8 could not write the snapshot.
    SnapshotNotWritten,
    /// The source of the snapshot defined `SharedArrayBuffer` or `WebAssembly`. V8 adds its own
    /// to every program, next to that one, so a program could get past its limits with it.
    SnapshotReservedName,
    /// An empty program does not run from the snapshot: what the source leaves fails in every
    /// program, or this process has lost a program and starts nothing more, see
    /// [`Outlet::leaving`](crate::Outlet::leaving).
    SnapshotNotProven,
    /// A bug in isotape: a thread of its own failed.
    ThreadPanicked,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::HeapLimit(bytes) => write!(
                f,
                "heap_bytes is {bytes}; set it between {} and {}",
                Limits::MIN_HEAP_BYTES,
                Limits::MAX_HEAP_BYTES
            ),
            Error::NoHostCalls => f.write_str("host_calls is 0; set it to 1 or more"),
            Error::NoHeapLeft { asked, left } => write!(
                f,
                "this program may need {asked} bytes of heap and this process has {left} left \
                 for its programs; wait until one ends, lower heap_bytes, or use another process"
            ),
            Error::SnapshotHeap { needed, .. } if *needed > Limits::MAX_HEAP_BYTES => write!(
                f,
                "no program can start from this snapshot: that takes more heap than the {} bytes \
                 heap_bytes may be; keep less in the snapshot",
                Limits::MAX_HEAP_BYTES
            ),
            Error::SnapshotHeap { needed, limit } => write!(
                f,
                "heap_bytes is {limit} and starting from the snapshot takes {needed}; set it to \
                 that and what the program needs"
            ),
            Error::SnapshotBuffers { needed, limit } => write!(
                f,
                "array_buffer_bytes is {limit} and the ArrayBuffers in the snapshot take \
                 {needed}; set it to at least that"
            ),
            Error::System(what, error) => write!(f, "the system refused {what}: {error}"),
            Error::SnapshotSource(error) => {
                write!(
                    f,
                    "the source of the snapshot failed: {}: {}\n{}",
                    error.name, error.message, error.stack
                )
            }
            Error::SnapshotNotWritten => f.write_str(
                "V8 could not write the snapshot; leave out parts of its source to find the \
                 object it cannot store",
            ),
            Error::SnapshotReservedName => f.write_str(
                "the source of the snapshot defines SharedArrayBuffer or WebAssembly; V8 adds \
                 those to every program itself, so leave the names alone",
            ),
            Error::SnapshotNotProven => f.write_str(
                "an empty program did not run from the snapshot; build it in a new process, and if \
                 that fails too, leave out parts of its source to find what breaks a program",
            ),
            Error::ThreadPanicked => f.write_str(
                "a thread of isotape failed; this is a bug in isotape, please report it with the \
                 program",
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::System(_, error) => Some(error),
            _ => None,
        }
    }
}
