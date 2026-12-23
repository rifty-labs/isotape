use std::ffi::{c_char, c_int, c_short, c_void};
use std::io;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use mach2::kern_return::{KERN_SUCCESS, kern_return_t};
use mach2::mach_types::semaphore_t;
use mach2::semaphore::semaphore_create;
use mach2::sync_policy::SYNC_POLICY_FIFO;
use mach2::traps::mach_task_self;
use mach2::vm::mach_vm_remap;
use mach2::vm_inherit::VM_INHERIT_NONE;
use mach2::vm_prot::VM_PROT_NONE;
use mach2::vm_statistics::VM_FLAGS_ANYWHERE;

use super::printed;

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

/// The processor time of one thread, for any thread to read. Holds the name the system's kernel has
/// for the thread in this process.
#[derive(Clone, Copy)]
pub(crate) struct ThreadClock(libc::mach_port_t);

impl ThreadClock {
    pub(crate) fn of_this_thread() -> Self {
        // SAFETY: this thread exists. The name belongs to the C library and is not ours to give back.
        Self(unsafe { libc::pthread_mach_thread_np(libc::pthread_self()) })
    }

    /// Zero when the thread is gone.
    pub(crate) fn now(self) -> Duration {
        // SAFETY: a struct of numbers.
        let mut info: libc::thread_basic_info = unsafe { std::mem::zeroed() };
        let mut len = libc::THREAD_BASIC_INFO_COUNT;
        // SAFETY: `info` has room for the `len` numbers of this kind of answer. The name of a thread
        // that is gone is an error.
        let code = unsafe {
            libc::thread_info(
                self.0,
                libc::THREAD_BASIC_INFO as u32,
                (&raw mut info).cast(),
                &mut len,
            )
        };
        if code != KERN_SUCCESS {
            return Duration::ZERO;
        }
        [info.user_time, info.system_time]
            .map(|time| Duration::new(time.seconds as u64, time.microseconds as u32 * 1000))
            .into_iter()
            .sum()
    }
}

type Write = unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> c_int;

/// Puts a stream in the place of C's `stdout` and `stderr` that hands every text to [`printed::take`].
///
/// # Safety
///
/// No other thread prints through C while this runs.
pub(super) unsafe fn replace_c_streams() {
    unsafe extern "C" {
        // C programs know them as `stdout` and `stderr`.
        static mut __stdoutp: *mut libc::FILE;
        static mut __stderrp: *mut libc::FILE;
    }

    /// `cookie` is the variable that holds the stream.
    unsafe extern "C" fn write(cookie: *mut c_void, text: *const c_char, length: c_int) -> c_int {
        // SAFETY: the C library passes `length` bytes that live until we return, and calls this on
        // the thread that prints and has the lock of the stream. `cookie` points to `__stdoutp` or
        // `__stderrp`, which nobody sets again.
        unsafe {
            let bytes = std::slice::from_raw_parts(text.cast::<u8>(), length as usize);
            printed::take(*cookie.cast::<*mut libc::FILE>(), bytes);
        }
        length
    }

    for (variable, number) in [(&raw mut __stdoutp, 1), (&raw mut __stderrp, 2)] {
        // SAFETY: the cookie is a variable that lives as long as the process. Nobody else prints,
        // says the caller, so nobody reads the variable while it is set.
        unsafe { *variable = stream(variable.cast(), write, number) };
    }
}

/// A stream without a buffer that hands what is printed to `write`, a text of up to 1024 bytes in
/// one piece.
///
/// # Safety
///
/// `write` may be called with `cookie` for as long as the stream is there.
unsafe fn stream(cookie: *mut c_void, write: Write, number: c_short) -> *mut libc::FILE {
    unsafe extern "C" {
        fn funopen(
            cookie: *const c_void,
            read: Option<unsafe extern "C" fn(*mut c_void, *mut c_char, c_int) -> c_int>,
            write: Option<Write>,
            seek: Option<unsafe extern "C" fn(*mut c_void, i64, c_int) -> i64>,
            close: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
        ) -> *mut libc::FILE;
    }
    /// How `struct __sFILE` begins in <stdio.h>. Programs have its size and fields compiled in, so
    /// macOS cannot change them.
    #[repr(C)]
    struct Stream {
        next: *mut u8,
        left_to_read: c_int,
        left_to_write: c_int,
        flags: c_short,
        number: c_short,
    }
    // SAFETY: the caller answers for `cookie` and `write`. The stream is new and nobody else has it.
    unsafe {
        let stream = funopen(cookie, None, Some(write), None, None);
        assert!(!stream.is_null(), "no memory for a stream");
        libc::setvbuf(stream, std::ptr::null_mut(), libc::_IONBF, 0);
        // `printf` puts a text together before it writes it only if the stream has the number of a
        // descriptor. Otherwise each `%s` comes by itself. Nothing is written to that descriptor:
        // only `write` could.
        (*stream.cast::<Stream>()).number = number;
        stream
    }
}

/// Wakes a thread from anywhere, a signal handler too. macOS has no `sem_init`.
pub(crate) struct Semaphore(AtomicU32);

// `mach2` declares both with a pointer to the semaphore, but they take the semaphore itself.
unsafe extern "C" {
    fn semaphore_signal(semaphore: semaphore_t) -> kern_return_t;
    fn semaphore_wait(semaphore: semaphore_t) -> kern_return_t;
}

impl Semaphore {
    pub(crate) const fn new() -> Self {
        Self(AtomicU32::new(0))
    }

    /// Comes before every other call, once.
    pub(crate) fn start(&'static self) {
        let mut semaphore = 0;
        // SAFETY: the pointer is to a local. Nobody ever gives the semaphore back.
        let code =
            unsafe { semaphore_create(mach_task_self(), &mut semaphore, SYNC_POLICY_FIFO, 0) };
        assert_eq!(code, KERN_SUCCESS, "the system refused a semaphore");
        self.0.store(semaphore, Ordering::Release);
    }

    /// One call to the kernel, nothing else.
    pub(crate) fn post(&'static self) {
        // SAFETY: `start` came before.
        unsafe { semaphore_signal(self.0.load(Ordering::Acquire)) };
    }

    /// May return without a `post`.
    pub(crate) fn wait(&'static self) {
        // SAFETY: `start` came before.
        unsafe { semaphore_wait(self.0.load(Ordering::Acquire)) };
    }
}

/// What the system sends a thread that touches closed memory: SIGBUS if something is mapped there,
/// as in the closed part of a stack, SIGSEGV if nothing is.
pub(super) const FAULTS: [c_int; 2] = [libc::SIGBUS, libc::SIGSEGV];

/// The low end of this thread's stack, and its size.
pub(super) fn own_stack() -> io::Result<(*mut c_void, usize)> {
    // SAFETY: both only ask, about a thread that exists.
    let (high, size) = unsafe {
        let thread = libc::pthread_self();
        (
            libc::pthread_get_stackaddr_np(thread),
            libc::pthread_get_stacksize_np(thread),
        )
    };
    Ok((high.wrapping_byte_sub(size), size))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[test]
    fn a_printed_text_comes_in_one_piece() {
        static PIECES: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
        unsafe extern "C" fn write(_: *mut c_void, text: *const c_char, length: c_int) -> c_int {
            // SAFETY: the C library passes `length` bytes.
            let bytes = unsafe { std::slice::from_raw_parts(text.cast::<u8>(), length as usize) };
            PIECES.lock().unwrap().push(bytes.to_vec());
            length
        }
        // SAFETY: `write` does not look at the cookie. The texts fit their formats.
        unsafe {
            let stream = stream(std::ptr::null_mut(), write, 2);
            libc::fprintf(
                stream,
                c"%s:%d: %s\n".as_ptr(),
                c"a".as_ptr(),
                7,
                c"b".as_ptr(),
            );
            libc::fprintf(stream, c"\n#\n# ".as_ptr());
        }
        let pieces = PIECES.lock().unwrap();
        assert_eq!(*pieces, [&b"a:7: b\n"[..], b"\n#\n# "]);
    }
}
