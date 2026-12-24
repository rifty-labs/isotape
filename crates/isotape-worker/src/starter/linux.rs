//! What the starter asks this system about a worker, and about its memory. On Linux nothing yet.

use std::io;
use std::path::Path;
use std::time::Duration;

/// How often it looks how much memory each worker has.
pub const LOOK_EVERY: Duration = Duration::from_millis(250);

/// The bytes a worker may have while the machine is short of memory. None if nobody looks.
pub fn most_memory() -> Option<u64> {
    None
}

/// Whether the system has less memory than it would like.
pub fn is_short_of_memory(_: Option<&Path>) -> io::Result<bool> {
    Err(io::ErrorKind::Unsupported.into())
}

/// The bytes a process has.
pub fn memory_of(_: u32) -> io::Result<u64> {
    Err(io::ErrorKind::Unsupported.into())
}
