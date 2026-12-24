//! A file in memory by which long bytes come from the service, beside the messages.
//!
//! The service writes them into it, and a message names the place. The program gets a copy, which spares the pipe: the
//! system would copy them twice there, and the service would wait for it.

use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering, fence};

use crate::codec::NoRoom;

/// Bytes are copied in pieces of this size, and before the next one the run may have been stopped.
const PIECE: usize = 1024 * 1024;
/// See `get_in_large_pages`.
#[cfg(any(target_os = "linux", test))]
const LARGE_PAGES_FROM: usize = 4 * 1024 * 1024;
#[cfg(target_os = "linux")]
const PAGE: usize = 4096;
const WORD: usize = size_of::<u64>();

/// The file, seen by this process for reading only. Cheap to clone.
///
/// See [`Input::file`](crate::Input::file).
#[derive(Clone)]
pub struct BytesFile(Arc<Window>);

struct Window(NonNull<u8>);

// SAFETY: it is only read, in a way that allows others to write meanwhile, and stays where it is until it is dropped.
unsafe impl Send for Window {}
// SAFETY: as above.
unsafe impl Sync for Window {}

impl BytesFile {
    /// What of the file can be seen, however long it is.
    pub const MOST: usize = 256 * 1024 * 1024;

    /// Maps the first [`MOST`](Self::MOST) bytes. The file may be shorter, and grow later. `file` can be closed after this.
    ///
    /// # Errors
    ///
    /// Those of the system, and [`io::ErrorKind::InvalidInput`] if `file` is open for writing: whoever takes this process
    /// over could make the mapping writable then.
    pub fn map(file: BorrowedFd<'_>) -> io::Result<Self> {
        // SAFETY: the descriptor is open, and this only asks.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if flags & libc::O_ACCMODE != libc::O_RDONLY {
            let why = "the file is open for writing, and not only for reading";
            return Err(io::Error::new(io::ErrorKind::InvalidInput, why));
        }
        let start = map(
            Self::MOST,
            libc::PROT_READ,
            libc::MAP_SHARED,
            file.as_raw_fd(),
        )?;
        Ok(Self(Arc::new(Window(start))))
    }

    /// Fills `room` with the bytes at `at`. They are the ones that were meant only if the run goes on after that. So if
    /// `go_on` says no, what is in `room` must not be read.
    pub(crate) fn copy(
        &self,
        at: usize,
        room: &mut [MaybeUninit<u8>],
        go_on: impl Fn() -> Result<(), NoRoom>,
    ) -> Result<(), NoRoom> {
        let is_inside = at
            .checked_add(room.len())
            .is_some_and(|end| end <= Self::MOST);
        if !is_inside || !at.is_multiple_of(WORD) {
            return Err(NoRoom::UnknownBytes);
        }
        get_in_large_pages(room);
        for (i, piece) in room.chunks_mut(PIECE).enumerate() {
            // SAFETY: the piece is inside the window, whose start is that of a page, so it begins at a multiple of 8. The
            // caller of `Input::file` has promised that the file is long enough.
            unsafe { copy_piece(self.0.0.add(at + i * PIECE), piece) };
            // The place may be another run's by now, if this one was stopped and its thread is late. The order tells:
            // the run is stopped (1), then its end is said (2), then the service reads that and writes the new bytes (3).
            // If the loads above have read one of these, 1 came before them; the fence keeps the look at 1, in `go_on`,
            // behind them, so it finds the run stopped, and the caller drops the bytes.
            fence(Ordering::Acquire);
            go_on()?;
        }
        Ok(())
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: the mapping is this object's, whole, and nobody looks at it without the object.
        unsafe { libc::munmap(self.0.as_ptr().cast(), BytesFile::MOST) };
    }
}

/// Reads word by word, each at once. The service, another process, may write to the place at the same time: then the words
/// are old or new ones, and no more than that. An ordinary copy must not be used where that can be.
///
/// # Safety
///
/// `from` is the start of as many bytes to read as `to` has, at a multiple of 8.
unsafe fn copy_piece(from: NonNull<u8>, to: &mut [MaybeUninit<u8>]) {
    let (len, to) = (to.len(), to.as_mut_ptr().cast::<u8>());
    let words = len / WORD;
    let (words_from, words_to) = (from.as_ptr().cast::<u64>(), to.cast::<u64>());
    // With plain pointers: this is as fast as with slices, and in a build for tests many times faster.
    for i in 0..words {
        // SAFETY: both places are inside, and the caller promises that the one to read is aligned. A load of this size works
        // in memory that is only readable.
        unsafe {
            let word = AtomicU64::from_ptr(words_from.add(i)).load(Ordering::Relaxed);
            words_to.add(i).write_unaligned(word);
        }
    }
    for i in words * WORD..len {
        // SAFETY: as above.
        unsafe {
            let byte = AtomicU8::from_ptr(from.as_ptr().add(i)).load(Ordering::Relaxed);
            to.add(i).write(byte);
        }
    }
}

/// The system gives the pages when they are first written to, and zeros each. In pages of 4 KiB that takes longer than the
/// copy, so this asks for pages of 2 MiB.
pub(crate) fn get_in_large_pages(room: &mut [MaybeUninit<u8>]) {
    #[cfg(target_os = "linux")]
    if room.len() >= LARGE_PAGES_FROM {
        let skipped = room.as_ptr().align_offset(PAGE);
        let len = (room.len() - skipped) & !(PAGE - 1);
        // SAFETY: the pages are inside `room`, and their content stays. A system that refuses gives small ones.
        unsafe {
            let start = room.as_mut_ptr().add(skipped);
            libc::madvise(start.cast(), len, libc::MADV_HUGEPAGE);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = room;
}

fn map(len: usize, access: i32, flags: i32, file: i32) -> io::Result<NonNull<u8>> {
    // SAFETY: a new mapping at an address the system picks touches no existing memory.
    let start = unsafe { libc::mmap(std::ptr::null_mut(), len, access, flags, file, 0) };
    if start == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    NonNull::new(start.cast()).ok_or_else(|| io::Error::other("mmap returned address 0"))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs::{self, File, OpenOptions};
    use std::os::fd::AsFd;
    use std::os::unix::fs::FileExt;

    use super::*;

    /// One of this test's own, that has no name any more. To write, and to read only.
    fn file(name: &str) -> (File, File) {
        let path = std::env::temp_dir().join(format!("isotape-{name}-{}", std::process::id()));
        let mut options = OpenOptions::new();
        let writer = options.read(true).write(true).create_new(true).open(&path);
        let files = (writer.unwrap(), File::open(&path).unwrap());
        fs::remove_file(path).unwrap();
        files
    }

    fn copy(
        file: &BytesFile,
        at: usize,
        len: usize,
        go_on: impl Fn() -> Result<(), NoRoom>,
    ) -> Result<Vec<u8>, NoRoom> {
        let mut bytes = Vec::with_capacity(len);
        file.copy(at, &mut bytes.spare_capacity_mut()[..len], go_on)?;
        // SAFETY: `copy` has written them all.
        unsafe { bytes.set_len(len) };
        Ok(bytes)
    }

    #[test]
    fn copies_what_was_written_before_and_after_it_was_mapped() {
        let (writer, reader) = file("grows");
        let mapped = BytesFile::map(reader.as_fd()).unwrap();
        drop(reader);
        let bytes: Vec<u8> = (0..LARGE_PAGES_FROM + 13)
            .map(|i| (i % 251) as u8)
            .collect();
        writer.write_all_at(&bytes, 4096).unwrap();
        for (at, len) in [(4096, bytes.len()), (4096, 65_541), (4096 + PIECE, 0)] {
            let start = at - 4096;
            assert!(copy(&mapped, at, len, || Ok(())).unwrap() == bytes[start..start + len]);
        }
    }

    #[test]
    fn a_place_outside_is_refused_and_not_read() {
        let (_writer, reader) = file("short");
        let mapped = BytesFile::map(reader.as_fd()).unwrap();
        let most = BytesFile::MOST;
        for (at, len) in [(most, 8), (most - 8, 16), (usize::MAX - 7, 16), (4, 8)] {
            let copied = copy(&mapped, at, len, || panic!("something was read"));
            assert!(matches!(copied, Err(NoRoom::UnknownBytes)), "{at} {len}");
        }
    }

    /// As a worker that a program has taken over would try it.
    #[test]
    fn nobody_can_write_by_what_the_worker_has() {
        let (writer, reader) = file("read-only");
        writer.set_len(4096).unwrap();
        let refused = BytesFile::map(writer.as_fd()).err().unwrap();
        assert_eq!(refused.kind(), io::ErrorKind::InvalidInput);

        let mapped = BytesFile::map(reader.as_fd()).unwrap();
        let start = mapped.0.0.as_ptr().cast();
        let access = libc::PROT_READ | libc::PROT_WRITE;
        // SAFETY: nobody else uses the mapping, and if this were allowed, nothing would write to it.
        let done = unsafe { libc::mprotect(start, BytesFile::MOST, access) };
        let error = io::Error::last_os_error();
        assert_eq!((done, error.raw_os_error()), (-1, Some(libc::EACCES)));
        let shared = map(4096, access, libc::MAP_SHARED, reader.as_raw_fd());
        assert_eq!(shared.unwrap_err().raw_os_error(), Some(libc::EACCES));
        assert!(reader.write_at(b"x", 0).is_err() && reader.set_len(0).is_err());
    }

    /// Whatever is written there while the look goes on has not been read before it. If the look came first, a run that is
    /// stopped behind it would get the bytes of another.
    #[test]
    fn the_look_comes_after_the_bytes_it_is_about() {
        let (writer, reader) = file("order");
        let mapped = BytesFile::map(reader.as_fd()).unwrap();
        writer.write_all_at(&vec![1; 3 * PIECE], 0).unwrap();
        let looks = Cell::new(0);
        let copied = copy(&mapped, 0, 3 * PIECE, || {
            let piece = looks.replace(looks.get() + 1) * PIECE;
            writer.write_all_at(&vec![2; PIECE], piece as u64).unwrap();
            Ok(())
        });
        assert!(copied.unwrap().iter().all(|&byte| byte == 1));
        assert_eq!(looks.get(), 3);
    }

    /// The service has read the end of a run whose thread is late, and given its place to another.
    #[test]
    fn bytes_that_came_after_the_run_was_stopped_are_dropped() {
        let (writer, reader) = file("late");
        let mapped = BytesFile::map(reader.as_fd()).unwrap();
        let len = 3 * PIECE;
        writer.write_all_at(&vec![1; len], 0).unwrap();
        for stopped_in in 0..3 {
            let pieces = Cell::new(0);
            let copied = copy(&mapped, 0, len, || {
                if pieces.replace(pieces.get() + 1) == stopped_in {
                    return Err(NoRoom::Heap);
                }
                Ok(())
            });
            assert!(matches!(copied, Err(NoRoom::Heap)));
            assert_eq!(pieces.get(), stopped_in + 1, "it went on after the stop");
        }
    }
}
