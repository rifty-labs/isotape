//! Locks a worker process down, for good, before it runs its first hostile program.
//!
//! V8 has exploitable bugs several times a year, and whoever uses one owns the process V8 runs
//! in. [`lock_down`] makes sure that such a process still cannot open a file or a network
//! connection, start a program, or read or signal another process. What it can do is compute,
//! ask for memory, start threads, and use the descriptors it was left with.
//!
//! It needs no root, no capability and no user namespace, and works inside a container with
//! Docker's default settings. Linux on x64 only, for now; elsewhere it fails with
//! [`Unavailable::Platform`].
//!
//! ```standalone_crate,ignore-darwin
//! use std::io::{Write, stderr, stdin, stdout};
//! use std::os::fd::AsFd;
//!
//! // Before anything starts a thread or opens a file:
//! let (input, output, errors) = (stdin(), stdout(), stderr());
//! // SAFETY: this program uses no other descriptor that it was started with.
//! let closed = unsafe {
//!     isotape_sandbox::close_inherited(&[input.as_fd(), output.as_fd(), errors.as_fd()])
//! };
//! // Start everything that needs files. Then, on the main thread:
//! // SAFETY: this program uses no environment from here on.
//! let locked = closed.and_then(|closed| unsafe { isotape_sandbox::lock_down(closed) });
//! if let Err(unavailable) = locked {
//!     // Never go on without the lock: say why, and end.
//!     eprintln!("{unavailable}");
//!     std::process::exit(1);
//! }
//! // Now hostile programs may come. `std::fs::File::open` would end this process.
//! writeln!(stdout(), "ready")?;
//! # Ok::<(), std::io::Error>(())
//! ```
//!
//! # When to call it
//!
//! In this order:
//!
//! 1. Call [`close_inherited`], while the main thread is the only one. V8's threads open files
//!    when they start, and may close them only after the lock.
//! 2. Make sure that no signal mask blocks SIGSYS. A program inherits the mask of whoever
//!    starts it, and a thread that of the thread that made it. Under a blocked SIGSYS a call
//!    that would be reported, or answered with an error, ends the process without a word.
//!    [`lock_down`] can unblock it for its own thread only.
//! 3. Give V8 a source of random numbers, `v8::V8::set_entropy_source` with `getrandom` behind
//!    it. By default V8 opens `/dev/urandom` for every new isolate. The sandbox forbids that,
//!    and V8 on its own would take the clock instead and say nothing.
//! 4. Start V8: platform and `v8::V8::initialize`. Its threads may run already; the lock
//!    covers them. Isolates and more threads can be made later.
//! 5. Read what has to come from disk, such as a stored snapshot. Close what you open: the lock
//!    does not, and an owned process could go on using it.
//! 6. Call [`lock_down`], on the main thread.
//! 7. Only now tell the service that the worker is ready. The service sends no guest code
//!    before that. So no guest byte is there before the lock, and the service was alive when
//!    the lock tied the worker to it.
//!
//! Until the lock, do not let anything into the process that works without system calls of its
//! own or beside the common table of descriptors. The lock cannot see it, and an owned process
//! could go on using it:
//!
//! - an io_uring: the kernel may take orders from its memory and open files for it;
//! - a file opened for writing and mapped shared, even if only for reading: `mprotect` makes
//!   the memory writable later, and the file with it. Map a stored snapshot private, or open it
//!   for reading only;
//! - a thread with a table of descriptors of its own (`unshare(CLONE_FILES)`).
//!
//! After the lock, read and write kept descriptors with `Read::read` and `Write::write`.
//! `File::metadata`, and `File::read_to_end` which calls it, ask in a way that is forbidden.
//!
//! If it fails, tell the service the text of [`Unavailable`] and end the process. Part of the
//! lock may be in place by then, and it cannot be taken off.
//!
//! # What the lock consists of
//!
//! - **A filter on system calls** (seccomp) over all threads, present and future. It is a list
//!   of what is allowed, made by running V8 under it, with arguments checked where one call
//!   can do harmless and harmful things. `src/linux/filter.rs` has the list and the reasons.
//! - **Descriptors**: all that the process was started with are closed but those in `keep`. A descriptor that is kept is a gift:
//!   whatever reading and writing do with it, an owned process can do. Keep pipes or sockets
//!   made for this worker, and not the service's own log file or terminal.
//! - **The environment** is overwritten in memory, where it may hold the service's secrets.
//!   Copies made before, for example by `std::env::var`, are not found: start the worker with
//!   an empty environment as well.
//! - **Other processes of the same user** can no longer read the memory of this one, and it
//!   leaves no core dump. Root still can.
//! - **The end of the service** ends the worker, also one that is owned and does not look at
//!   its pipe. The kernel ties it to the *thread* that started the worker: a service that
//!   starts one from a Node worker thread loses it with that thread.
//!
//! Landlock, the other thing an ordinary process can put on itself, restricts opening files,
//! connecting and signalling. The filter allows none of these at all, so Landlock would add
//! nothing but a newer kernel.
//!
//! # What an owned process can still do
//!
//! - Run machine code of its own: V8 needs memory it can write and then execute, so an owned
//!   process has it too.
//! - Use processor time and memory without a limit. Ending it is the service's part.
//! - Learn whether a process with a given number exists, on which processors it may run and in
//!   which scheduling class. The C library asks the kernel these about its own threads, by a
//!   number that a filter cannot tell from another one.
//! - Attack the kernel through the calls that are left, and use processor side channels.
//!
//! # What a forbidden call does
//!
//! It ends the process by SIGSYS and writes one line to stderr:
//!
//! ```text
//! isotape: the worker process ends: it made the system call openat (number 257), which the
//! sandbox forbids; path /dev/urandom; arguments 0xffffffffffffff9c ...
//! ```
//!
//! An honest V8 makes no such call. If a new version of V8, the C library or the kernel brings
//! one, an error code could turn into a quiet loss, as with the random numbers above; the line
//! says what to add to the list. An attacker may replace the signal handler and go on, but the
//! kernel has refused the call before the handler runs.
//!
//! There are three exceptions. They get an error code, because an honest library asks and does
//! well without: `clone3` (the C library then uses `clone`), the question whether a descriptor
//! is a terminal, and opening one of the few files listed in `src/linux/report.rs`, such as the
//! number of processors. And one gets its answer: `fstat`, which the C library in versions 2.33
//! to 2.36 asks for by a call that could also look at any file.
//!
//! The C library blocks all signals while it starts a program or a thread. A forbidden call in
//! there ends the process without the line. So does one of the exceptions, but for `clone3`.
//!
//! # What it costs
//!
//! [`close_inherited`] reads one file to learn how many threads and how many places for descriptors
//! there are, and closes with one system call for each gap between the kept descriptors, so with one
//! if stdin, stdout and stderr are kept. Linux before 5.9 cannot close many at once: there it is one
//! for each place in the table, which is as large as that of the service.
//!
//! The lock is 11 system calls: 2 to know the thread, 2 settings, 3 to find the environment, 2 to
//! report forbidden calls, 2 for the filter. After that the kernel runs the filter before each
//! system call. Calling JavaScript makes none.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "linux/mod.rs"]
mod system;

use std::fmt;
use std::io;
use std::os::fd::BorrowedFd;

/// The descriptors that this process inherited are closed. Only [`close_inherited`] makes one, and
/// [`lock_down`] takes it.
#[derive(Debug)]
pub struct Closed(());

/// Closes every descriptor but those in `keep`. This comes first, while the process has one thread:
/// a number that is closed under another thread may mean a new file by the time that thread closes
/// it, and then somebody reads what is for somebody else.
///
/// Keep stderr (2), or nobody will learn which call was forbidden.
///
/// Where isotape has no sandbox this does nothing, and [`lock_down`] says so.
///
/// # Errors
///
/// [`Unavailable`], as for [`lock_down`].
///
/// # Safety
///
/// From the call on, nothing in this process uses a descriptor that was open and is not in `keep`,
/// not even to close it.
pub unsafe fn close_inherited(keep: &[BorrowedFd<'_>]) -> Result<Closed, Unavailable> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    // SAFETY: the contract is the same.
    unsafe {
        system::close_inherited(keep)?
    };
    let _ = keep;
    Ok(Closed(()))
}

/// Locks this process, with all its threads, until it ends. What was opened since
/// [`close_inherited`] stays open. The [crate's documentation](crate) says when to call it.
///
/// # Errors
///
/// [`Unavailable`] says what the system lacks. The process must not run hostile code then. It
/// may be locked in part, so the only thing left to do is to pass on the text and end.
///
/// # Safety
///
/// From the call on, nothing in this process uses the environment as it was, or a pointer into it
/// (`getenv`). Reading variables stays possible and finds none.
///
/// Nothing reads or changes the environment on another thread during the call.
///
/// The process has no io_uring, no shared mapping of a file that was opened for writing, and no
/// thread with its own table of descriptors. The lock would not cover them; see "When to call
/// it" in the [crate's documentation](crate).
pub unsafe fn lock_down(closed: Closed) -> Result<(), Unavailable> {
    let Closed(()) = closed;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    // SAFETY: the contract is the same.
    return unsafe { system::lock_down() };
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    Err(Unavailable::Platform)
}

/// Locks the process that starts workers, until it ends, and every process it starts. It runs no guest
/// code, so this is a second wall behind careful reading of its orders. It can no longer
///
/// - use the network: it has the sockets it was given, and makes pairs that are connected to each other, but none for
///   datagrams;
/// - open a file for writing, or make, change, move or remove one by its name;
/// - trace another process of the same user, read or write its memory by the calls for that, or send it a signal
///   other than SIGKILL and SIGABRT;
/// - mount anything, enter another namespace, or become another user.
///
/// Such a call fails with an error. `src/linux/filter.rs` has the list. It names what is refused, so a call nobody
/// thought of is allowed. Known to stay open: it can start programs and read files, because the start of a worker is
/// just that. Files show other processes of the same user too, with their environment, which may hold secrets of the
/// service. And it can change how much processor time those get.
///
/// A worker inherits this and locks itself further with [`lock_down`]. From then on the kernel goes through both
/// filters before each system call of the worker. The environment and the memory of this process are treated as there.
/// The end of its parent does not end it: its orders say when it has to.
///
/// # Errors
///
/// As [`lock_down`].
///
/// # Safety
///
/// As [`lock_down`].
pub unsafe fn lock_starter(closed: Closed) -> Result<(), Unavailable> {
    let Closed(()) = closed;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    // SAFETY: the contract is the same.
    return unsafe { system::lock_starter() };
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    Err(Unavailable::Platform)
}

/// Why the process could not be locked down. The text says what the system lacks and what to
/// do; it is meant for the `ISOTAPE_SANDBOX_UNAVAILABLE` error of the API.
#[derive(Debug)]
#[non_exhaustive]
pub enum Unavailable {
    /// There is no sandbox for this operating system and processor yet.
    Platform,
    /// [`close_inherited`] was called when the process had more threads than one.
    NotAlone,
    /// [`lock_down`] was called on a thread other than the first one.
    NotMainThread,
    /// `/proc/self` cannot be read, so descriptors and environment cannot be found.
    Proc(io::Error),
    /// The system refused one of the settings that go with the filter.
    Setting {
        what: &'static str,
        error: io::Error,
    },
    /// The system refused the filter on system calls.
    Filter(io::Error),
    /// This thread has a filter of its own, so the process cannot get one for all threads.
    Thread(u32),
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the sandbox for the worker process is not available: ")?;
        match self {
            Self::Platform => f.write_str(
                "isotape has none for this system yet, only for Linux on x64. Run it there",
            ),
            Self::NotAlone => f.write_str(
                "the descriptors the worker inherited have to be closed before it starts a \
                 thread. This is a mistake in isotape, please report it",
            ),
            Self::NotMainThread => f.write_str(
                "it has to be set up on the main thread of the worker. This is a mistake in \
                 isotape, please report it",
            ),
            Self::Proc(error) => write!(
                f,
                "/proc/self could not be read ({error}). Mount /proc where this service runs"
            ),
            Self::Setting { what, error } => write!(
                f,
                "the system refused {what} ({error}). If this service runs in a container or \
                 under a filter on system calls (seccomp), allow it there"
            ),
            Self::Filter(error) => write!(
                f,
                "the system refused a filter on system calls ({error}). It needs a Linux \
                 kernel with seccomp filters (CONFIG_SECCOMP_FILTER), and a container that \
                 allows the call `seccomp`, as Docker does by default"
            ),
            Self::Thread(id) => write!(
                f,
                "thread {id} of the worker has a filter on system calls of its own. This is a \
                 mistake in isotape, please report it"
            ),
        }
    }
}

impl std::error::Error for Unavailable {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Proc(error) | Self::Setting { error, .. } | Self::Filter(error) => Some(error),
            Self::Platform | Self::NotAlone | Self::NotMainThread | Self::Thread(_) => None,
        }
    }
}
