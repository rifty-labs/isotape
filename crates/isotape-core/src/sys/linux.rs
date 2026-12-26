use std::cell::UnsafeCell;
use std::ffi::{c_char, c_void};
use std::fs::File;
use std::io::{self, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd};
use std::ptr::NonNull;
use std::time::Duration;

use super::printed;

/// Bytes in memory that can be mapped many times. Each mapping sees the original bytes and
/// keeps its own writes.
pub(crate) struct SharedMemory {
    file: File,
    len: usize,
}

/// [`SharedMemory`] whose bytes are still to come.
pub(crate) struct Filling {
    file: File,
    written: usize,
    len: usize,
}

impl Filling {
    /// Room for `len` bytes. Not 0: the system has no empty mappings.
    pub(crate) fn new(len: usize) -> io::Result<Self> {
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
        let file = unsafe { File::from_raw_fd(fd) };
        Ok(Self {
            file,
            written: 0,
            len,
        })
    }

    /// The next bytes.
    pub(crate) fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.written += bytes.len();
        assert!(
            self.written <= self.len,
            "more bytes than there is room for"
        );
        self.file.write_all(bytes)
    }

    /// All bytes are there.
    pub(crate) fn finish(self) -> io::Result<SharedMemory> {
        assert_eq!(self.written, self.len, "bytes are missing");
        // A file that shrinks under a mapping kills the process on the next read, and one
        // that is written to changes under every guest. Sealed, it can do neither.
        let seals =
            libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE | libc::F_SEAL_SEAL;
        // SAFETY: `file` is an open memfd created with sealing allowed.
        if unsafe { libc::fcntl(self.file.as_raw_fd(), libc::F_ADD_SEALS, seals) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(SharedMemory {
            file: self.file,
            len: self.len,
        })
    }
}

impl SharedMemory {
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

/// Puts a stream in the place of C's `stdout` and `stderr` that hands every text to [`printed::take`].
///
/// # Safety
///
/// No other thread prints through C while this runs.
pub(super) unsafe fn replace_c_streams() {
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
    }

    /// `cookie` is the variable that holds the stream.
    unsafe extern "C" fn write(cookie: *mut c_void, text: *const c_char, length: usize) -> isize {
        // SAFETY: the C library passes `length` bytes that live until we return, and calls this on
        // the thread that prints and has the lock of the stream. `cookie` points to `stdout` or
        // `stderr`, which nobody sets again.
        unsafe {
            let bytes = std::slice::from_raw_parts(text.cast::<u8>(), length);
            printed::take(*cookie.cast::<*mut libc::FILE>(), bytes);
        }
        length as isize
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

/// Wakes a thread from anywhere, a signal handler too.
pub(crate) struct Semaphore(UnsafeCell<MaybeUninit<libc::sem_t>>);

// SAFETY: threads share it only through `sem_post` and `sem_wait`, which are made for that.
unsafe impl Sync for Semaphore {}

impl Semaphore {
    pub(crate) const fn new() -> Self {
        Self(UnsafeCell::new(MaybeUninit::zeroed()))
    }

    /// Comes before every other call, once.
    pub(crate) fn start(&'static self) {
        // SAFETY: the place never moves, and nobody uses it yet.
        unsafe { libc::sem_init(self.0.get().cast(), 0, 0) };
    }

    pub(crate) fn post(&'static self) {
        // SAFETY: `start` came before.
        unsafe { libc::sem_post(self.0.get().cast()) };
    }

    /// May return without a `post`.
    pub(crate) fn wait(&'static self) {
        // SAFETY: `start` came before.
        unsafe { libc::sem_wait(self.0.get().cast()) };
    }
}

/// What the system sends a thread that touches closed memory.
pub(super) const FAULTS: [libc::c_int; 1] = [libc::SIGSEGV];

/// Whether the address of a fault is the one the thread used, for a fault with this `si_code`. For an
/// address that cannot exist, x86 gives 0 and another code: that is no null pointer.
pub(super) fn is_address_real(code: libc::c_int) -> bool {
    // Nothing is mapped there. The crate `libc` does not have it.
    const SEGV_MAPERR: libc::c_int = 1;
    code == SEGV_MAPERR
}

/// The low end of this thread's stack, and its size.
pub(super) fn own_stack() -> io::Result<(*mut c_void, usize)> {
    let check = |error| match error {
        0 => Ok(()),
        error => Err(io::Error::from_raw_os_error(error)),
    };
    let mut low = std::ptr::null_mut();
    let mut size = 0;
    // SAFETY: the attributes are filled by the first call and given back by the last.
    unsafe {
        let mut attributes = std::mem::zeroed();
        check(libc::pthread_getattr_np(
            libc::pthread_self(),
            &mut attributes,
        ))?;
        let got = libc::pthread_attr_getstack(&attributes, &mut low, &mut size);
        libc::pthread_attr_destroy(&mut attributes);
        check(got)?;
    }
    Ok((low, size))
}

/// The nice value of this thread.
pub(crate) fn nice() -> io::Result<i32> {
    // SAFETY: the pointer is to the number of the last error of this thread, which lives as long as that.
    unsafe { *libc::__errno_location() = 0 };
    // SAFETY: takes no pointers. 0 is this thread.
    let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
    let error = io::Error::last_os_error();
    // -1 is also a value.
    if nice == -1 && error.raw_os_error() != Some(0) {
        return Err(error);
    }
    Ok(nice)
}

/// Gives this thread another nice value.
pub(crate) fn set_nice(nice: i32) -> io::Result<()> {
    set_nice_of(0, nice)
}

/// The same for another one of this process.
pub(crate) fn set_nice_of(thread: u32, nice: i32) -> io::Result<()> {
    // SAFETY: takes no pointers.
    match unsafe { libc::setpriority(libc::PRIO_PROCESS, thread, nice) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// The id of this thread.
pub(crate) fn own_thread() -> u32 {
    // Not `libc::gettid`: the C library has it only since glibc 2.30.
    // SAFETY: takes nothing and cannot fail.
    unsafe { libc::syscall(libc::SYS_gettid) as u32 }
}

/// Whether `/proc` counts threads as the calls of this process do, so that [`threads`] are what [`set_nice_of`] takes. Not if it is that of
/// an outer process namespace.
pub(crate) fn has_own_proc() -> io::Result<bool> {
    // As bytes: the name of the process is in it too, which may be no text.
    let status = std::fs::read("/proc/self/status")?;
    let mut lines = status.split(|byte| *byte == b'\n');
    // The number of this process in the namespace of `/proc`, and in each further one down to its own. Not on Linux before 4.1.
    let numbers = lines.find_map(|line| line.strip_prefix(b"NSpid:"));
    let is_own = numbers.is_none_or(|numbers| {
        let numbers = numbers.split(u8::is_ascii_whitespace);
        numbers.filter(|number| !number.is_empty()).count() == 1
    });
    Ok(is_own && threads()?.contains(&own_thread()))
}

/// The ids of the threads of this process, as whoever has mounted `/proc` counts them.
pub(crate) fn threads() -> io::Result<Vec<u32>> {
    let number = |entry: io::Result<std::fs::DirEntry>| {
        let name = entry?.file_name();
        let number = name.to_str().and_then(|name| name.parse().ok());
        number.ok_or_else(|| io::Error::from_raw_os_error(libc::EIO))
    };
    std::fs::read_dir("/proc/self/task")?.map(number).collect()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::FileExt;

    use super::*;

    #[test]
    fn nobody_can_change_shared_memory_once_it_is_filled() {
        let mut filling = Filling::new(3).unwrap();
        filling.append(b"abc").unwrap();
        let memory = filling.finish().unwrap();
        let refused = |result: io::Result<()>| {
            assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EPERM));
        };
        // Over what is there: at the end it would be refused because the file grows.
        refused(memory.file.write_all_at(b"d", 0));
        refused(memory.file.set_len(2));
        refused(memory.file.set_len(4));
    }
}
