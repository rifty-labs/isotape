use std::ffi::{c_char, c_void};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::ptr::NonNull;
use std::sync::OnceLock;
use std::time::Duration;

/// Bytes in memory that can be mapped many times. Each mapping sees the original bytes and
/// keeps its own writes.
pub(crate) struct SharedMemory {
    file: File,
    len: usize,
}

impl SharedMemory {
    /// `bytes` must not be empty: the system has no empty mappings.
    pub(crate) fn new(bytes: &[u8]) -> io::Result<Self> {
        // SAFETY: the name is a valid C string; the call has no other requirement.
        let fd = unsafe {
            libc::memfd_create(
                c"isotape-shared".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just opened and nothing else owns it.
        let mut file = unsafe { File::from_raw_fd(fd) };
        file.write_all(bytes)?;

        // A file that shrinks under a mapping kills the process on the next read, and one
        // that is written to changes under every guest. Sealed, it can do neither.
        let seals =
            libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE | libc::F_SEAL_SEAL;
        // SAFETY: `file` is an open memfd created with sealing allowed.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            file,
            len: bytes.len(),
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// A new private mapping of [`len`](Self::len) bytes. Give it back with
    /// [`unmap`](Self::unmap).
    pub(crate) fn map(&self) -> io::Result<NonNull<c_void>> {
        // SAFETY: a new mapping at an address the system picks touches no existing memory.
        let start = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                self.len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE,
                self.file.as_raw_fd(),
                0,
            )
        };
        if start == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        NonNull::new(start).ok_or_else(|| io::Error::other("mmap returned address 0"))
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

/// Fills `bytes` from the system's random number generator.
pub(crate) fn fill_random(mut bytes: &mut [u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        // SAFETY: the pointer and length describe `bytes`, which we may write to.
        let got = unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) };
        match usize::try_from(got) {
            Ok(got) => bytes = &mut bytes[got..],
            Err(_) => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
    Ok(())
}

/// The processor time of one thread, for any thread to read.
#[derive(Clone, Copy)]
pub(crate) struct ThreadClock(libc::clockid_t);

impl ThreadClock {
    pub(crate) fn of_this_thread() -> Self {
        let mut clock = 0;
        // SAFETY: this thread exists, and `clock` is ours to write.
        let refused = unsafe { libc::pthread_getcpuclockid(libc::pthread_self(), &mut clock) };
        assert_eq!(refused, 0, "Linux has a clock for each thread");
        Self(clock)
    }

    /// Zero when the thread is gone.
    pub(crate) fn now(self) -> Duration {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `time` is ours to write. The clock of a thread that is gone is an error.
        if unsafe { libc::clock_gettime(self.0, &mut time) } != 0 {
            return Duration::ZERO;
        }
        Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
    }
}

/// What becomes of a thread of C code that printed something.
pub(crate) enum Printer {
    GoesOn,
    IsLost,
}

struct Reader {
    printed: fn(&[u8]) -> Printer,
    lose: fn() -> !,
}

static READER: OnceLock<Reader> = OnceLock::new();

/// Gives everything that C code in this process prints to its `stdout` and `stderr` to `printed`
/// and to nobody else. If the thread that prints is lost, it goes on with `lose`. Rust's own `print` and `eprint` go to the descriptors and are not affected.
///
/// # Safety
///
/// No other thread prints through C while this runs.
pub(crate) unsafe fn take_c_output(printed: fn(&[u8]) -> Printer, lose: fn() -> !) {
    #[repr(C)]
    struct Functions {
        read: Option<unsafe extern "C" fn(*mut c_void, *mut c_char, usize) -> isize>,
        write: Option<unsafe extern "C" fn(*mut c_void, *const c_char, usize) -> isize>,
        seek: Option<unsafe extern "C" fn(*mut c_void, *mut i64, i32) -> i32>,
        close: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
    }
    unsafe extern "C" {
        static mut stdout: *mut libc::FILE;
        static mut stderr: *mut libc::FILE;
        fn fopencookie(
            cookie: *mut c_void,
            mode: *const c_char,
            functions: Functions,
        ) -> *mut libc::FILE;
        fn funlockfile(stream: *mut libc::FILE);
    }

    /// `cookie` is the variable that holds the stream.
    unsafe extern "C" fn write(cookie: *mut c_void, text: *const c_char, length: usize) -> isize {
        // SAFETY: the C library passes `length` bytes that live until we return.
        let bytes = unsafe { std::slice::from_raw_parts(text.cast::<u8>(), length) };
        if let Some(reader) = READER.get()
            && matches!((reader.printed)(bytes), Printer::IsLost)
        {
            // The function that prints holds the lock of the stream on this thread and will never
            // give it back. Without this no other thread could say anything any more.
            // SAFETY: `cookie` points to `stdout` or `stderr`, which nobody sets again. This
            // thread has the lock, and nothing here uses the stream afterwards.
            unsafe { funlockfile(*cookie.cast::<*mut libc::FILE>()) };
            (reader.lose)();
        }
        length as isize
    }

    if READER.set(Reader { printed, lose }).is_err() {
        return;
    }
    for variable in [&raw mut stdout, &raw mut stderr] {
        let functions = Functions {
            read: None,
            write: Some(write),
            seek: None,
            close: None,
        };
        // SAFETY: the C library copies the functions, and the cookie is a variable that lives as
        // long as the process. Nobody else prints, says the caller, so nobody reads the variable
        // while it is set. The new stream has no buffer, so nothing printed waits in it.
        unsafe {
            let stream = fopencookie(variable.cast(), c"w".as_ptr(), functions);
            assert!(!stream.is_null(), "no memory for a stream");
            libc::setvbuf(stream, std::ptr::null_mut(), libc::_IONBF, 0);
            *variable = stream;
        }
    }
}
