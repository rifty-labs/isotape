use std::cell::Cell;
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
use crate::process::Known;

/// Bytes in memory that can be mapped many times. Each mapping sees the original bytes and
/// keeps its own writes.
///
/// macOS maps its shared memory objects only for all to write, and an ordinary file would go to
/// the disk. But the system can map a range of our own memory a second time and copy a page
/// when one of the two writes to it. No file is involved, so there is none that could shrink.
pub(crate) struct SharedMemory {
    original: NonNull<c_void>,
    len: usize,
    /// The system counts it as memory of this process, unlike a file in memory on Linux.
    _known: Known,
}

// SAFETY: the original is read-only from the end of `Filling::finish` to `drop`, and it belongs to this
// object alone. Any thread may read it, map it again or give it back.
unsafe impl Send for SharedMemory {}
// SAFETY: as above.
unsafe impl Sync for SharedMemory {}

/// [`SharedMemory`] whose bytes are still to come.
pub(crate) struct Filling {
    /// Still writable, and nothing else knows it.
    shared: SharedMemory,
    written: usize,
}

impl Filling {
    /// Room for `len` bytes. Not 0: the system has no empty mappings.
    pub(crate) fn new(len: usize) -> io::Result<Self> {
        // SAFETY: a new mapping at an address the system picks touches no existing memory.
        let start = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if start == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let original =
            NonNull::new(start).ok_or_else(|| io::Error::other("mmap returned address 0"))?;
        Ok(Self {
            shared: SharedMemory {
                original,
                len,
                _known: Known::new(len),
            },
            written: 0,
        })
    }

    /// The next bytes.
    pub(crate) fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        assert!(
            bytes.len() <= self.shared.len - self.written,
            "more bytes than there is room for"
        );
        // SAFETY: the mapping has room for `bytes` behind the `written` ones, as was just checked. It
        // is writable until `finish`, and nothing else knows it, `bytes` included.
        unsafe {
            let end = self.shared.original.as_ptr().cast::<u8>().add(self.written);
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), end, bytes.len());
        }
        self.written += bytes.len();
        Ok(())
    }

    /// All bytes are there.
    pub(crate) fn finish(self) -> io::Result<SharedMemory> {
        assert_eq!(self.written, self.shared.len, "bytes are missing");
        let start = self.shared.original.as_ptr();
        // A page nobody has written to since is the same page in every mapping. Read-only, a
        // stray write of ours ends the process instead of changing the bytes for every guest.
        // SAFETY: the whole mapping is ours and no reference to it exists.
        if unsafe { libc::mprotect(start, self.shared.len, libc::PROT_READ) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(self.shared)
    }
}

impl SharedMemory {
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
        // SAFETY: `original` is the whole mapping made in `Filling::new`, and only `self` knows it. The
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

/// The C library puts a text together in a buffer of this size, `BUFSIZ`. It hands on full buffers,
/// one or several at once, and what is left when the text is complete. So a piece that is a multiple
/// of this size may have more behind it.
const PIECE: usize = 1024;

/// Whether `piece` begins a text. Has to see every piece that is printed on this thread.
///
/// A program must not choose where a text begins, and what stands in the middle of a long one may be
/// its words. The text after one that fills its last piece counts as more of it: V8's word is missed
/// then, and the process ends as V8 wants it.
fn begins_a_text(piece: &[u8]) -> bool {
    thread_local! {
        static MORE_COMES: Cell<bool> = const { Cell::new(false) };
    }
    !MORE_COMES.replace(piece.len().is_multiple_of(PIECE))
}

/// Puts a stream in the place of C's `stdout` and `stderr` that hands every text to [`printed::take`],
/// only its beginning if it is longer than a [`PIECE`].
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
            let piece = std::slice::from_raw_parts(text.cast::<u8>(), length as usize);
            if begins_a_text(piece) {
                printed::take(*cookie.cast::<*mut libc::FILE>(), piece);
            }
        }
        length
    }

    for (variable, number) in [(&raw mut __stdoutp, 1), (&raw mut __stderrp, 2)] {
        // SAFETY: the cookie is a variable that lives as long as the process. Nobody else prints,
        // says the caller, so nobody reads the variable while it is set.
        unsafe { *variable = stream(variable.cast(), write, number) };
    }
}

/// A stream that keeps nothing and hands what is printed to `write`, a text of less than a [`PIECE`]
/// in one go.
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

/// Whether the address of a fault is the one the thread used. On Apple silicon it always is. The code says
/// nothing: every SIGSEGV has the same one there, `SEGV_ACCERR`.
pub(super) fn is_address_real(_: c_int) -> bool {
    true
}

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
    fn a_printed_text_comes_together_and_only_its_beginning_counts() {
        /// Whether it began a text, and what came.
        static PIECES: Mutex<Vec<(bool, Vec<u8>)>> = Mutex::new(Vec::new());
        unsafe extern "C" fn write(_: *mut c_void, text: *const c_char, length: c_int) -> c_int {
            // SAFETY: the C library passes `length` bytes.
            let piece = unsafe { std::slice::from_raw_parts(text.cast::<u8>(), length as usize) };
            let begins = begins_a_text(piece);
            PIECES.lock().unwrap().push((begins, piece.to_vec()));
            length
        }
        // "Fatal" stands at the beginning of the second piece and of the last one.
        let long = [
            &[b'x'; PIECE - 2][..],
            b"Fatal",
            &[b'y'; 2 * PIECE - 5],
            b"Fatal\0",
        ]
        .concat();
        // SAFETY: `write` does not look at the cookie. The texts fit their formats.
        unsafe {
            let stream = stream(std::ptr::null_mut(), write, 2);
            let (a, b) = (c"a".as_ptr(), c"b".as_ptr());
            libc::fprintf(stream, c"%s:%d: %s\n".as_ptr(), a, 7, b);
            libc::fprintf(stream, c"%s:%s".as_ptr(), a, long.as_ptr());
            libc::fprintf(stream, c"\n#\n# ".as_ptr());
        }
        let pieces = PIECES.lock().unwrap();
        let sizes: Vec<_> = pieces.iter().map(|(at, piece)| (at, piece.len())).collect();
        let mut texts: Vec<Vec<u8>> = Vec::new();
        for (begins, piece) in pieces.iter() {
            match texts.last_mut() {
                Some(text) if !begins => text.extend(piece),
                _ => texts.push(piece.clone()),
            }
        }
        let long = [b"a:", &long[..long.len() - 1]].concat();
        assert!(texts == [&b"a:7: b\n"[..], &long, b"\n#\n# "], "{sizes:?}");
        let words = pieces
            .iter()
            .filter(|(_, piece)| piece.starts_with(b"Fatal"));
        assert_eq!(words.count(), 2, "the test does not test it: {sizes:?}");
    }
}
