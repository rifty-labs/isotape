use std::cell::{Cell, UnsafeCell};
use std::ffi::{c_char, c_void};
use std::fs::File;
use std::io::{self, Write};
use std::mem::MaybeUninit;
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

/// How much of the low end of a stack [`guard_stack`] closes. The one page that a thread has by
/// default is not enough: a function of V8 with a large frame could step over it, into memory of
/// others.
const CLOSED_BYTES: usize = 256 * 1024;

/// Below the closed part, for the handler: at the end of a stack there is no room for it.
const HANDLER_BYTES: usize = 64 * 1024;

thread_local! {
    /// Where the closed part of this thread's stack begins. 0: it has none.
    static CLOSED: Cell<usize> = const { Cell::new(0) };
}

struct Overflow {
    hand_over: fn(),
    /// What the process did about such a signal before.
    before: libc::sigaction,
}

static OVERFLOW: OnceLock<Overflow> = OnceLock::new();

/// From now on a thread with a [guarded stack](guard_stack) that comes to its end calls `hand_over`
/// and then sleeps for ever, whatever it had begun. Without this the process ends.
///
/// `hand_over` runs in a signal handler. The thread may have been inside `malloc` or hold any lock,
/// so `hand_over` must not allocate and must not take one.
pub(crate) fn catch_overflows(hand_over: fn()) -> io::Result<()> {
    // SAFETY: all zeros is a valid `sigaction`, and both calls get valid ones.
    unsafe {
        let mut before: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(libc::SIGSEGV, std::ptr::null(), &mut before) != 0 {
            return Err(io::Error::last_os_error());
        }
        if OVERFLOW.set(Overflow { hand_over, before }).is_err() {
            return Ok(());
        }
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_fault as *const () as usize;
        action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGSEGV, &action, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

extern "C" fn on_fault(_: libc::c_int, info: *mut libc::siginfo_t, _: *mut c_void) {
    let Some(overflow) = OVERFLOW.get() else {
        return;
    };
    // SAFETY: the kernel passes a valid `info`, and a SIGSEGV has an address in it.
    let address = unsafe { (*info).si_addr() } as usize;
    let closed = CLOSED.get();
    if closed == 0 || !(closed..closed + CLOSED_BYTES).contains(&address) {
        // Not ours. The same instruction runs again, and whoever was there before hears of it.
        // SAFETY: `before` is what `sigaction` gave us.
        unsafe { libc::sigaction(libc::SIGSEGV, &overflow.before, std::ptr::null_mut()) };
        return;
    }
    (overflow.hand_over)();
    loop {
        let long = libc::timespec {
            tv_sec: 1 << 30,
            tv_nsec: 0,
        };
        // SAFETY: `long` is valid, and nobody asks how much is left.
        unsafe { libc::nanosleep(&long, std::ptr::null_mut()) };
    }
}

/// Makes this thread one that [`catch_overflows`] covers.
///
/// The thread must never end: the C library gives its stack to another one then, closed part and
/// all. And its stack must be much larger than what this takes from it.
pub(crate) fn guard_stack() -> io::Result<()> {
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
    assert!(size > 4 * (HANDLER_BYTES + CLOSED_BYTES), "a small stack");
    // The C library's own guard is a page, and some versions count it as part of the stack.
    let handler = low.wrapping_byte_add(4096 - low as usize % 4096);
    let closed = handler.wrapping_byte_add(HANDLER_BYTES);
    // SAFETY: this is the end of our own stack, much deeper than we are, so nothing is there, and
    // it stays there because the thread never ends.
    unsafe {
        if libc::mprotect(closed, CLOSED_BYTES, libc::PROT_NONE) != 0 {
            return Err(io::Error::last_os_error());
        }
        let stack = libc::stack_t {
            ss_sp: handler,
            ss_flags: 0,
            ss_size: HANDLER_BYTES,
        };
        if libc::sigaltstack(&stack, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
        // Whoever started this process may have blocked it. The kernel ends the process then.
        let mut signals = std::mem::zeroed();
        libc::sigemptyset(&mut signals);
        libc::sigaddset(&mut signals, libc::SIGSEGV);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &signals, std::ptr::null_mut());
    }
    CLOSED.set(closed as usize);
    Ok(())
}

/// How far this thread, which has a [guarded stack](guard_stack), is from its end.
#[cfg(test)]
pub(crate) fn stack_left() -> usize {
    let here = 0_u8;
    (&raw const here as usize).saturating_sub(CLOSED.get() + CLOSED_BYTES)
}
