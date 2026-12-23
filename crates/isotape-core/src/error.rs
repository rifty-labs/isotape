use std::fmt;
use std::io;

use crate::limits::Limits;
use crate::outcome::GuestError;

/// The host's side failed: the program did not run, or its outcome is not known. What a
/// program does by itself is never an `Error`, it is an [`Outcome`](crate::Outcome).
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// [`Limits::heap_bytes`] is out of range.
    HeapLimit(usize),
    /// The programs running in this process could need all the memory V8 has for heaps, which
    /// is 4 GiB per process. Each counts with its limit, not with what it uses. Wait until one
    /// ends, lower the limits, or use another process.
    NoHeapLeft { asked: usize, left: usize },
    /// The snapshot holds more bytes in `ArrayBuffer`s than
    /// [`Limits::array_buffer_bytes`] allows. Allow at least `needed`.
    SnapshotBuffers { needed: usize, limit: usize },
    /// The system refused a thread or memory.
    System(&'static str, io::Error),
    /// The source of a snapshot failed.
    SnapshotSource(GuestError),
    /// V8 could not write the snapshot.
    SnapshotNotWritten,
    /// No program could start from the snapshot.
    SnapshotNotLoaded,
    /// A bug in isotape: the thread of the run ended without a report.
    RunThreadPanicked,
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
            Error::NoHeapLeft { asked, left } => write!(
                f,
                "this program may need {asked} bytes of heap and this process has {left} left \
                 for its programs; wait until one ends, lower heap_bytes, or use another process"
            ),
            Error::SnapshotBuffers { needed, limit } => write!(
                f,
                "array_buffer_bytes is {limit} and the ArrayBuffers in the snapshot take \
                 {needed}; set it to at least that"
            ),
            Error::System(what, error) => write!(f, "the system refused {what}: {error}"),
            Error::SnapshotSource(error) => {
                write!(f, "the source of the snapshot failed: {error}")
            }
            Error::SnapshotNotWritten => f.write_str(
                "V8 could not write the snapshot; leave out parts of its source to find the \
                 object it cannot store",
            ),
            Error::SnapshotNotLoaded => f.write_str(
                "no program could start from the snapshot, because its source defines \
                 SharedArrayBuffer or WebAssembly as something that cannot be replaced; leave \
                 those names alone",
            ),
            Error::RunThreadPanicked => f.write_str(
                "the thread that ran the program ended without a report; this is a bug in \
                 isotape, please report it with the program",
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
