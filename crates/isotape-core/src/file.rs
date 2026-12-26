//! A file in memory by which long bytes come from the service, beside the messages.
//!
//! The service writes them into it, and a message names the place. The program gets a copy, which spares the pipe: the
//! system would copy them twice there, and the service would wait for it.

use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::ptr::NonNull;
use std::sync::Arc;

use crate::codec::NoRoom;

/// See `get_in_large_pages`.
#[cfg(any(target_os = "linux", test))]
const LARGE_PAGES_FROM: usize = 4 * 1024 * 1024;
#[cfg(target_os = "linux")]
const PAGE: usize = 4096;

/// The file, seen by this process for reading only. Cheap to clone.
///
/// See [`Input::file`](crate::Input::file).
#[derive(Clone)]
pub struct BytesFile(Arc<Window>);

struct Window(NonNull<u8>);

// SAFETY: it is only read, and only where nobody writes meanwhile, see `BytesFile::copy`. It stays where it is until it is
// dropped.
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

    /// Fills `room` with the bytes at `at`.
    ///
    /// # Safety
    ///
    /// If the place is inside the first [`MOST`](Self::MOST) bytes, the file is so long, and nobody writes there meanwhile.
    pub(crate) unsafe fn copy(
        &self,
        at: usize,
        room: &mut [MaybeUninit<u8>],
    ) -> Result<(), NoRoom> {
        let is_inside = at
            .checked_add(room.len())
            .is_some_and(|end| end <= Self::MOST);
        if !is_inside {
            return Err(NoRoom::UnknownBytes);
        }
        get_in_large_pages(room);
        // SAFETY: the place is inside the window, and the caller promises the rest. `room` is somebody's own memory, and the
        // window is given to nobody.
        unsafe {
            let from = self.0.0.add(at).cast();
            std::ptr::copy_nonoverlapping(from.as_ptr(), room.as_mut_ptr(), room.len());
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

/// The system gives the pages when they are first written to, and zeros each. In pages of 4 KiB that takes longer than the
/// copy, so this asks for pages of 2 MiB.
pub(crate) fn get_in_large_pages(room: &mut [MaybeUninit<u8>]) {
    #[cfg(target_os = "linux")]
    if room.len() >= LARGE_PAGES_FROM {
        // All pages in which some of `room` lies. Else the rest would be a mapping of its own.
        let start = room.as_mut_ptr().map_addr(|at| at & !(PAGE - 1));
        let len = room.as_ptr_range().end.addr() - start.addr();
        // SAFETY: only how the system gives pages changes, not what is in them, also if some of the first or last is somebody else's. A
        // system that refuses gives small ones.
        unsafe { libc::madvise(start.cast(), len, libc::MADV_HUGEPAGE) };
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

    fn copy(file: &BytesFile, at: usize, len: usize) -> Result<Vec<u8>, NoRoom> {
        let mut bytes = Vec::with_capacity(len);
        // SAFETY: the tests here name no place behind the end of a file, and write to none while it is read.
        unsafe { file.copy(at, &mut bytes.spare_capacity_mut()[..len])? };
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
        for (at, len) in [(4096, bytes.len()), (4097, 65_541), (8192, 0)] {
            let start = at - 4096;
            assert!(copy(&mapped, at, len).unwrap() == bytes[start..start + len]);
        }
    }

    #[test]
    fn a_place_outside_is_refused_and_not_read() {
        let (_writer, reader) = file("short");
        let mapped = BytesFile::map(reader.as_fd()).unwrap();
        let most = BytesFile::MOST;
        for (at, len) in [(most, 8), (most - 8, 16), (usize::MAX - 7, 16)] {
            let copied = copy(&mapped, at, len);
            assert!(matches!(copied, Err(NoRoom::UnknownBytes)), "{at} {len}");
        }
    }

    /// As a worker that a program has taken over would try it.
    /// Pages that are advised and others are two mappings for the system, and we count one for the bytes of a buffer: see `mappings`.
    #[cfg(target_os = "linux")]
    #[test]
    fn asking_for_large_pages_divides_no_mapping() {
        for len in [LARGE_PAGES_FROM, LARGE_PAGES_FROM + 1] {
            let all = LARGE_PAGES_FROM + 3 * PAGE;
            let flags = libc::MAP_PRIVATE | libc::MAP_ANON;
            let start = map(all, libc::PROT_NONE, flags, -1).unwrap();
            // As V8's allocator has it: closed pages on both sides, and open what the bytes need.
            // SAFETY: inside the mapping, which is ours and stays until the end.
            let data = unsafe { start.add(PAGE) };
            let open = len.next_multiple_of(PAGE);
            let access = libc::PROT_READ | libc::PROT_WRITE;
            // SAFETY: as above, and nobody looks at it yet.
            let is_open = unsafe { libc::mprotect(data.as_ptr().cast(), open, access) } == 0;
            assert!(is_open);
            // SAFETY: `len` bytes are open there, any byte is a `MaybeUninit`, and nobody else knows them.
            get_in_large_pages(unsafe {
                std::slice::from_raw_parts_mut(data.as_ptr().cast(), len)
            });
            let maps = fs::read_to_string("/proc/self/maps").unwrap();
            let inside = maps.lines().filter(|line| {
                let from = usize::from_str_radix(line.split_once('-').unwrap().0, 16).unwrap();
                (data.addr().get()..data.addr().get() + open).contains(&from)
            });
            assert_eq!(inside.count(), 1, "{len}");
            // SAFETY: ours, whole, and nobody looks at it any more.
            unsafe { libc::munmap(start.as_ptr().cast(), all) };
        }
    }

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
}
