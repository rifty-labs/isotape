use std::fmt;
use std::io;

use crate::limits::Limits;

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
    /// The system refused a thread or memory.
    System(&'static str, io::Error),
    /// The bytes given to [`Snapshot::from_state`](crate::Snapshot::from_state) were not stored by
    /// this build of isotape.
    ForeignState,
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
            Error::System(what, error) => write!(f, "the system refused {what}: {error}"),
            Error::ForeignState => f.write_str(
                "the state was not stored by this build of isotape; prepare it again with this one",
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
