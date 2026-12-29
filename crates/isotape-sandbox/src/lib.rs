//! Locks a worker process down, for good, before it runs its first hostile program.
//!
//! V8 has exploitable bugs several times a year, and whoever uses one owns the process V8 runs
//! in. [`lock_down`] makes sure that such a process still cannot open a file or a network
//! connection, start a program, read the memory of another process or signal one. What it can do is
//! compute, ask for memory, start threads, and use the descriptors it was left with.
//!
//! Linux on x64 and macOS on Apple silicon, for now; elsewhere it fails with
//! [`Unavailable::Platform`]. It needs no root. On Linux it needs no capability and no user namespace
//! either, and works inside a container with Docker's default settings. macOS is the weaker one of
//! the two, see [below](#macos).
//!
//! ```standalone_crate,ignore-x86_64-apple,ignore-aarch64-unknown-linux
//! use std::io::{Write, stderr, stdin, stdout};
//! use std::os::fd::AsFd;
//!
//! // Before anything starts a thread or opens a file:
//! let (input, output, errors) = (stdin(), stdout(), stderr());
//! // SAFETY: this program uses no other descriptor that it was started with, and nothing has looked
//! // at the environment.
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
//! 1. Call [`close_inherited`], first of all, while the main thread is the only one. V8's threads
//!    open files when they start, and may close them only after the lock.
//! 2. Make sure that no signal mask blocks SIGSYS. A program inherits the mask of whoever
//!    starts it, and a thread that of the thread that made it. Under a blocked SIGSYS a call
//!    that would be reported, or answered with an error, ends the process without a word.
//!    [`lock_down`] can unblock it for its own thread only. macOS does not use SIGSYS. There [`close_inherited`]
//!    unblocks the signals of faults: a thread whose fault is blocked repeats it for ever.
//! 3. Give V8 a source of random numbers, `v8::V8::set_entropy_source` with `getrandom` behind
//!    it. By default V8 opens `/dev/urandom` for every new isolate. The sandbox forbids that,
//!    and V8 on its own would take the clock instead and say nothing. On macOS it asks the C library,
//!    which works under the lock, and needs no other source.
//! 4. Start V8: platform and `v8::V8::initialize`. Its threads may run already; the lock
//!    covers them. Isolates and more threads can be made later.
//! 5. Read what has to come from disk, such as a stored snapshot. Close what you open: the lock
//!    does not, but for sockets on macOS, and an owned process could go on using it.
//! 6. Call [`lock_down`], on the main thread.
//! 7. Only now greet the service, and read from it only after that. Guest code it has sent already waits
//!    in the pipe, so no guest byte is in the process before the lock. If the greeting cannot be written,
//!    end: the service is gone, and on Linux perhaps since before the lock tied the worker to it.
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
//! This and the next three parts are about Linux; [macOS](#macos) has its own.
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
//! - Read what the kernel says about this process in `/proc/self/status`: its memory, user, groups and settings,
//!   the number of its starter, and how many signals wait for all processes of this user. The worker watches its memory by that.
//!   It stays one file: `pread64` works for that number only. A process that closes it can have the number for memory of its own instead,
//!   which it can read anyway.
//! - Learn whether a process with a given number exists, on which processors it may run and in
//!   which scheduling class. The C library asks the kernel these about its own threads, by a
//!   number that a filter cannot tell from another one. So two owned processes can signal to each other: one starts and
//!   ends threads, the other looks which numbers there are.
//! - Wake a thread of another process that waits at an address of a file both have in memory, by the end of a thread of
//!   its own. It cannot wait there itself, so two locked processes hear nothing of each other by this.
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
//! number of processors. And two get their answer: `fstat`, which the C library in versions 2.33
//! to 2.36 asks for by a call that could also look at any file; and threads that wait for each other without a time
//! limit, or wake each other, in a way (`futex` without the private flag) that would also reach other processes.
//! The answer to these goes no further than this process. Joining a thread waits like that, and so notices its end up
//! to a millisecond late. A signal may come as late. A thread that has begun to wait like that before the lock is not
//! woken by another one after it: let none do so.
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
//! The lock is 14 system calls: 3 to open the file with the memory of the process and to try it, 2 to know the
//! thread, 2 settings, 3 to find the environment, 2 to report forbidden calls, 2 for the filter. After that the kernel runs the filter before each
//! system call. Calling JavaScript makes none.
//!
//! # gVisor
//!
//! gVisor (`runsc`) runs a container on a kernel of its own that stands in for Linux. Seen there with release-20261228.0: the
//! same filter, the same end by SIGSYS, and other processes cannot read the memory of this one. One before December 2026 does not
//! say what [`OwnMemory`] needs, and the lock fails. Two things come another way:
//!
//! - **Where the environment is**: `/proc/self/stat` says 0 there. So each program that uses this crate notes the place before `main`, by
//!   the list of variables that the kernel gave it. That is used only where the kernel says 0. Needs glibc, as isotape does.
//!   A library that the system loads with the program runs before that. If it has changed a variable by the functions of the C library, the
//!   place is not known, and the lock fails. What it has written straight into the memory can go unnoticed. Then a part of the
//!   environment can stay there. And if it has written over the end of the last text, or has moved all texts together with the last argument, other
//!   memory is erased. So if a library that you do not know is loaded with it, do not start a program that uses this crate with secrets in its
//!   environment. isotape itself gives its processes `TZ` and `LC_ALL` only.
//! - **What the process has**: `VmRSS` and `VmSwap`. That is more than on Linux and never less in what we tried: shared memory counts too, and
//!   pieces of 2 MiB as a whole.
//!
//! [`in_gvisor`] says whether this process is in one.
//!
//! # macOS
//!
//! macOS has no filter that a process writes for itself, but a sandbox with rules by name,
//! `sandbox_init`. Browsers stand on it. Apple calls it deprecated, does not document its language and does
//! not support rules of others, so a new version of macOS may break it. That is why the lock is tried out:
//!
//! - in the process itself, by [`lock_down`] before it returns: a socket has to be refused; a new thread has to be able to
//!   sleep, and to handle a fault. **That may hang** where macOS has changed. Whoever starts this process has to wait for
//!   its word with a time limit and end it then;
//! - in three processes that lock themselves in the same way, by `check`, which exists only on macOS. A system call, a call to
//!   the kernel's Mach part and a message to it have to be refused, and the kernel has to end the process for it. **Do not use a
//!   locked process before `check` has said once that all is well**: [`lock_down`] cannot know it.
//!
//! macOS 15.8 is the oldest version it accepts.
//!
//! The lock consists of
//!
//! - **the rules**, `src/macos/profile.sb`. They allow what V8 and the worker were seen to need, by the
//!   number of the system call and the name of the kernel's routine, and refuse the rest;
//! - **rights to send messages** to services of the system. A process has some from its start, and the
//!   rules do not take them. [`close_inherited`] gives them back, and [`lock_down`] fails if one is there;
//! - **descriptors and the environment**, as on Linux. One variable stays: `TZ=UTC`;
//! - **no core dump**. The system's crash reporter still writes its report, with registers and stacks, but none
//!   about the three processes of `check`.
//!
//! What an owned process can do there and not on Linux:
//!
//! - **It can outlive the process that started it.** Nothing on macOS ties the two. So whoever starts it has to
//!   end it: isotape's starter does, as long as nobody kills that one too.
//! - It can load libraries of the system, whose code every process has in memory anyway.
//! - It can wait at an address of a file that another process has in memory too, such as a library of the system, and
//!   be woken by that one. The rules cannot refuse it. So two owned processes can signal to each other.
//! - It can list the groups of processes of the whole system (coalitions): a number, a kind and how many
//!   processes are in each. The kernel does not ask the rules about this.
//!
//! It fails with [`Unavailable::Profile`] inside any other sandbox, even one that allows everything.
//!
//! A forbidden call ends the process by SIGKILL and without a line: the kernel does it. The log of the system
//! has the call, and docs/api.md the command that asks it. Some acts only get an error, because
//! the call itself is needed or macOS does not ask about it by its number: a signal to another process,
//! a question about another process. For a process that does not exist `kill` answers just that.
//! `sendto` gets an error, too: the C library complains to the system's log by it. So does `socket`: the lock
//! is tried out by it.
//!
//! Do not drop a kept descriptor: in a debug build Rust's standard library then asks whether it is open,
//! by a call that is forbidden.
//!
//! It costs once per process. [`close_inherited`]: one question for the number of threads, one for the
//! open descriptors and one call to close each that is not kept, and two lists of the rights, with a few
//! calls for each. The lock: making the rules, a list of the open descriptors, one connection to the
//! system's log, a list of the rights again, one thread. After that the kernel looks at its rules before
//! each system call. `check` costs four short processes, once for all that are started later.
//!
//! To make the rules takes several milliseconds, far more than all the rest. So whoever starts many processes makes them
//! once (`Rules`) and sends them to each, which locks itself by `lock_down_by`. Both exist only on macOS.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod line;

/// Only on macOS, where the lock has to be tried out in processes of their own.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use system::{Act, NotShown, Rules, check, try_out};

/// For the tests of `check`.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[doc(hidden)]
pub use system::{do_and_tell, end_within};

#[cfg_attr(
    all(target_os = "linux", target_arch = "x86_64"),
    path = "linux/mod.rs"
)]
#[cfg_attr(
    all(target_os = "macos", target_arch = "aarch64"),
    path = "macos/mod.rs"
)]
#[cfg_attr(
    not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    )),
    path = "none.rs"
)]
mod system;

use std::fmt;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};

/// The descriptors that this process inherited are closed. Only [`close_inherited`] makes one, and
/// [`lock_down`] takes it.
#[derive(Debug)]
pub struct Closed {
    kept: Vec<RawFd>,
}

/// Closes every descriptor but those in `keep`. This comes first, while the process has one thread:
/// a number that is closed under another thread may mean a new file by the time that thread closes
/// it, and then somebody reads what is for somebody else.
///
/// Keep stderr (2), or nobody will learn which call was forbidden.
///
/// On macOS it also gives back the rights to talk to services of the system, which every process is
/// started with. Libraries that want such a service later (notifications, users, network names) get an
/// error or, once the lock is on, may end the process by a forbidden call. A crash reporter that the
/// service has set for itself and its programs hears nothing of this process any more. And it fixes the time
/// zone to UTC, and makes sure that the signals of faults are neither blocked nor ignored.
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
/// not even to close it. Nothing uses a pointer into the environment that is older than the call.
pub unsafe fn close_inherited(keep: &[BorrowedFd<'_>]) -> Result<Closed, Unavailable> {
    // SAFETY: the contract is the same.
    unsafe {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        system::close_inherited(keep, system::Crashes::ToldToNobody)?;
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        system::close_inherited(keep)?;
    }
    Ok(Closed {
        kept: keep.iter().map(AsRawFd::as_raw_fd).collect(),
    })
}

/// Whether this process runs in gVisor, by the name that the system gives itself (`uname`): it ends with `-gvisor` since April 2026. An older
/// one is not noticed. One system call, and none that a locked process may make: ask before.
///
/// Some of what Linux offers can be called there and does nothing: priorities, limits of memory groups, and who ends first when no
/// memory is left. So who relies on that has to ask here.
///
/// ```
/// if isotape_sandbox::in_gvisor() {
///     eprintln!("programs do not give way to the service here");
/// }
/// ```
#[must_use]
pub fn in_gvisor() -> bool {
    system::in_gvisor()
}

/// How much memory this process has. A locked process cannot ask for that in the usual ways, so
/// [`lock_down`] gives one of these.
///
/// ```standalone_crate,ignore-x86_64-apple,ignore-aarch64-unknown-linux
/// # use std::io::{stderr, stdin, stdout};
/// # use std::os::fd::AsFd;
/// # let (input, output, errors) = (stdin(), stdout(), stderr());
/// # // SAFETY: this program uses no other descriptor, and nothing has looked at the environment.
/// # let closed = unsafe {
/// #     isotape_sandbox::close_inherited(&[input.as_fd(), output.as_fd(), errors.as_fd()])
/// # };
/// # // SAFETY: this program uses no environment from here on.
/// # let locked = closed.and_then(|closed| unsafe { isotape_sandbox::lock_down(closed) });
/// let mut memory = locked.expect("a sandbox");
/// let before = memory.held()?;
/// let bytes = vec![1_u8; 64 << 20];
/// assert!(memory.held()? > before, "{} bytes", bytes.len());
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Debug)]
pub struct OwnMemory(system::OwnMemory);

impl OwnMemory {
    /// Bytes that nobody else has: neither the pages of program files count nor memory that is shared. On Linux
    /// it is `RssAnon`, `VmSwap` and `VmPTE` of `/proc/self/status` ([other lines](crate#gvisor) in gVisor), on macOS what the system calls the
    /// footprint. One system call.
    ///
    /// # Errors
    ///
    /// The system does not answer, or not with these figures. [`lock_down`] has asked once, so that says that
    /// something has broken since.
    pub fn held(&mut self) -> io::Result<u64> {
        self.0.held()
    }
}

/// Locks this process, with all its threads, until it ends. What was opened since
/// [`close_inherited`] stays open, but for sockets on macOS. The [crate's documentation](crate) says
/// when to call it.
///
/// # Errors
///
/// [`Unavailable`] says what the system lacks. The process must not run hostile code then. It
/// may be locked in part, so the only thing left to do is to pass on the text and end.
///
/// # Safety
///
/// From the call on, nothing in this process uses the environment as it was, or a pointer into it
/// (`getenv`). Reading variables stays possible and finds none, on macOS only `TZ=UTC`.
///
/// Nothing reads or changes the environment on another thread during the call. On macOS nothing uses a socket
/// that was opened since [`close_inherited`], not even to close it: the call closes them. The descriptors that
/// were kept are still open: another socket with the number of one would stay open.
///
/// The process has no io_uring, no shared mapping of a file that was opened for writing, and no
/// thread with its own table of descriptors. The lock would not cover them; see "When to call
/// it" in the [crate's documentation](crate).
pub unsafe fn lock_down(closed: Closed) -> Result<OwnMemory, Unavailable> {
    // SAFETY: the contract is the same.
    unsafe { system::lock_down(&closed.kept) }.map(OwnMemory)
}

/// [`lock_down`] with [`Rules`] that were made before. Only on macOS, where making them takes several milliseconds. What is
/// forbidden is the same.
///
/// **Do not use the locked process before [`check`] has said once that all is well, and with the same rules**: give it those that
/// the workers get, not some that it makes itself. What it shows for some rules says nothing about others, and this function
/// cannot know whether the kernel goes by them.
///
/// ```standalone_crate,ignore-x86_64-apple,ignore-linux
/// use std::io::{stderr, stdin, stdout};
/// use std::os::fd::AsFd;
///
/// use isotape_sandbox::{Rules, close_inherited, lock_down_by};
///
/// let (input, output, errors) = (stdin(), stdout(), stderr());
/// // SAFETY: this program uses no other descriptor that it was started with, and nothing has looked
/// // at the environment.
/// let closed = unsafe { close_inherited(&[input.as_fd(), output.as_fd(), errors.as_fd()]) }?;
/// // Another process does this once, and sends them to each that it starts.
/// let mut sent = Vec::new();
/// Rules::make().send(&mut sent)?;
///
/// let rules = Rules::receive(&sent[..])?;
/// // SAFETY: this program uses no environment from here on.
/// unsafe { lock_down_by(closed, &rules) }?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// # Errors
///
/// As [`lock_down`].
///
/// # Safety
///
/// As [`lock_down`].
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub unsafe fn lock_down_by(closed: Closed, rules: &Rules) -> Result<OwnMemory, Unavailable> {
    // SAFETY: the contract is the same.
    unsafe { system::lock_down_by(&closed.kept, rules) }.map(OwnMemory)
}

/// Locks the process that starts workers, until it ends, and every process it starts. It runs no guest
/// code, so this is a second wall behind careful reading of its orders. An error is now the answer to
///
/// - the calls that make or connect a socket, but for pairs connected to each other, and of those none for datagrams;
/// - those for an io_uring: through its memory the system would take orders for what is refused here;
/// - opening a file for writing, and the calls that make, change, move or remove one by its name;
/// - the calls that trace another process, read or write its memory, take its descriptors or change its limits, and
///   those that send it a signal, but for SIGKILL and SIGABRT;
/// - the calls for shared memory, semaphores and message queues with a key, and for message queues with a name. Shared
///   memory with a name is a file, which it can open for reading if it is there;
/// - the calls for the keys that the kernel keeps for a user, and `userfaultfd`;
/// - the calls for mounting, other namespaces and other users;
/// - those by which root loads code into the kernel or starts another one, restarts the machine, or changes its clock, its
///   name, its log, swap, accounting, quotas and access to devices by port.
///
/// `src/linux/filter.rs` has the list. It names what is refused, so this is a promise about these calls and not about
/// what else leads to the same. Known to stay open: it can start programs and read files, because the start of a
/// worker is just that. Files show other processes of the same user too, with their environment and, where the system
/// allows it, their memory: also those of the service. Through `ioctl` it can have the system send others a signal
/// about a descriptor. And it can change how much processor time they get.
///
/// A worker inherits this and locks itself further with [`lock_down`]. From then on the kernel goes through both
/// filters before each system call of the worker. The environment and the memory of this process are treated as there.
/// The end of its parent does not end it: its orders say when it has to.
///
/// **On macOS none of this list is refused.** What a process starts there inherits its sandbox and cannot put on
/// another one, so a worker could not lock itself any more. Only the environment is erased, and there is no core dump.
///
/// ```standalone_crate,ignore-darwin,ignore-aarch64-unknown-linux
/// use std::io::{stderr, stdin, stdout};
/// use std::os::fd::AsFd;
/// use std::process::Command;
///
/// let (input, output, errors) = (stdin(), stdout(), stderr());
/// // SAFETY: this program uses no other descriptor that it was started with, and nothing has looked
/// // at the environment.
/// let closed = unsafe {
///     isotape_sandbox::close_inherited(&[input.as_fd(), output.as_fd(), errors.as_fd()])
/// };
/// // SAFETY: this program uses no environment from here on.
/// let locked = closed.and_then(|closed| unsafe { isotape_sandbox::lock_starter(closed) });
/// if let Err(unavailable) = locked {
///     eprintln!("{unavailable}");
///     std::process::exit(1);
/// }
/// // It can start programs, but neither it nor they can listen on the network.
/// assert!(Command::new("/bin/true").status()?.success());
/// assert!(std::net::TcpListener::bind("127.0.0.1:0").is_err());
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Errors
///
/// As [`lock_down`].
///
/// # Safety
///
/// As [`lock_down`].
pub unsafe fn lock_starter(closed: Closed) -> Result<(), Unavailable> {
    drop(closed);
    // SAFETY: the contract is the same.
    unsafe { system::lock_starter() }
}

/// Locks the process that makes and removes the memory groups (cgroups v2) of workers, until it ends. From then on it can
/// make folders, remove empty ones and write to files that are there, all of it by paths that begin at `folder`, speak over
/// `socket`, and take memory. Any other system call ends it at once.
///
/// A path can lead out of `folder`, by `..` or by a `/` at its beginning. Landlock refuses that, from Linux 5.13 on, unless it is
/// turned off. Without it only the caller's care does: it makes its paths from numbers.
///
/// Only for Linux: elsewhere there are no such groups, and this function is not there on macOS.
///
/// # Errors
///
/// As [`lock_down`].
#[cfg(not(target_os = "macos"))]
pub fn lock_group_keeper(
    closed: Closed,
    folder: BorrowedFd<'_>,
    socket: BorrowedFd<'_>,
) -> Result<(), Unavailable> {
    drop(closed);
    system::lock_group_keeper(folder.as_raw_fd(), socket.as_raw_fd())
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
    /// `/proc/self` cannot be read or leaves something out, so descriptors, environment or memory cannot be found.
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
    /// This version of macOS is older than those isotape is tested on.
    TooOld(String),
    /// macOS refused the profile, with this text.
    Profile(String),
    /// The process has the right to send messages to this many ports of other processes.
    Reaches(usize),
    /// The lock is on, but does not do what it should.
    Check(&'static str),
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the sandbox for the worker process is not available: ")?;
        match self {
            Self::Platform => f.write_str(
                "isotape has none for this system yet, only for Linux on x64 and macOS on Apple \
                 silicon. Run it there",
            ),
            Self::NotAlone => f.write_str(
                "the descriptors the worker inherited have to be closed before it starts a \
                 thread. Either the system loads a library into every program that starts one, on \
                 Linux by /etc/ld.so.preload, or this is a mistake in isotape: then please report it",
            ),
            Self::NotMainThread => f.write_str(
                "it has to be set up on the main thread of the worker. This is a mistake in \
                 isotape, please report it",
            ),
            // It could be read, and leaves something out.
            Self::Proc(error) if error.kind() == io::ErrorKind::InvalidData => write!(
                f,
                "{error}. isotape needs Linux 4.18 or newer, or a release of gVisor from December 2026 \
                 or later"
            ),
            Self::Proc(error) => write!(
                f,
                "/proc/self could not be read ({error}). Mount /proc where this service runs"
            ),
            Self::Setting { what, error } if cfg!(target_os = "macos") => {
                write!(
                    f,
                    "macOS refused {what} ({error}). This version of macOS may be too new for isotape: \
                     please report it, with the version"
                )
            }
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
            Self::TooOld(version) => write!(
                f,
                "this is macOS {version}, and isotape needs macOS 15.8 or later. Update macOS"
            ),
            Self::Profile(why) => write!(
                f,
                "macOS refused the rules isotape gives it ({why}). It does so if this service is in a \
                 sandbox already, such as that of an app from the App Store or of `sandbox-exec`: start \
                 it outside. If it is in none, this version of macOS may be too new for isotape: please \
                 report it, with the version"
            ),
            Self::Reaches(ports) => write!(
                f,
                "the worker still has {ports} ways to send messages to other processes. This is a \
                 mistake in isotape, please report it"
            ),
            Self::Check(what) => write!(
                f,
                "macOS took the rules isotape gives it, but they do not work as they should: {what}. \
                 This version of macOS may be too new for isotape: please report it, with the version"
            ),
        }
    }
}

impl std::error::Error for Unavailable {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Proc(error) | Self::Setting { error, .. } | Self::Filter(error) => Some(error),
            Self::Platform
            | Self::NotAlone
            | Self::NotMainThread
            | Self::Thread(_)
            | Self::TooOld(_)
            | Self::Profile(_)
            | Self::Reaches(_)
            | Self::Check(_) => None,
        }
    }
}
