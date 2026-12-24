//! What the starter asks this system about a worker. On Linux nothing yet.

use std::time::Duration;

/// How often it looks how much memory each worker has.
pub const LOOK_EVERY: Duration = Duration::from_millis(250);

/// The most bytes a worker may have. None if nobody looks.
pub fn most_memory() -> Option<u64> {
    None
}

/// The bytes a process has. None if it has ended.
pub fn memory_of(_: u32) -> Option<u64> {
    None
}
