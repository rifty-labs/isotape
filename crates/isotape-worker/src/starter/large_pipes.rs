//! Room for more bytes in the pipes of a worker, for as many workers as macOS can bear.
//!
//! A pair of sockets has room for 8 KiB there. A long input then takes thousands of writes, with the service's event loop
//! between them. More room costs protection: what nobody has read lies in blocks that all sockets of the machine share, those of
//! its network too, and a worker that a program has taken over can fill its pipes and leave them so. So only the first workers
//! get it, and all that these pipes can hold together is a small part of these blocks.

use std::collections::HashSet;
use std::io;
#[cfg(target_os = "macos")]
use std::os::fd::{AsRawFd, BorrowedFd};

/// What may lie unread in a pipe, in bytes. It goes by the socket that is written to; that of the reader changes nothing.
pub const ROOM: libc::c_int = 128 * 1024;

/// The fewest bytes that have a block of 2 KiB to themselves: fewer are still added to the block before.
const LEAST_IN_A_BLOCK: usize = 513;
/// The pipes with such room: the input of a worker, and its output.
const PIPES: usize = 2;
/// In such pipes all workers together can hold one of so many blocks. What fits into their other pipes comes on top, as for every worker.
const PART: usize = 8;

/// Who has them.
pub struct LargePipes {
    most: usize,
    workers: HashSet<u32>,
}

impl LargePipes {
    /// `memory` is what the machine has for all its sockets, in units of 2 KiB (`kern.ipc.nmbclusters`). Nobody gets such pipes if
    /// that is not known.
    pub fn new(memory: io::Result<libc::c_int>) -> Self {
        // A third is kept for larger blocks.
        let blocks = memory.map_or(0, |all| usize::try_from(all).unwrap_or(0) / 3 * 2);
        let of_a_worker = PIPES * (ROOM as usize).div_ceil(LEAST_IN_A_BLOCK);
        Self {
            most: blocks / PART / of_a_worker,
            workers: HashSet::new(),
        }
    }

    /// Whether this worker may have them. It keeps its place until [`Self::closed`].
    pub fn take(&mut self, worker: u32) -> bool {
        self.workers.len() < self.most && self.workers.insert(worker)
    }

    /// Its process has ended, and both ends of each of its pipes are closed: what lay in them is gone.
    pub fn closed(&mut self, worker: u32) {
        self.workers.remove(&worker);
    }
}

/// Makes room for [`ROOM`] bytes in the pipe that this is the writing end of. The system gives less if it allows less
/// (`kern.ipc.maxsockbuf`), and leaves it as it was if it refuses: all goes the same way then, only slower.
#[cfg(target_os = "macos")]
pub fn make_room(writer: BorrowedFd<'_>) {
    let room = ROOM;
    // SAFETY: the socket is open, and `room` is alive and has the size that is given.
    unsafe {
        libc::setsockopt(
            writer.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw const room).cast(),
            size_of_val(&room) as libc::socklen_t,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn they_can_hold_an_eighth_of_the_blocks_together() {
        // Machines with 7, 8, 16, and 32 GiB or more.
        for all in [49_152, 65_536, 131_072, 262_144] {
            let most = LargePipes::new(Ok(all)).most;
            // Counted another way: all pieces of 513 bytes.
            let held = |workers: usize| workers * 2 * (ROOM as usize).div_ceil(513);
            let eighth = all as usize * 2 / 3 / 8;
            assert!(held(most) <= eighth, "{most} of {all}");
            assert!(held(most + 1) > eighth - 1, "{most} of {all}");
            assert!(most > 0);
        }
    }

    #[test]
    fn a_place_is_free_again_only_when_it_was_given_back() {
        let mut pipes = LargePipes::new(Ok(65_536));
        let most = pipes.most as u32;
        assert!((0..most).all(|worker| pipes.take(worker)));
        assert!(!pipes.take(most));
        // One that had none gives none back.
        pipes.closed(most);
        assert!(!pipes.take(most + 1));
        pipes.closed(0);
        pipes.closed(0);
        assert!(pipes.take(most + 2));
        assert!(!pipes.take(most + 3));
    }

    #[test]
    fn nobody_gets_them_if_the_system_does_not_say_what_it_has() {
        for memory in [Err(io::Error::other("no")), Ok(0), Ok(-1), Ok(1000)] {
            assert!(!LargePipes::new(memory).take(1));
        }
    }
}
