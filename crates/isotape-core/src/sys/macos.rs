use std::ffi::c_void;
use std::io;
use std::ptr::NonNull;

use mach2::kern_return::KERN_SUCCESS;
use mach2::traps::mach_task_self;
use mach2::vm::mach_vm_remap;
use mach2::vm_inherit::VM_INHERIT_NONE;
use mach2::vm_prot::VM_PROT_NONE;
use mach2::vm_statistics::VM_FLAGS_ANYWHERE;

/// Bytes in memory that can be mapped many times. Each mapping sees the original bytes and
/// keeps its own writes.
///
/// macOS maps its shared memory objects only for all to write, and an ordinary file would go to
/// the disk. But the system can map a range of our own memory a second time and copy a page
/// when one of the two writes to it. No file is involved, so there is none that could shrink.
pub(crate) struct SharedMemory {
    original: NonNull<c_void>,
    len: usize,
}

// SAFETY: the original is read-only from the end of `new` to `drop`, and it belongs to this
// object alone. Any thread may read it, map it again or give it back.
unsafe impl Send for SharedMemory {}
// SAFETY: as above.
unsafe impl Sync for SharedMemory {}

impl SharedMemory {
    /// `bytes` must not be empty: the system has no empty mappings.
    pub(crate) fn new(bytes: &[u8]) -> io::Result<Self> {
        // SAFETY: a new mapping at an address the system picks touches no existing memory.
        let start = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                bytes.len(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if start == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let shared = Self {
            original: NonNull::new(start)
                .ok_or_else(|| io::Error::other("mmap returned address 0"))?,
            len: bytes.len(),
        };
        // SAFETY: the new mapping has room for all of `bytes`, and nothing else knows it.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), start.cast(), bytes.len()) };

        // A page nobody has written to since is the same page in every mapping. Read-only, a
        // stray write of ours ends the process instead of changing the bytes for every guest.
        // SAFETY: the whole mapping is ours and no reference to it exists.
        if unsafe { libc::mprotect(start, shared.len, libc::PROT_READ) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(shared)
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// A new private mapping of [`len`](Self::len) bytes. Give it back with
    /// [`unmap`](Self::unmap).
    pub(crate) fn map(&self) -> io::Result<NonNull<c_void>> {
        let mut address = 0;
        let (mut current, mut most) = (VM_PROT_NONE, VM_PROT_NONE);
        // SAFETY: `original` is a mapping of `len` bytes that lives as long as `self`. The new
        // one lies where the system finds room, so it touches no existing memory. The pointers
        // are to locals.
        let code = unsafe {
            mach_vm_remap(
                mach_task_self(),
                &mut address,
                self.len as u64,
                0,
                VM_FLAGS_ANYWHERE,
                mach_task_self(),
                self.original.as_ptr() as u64,
                1, // a private copy, page by page and only on a write
                &mut current,
                &mut most,
                VM_INHERIT_NONE,
            )
        };
        if code != KERN_SUCCESS {
            return Err(io::Error::other(format!(
                "mach_vm_remap failed with code {code}"
            )));
        }
        let start = address as *mut c_void;
        // The new mapping is read-only like the original. Its writes stay its own.
        // SAFETY: the mapping was just made and nothing else knows it.
        if unsafe { libc::mprotect(start, self.len, libc::PROT_READ | libc::PROT_WRITE) } != 0 {
            let error = io::Error::last_os_error();
            // SAFETY: as above.
            unsafe { Self::unmap(start, self.len) };
            return Err(error);
        }
        NonNull::new(start).ok_or_else(|| io::Error::other("mach_vm_remap returned address 0"))
    }

    /// # Safety
    ///
    /// `start` came from [`map`](Self::map) of memory of `len` bytes, and nothing uses the
    /// mapping any more.
    pub(crate) unsafe fn unmap(start: *mut c_void, len: usize) {
        // SAFETY: the caller hands over a whole mapping that is not in use.
        unsafe { libc::munmap(start, len) };
    }
}

impl Drop for SharedMemory {
    fn drop(&mut self) {
        // SAFETY: `original` is the whole mapping made in `new`, and only `self` knows it. The
        // mappings made of it keep their pages.
        unsafe { libc::munmap(self.original.as_ptr(), self.len) };
    }
}

/// Fills `bytes` from the system's random number generator.
pub(crate) fn fill_random(bytes: &mut [u8]) -> io::Result<()> {
    /// The system gives no more at once.
    const MOST: usize = 256;
    for piece in bytes.chunks_mut(MOST) {
        // SAFETY: the pointer and length describe `piece`, which we may write to.
        if unsafe { libc::getentropy(piece.as_mut_ptr().cast(), piece.len()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
