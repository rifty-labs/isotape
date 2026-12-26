//! Whose turn it is on a processor. Threads that work for programs give way to the service, and to our own threads that
//! hold programs to their limits.
//!
//! On Linux only, where each thread has a nice value of its own and hands it on to the threads it starts. Without a right
//! of its own a thread can raise that value and not lower it again, so whatever enforces a limit must not be started by one of these.
//!
//! macOS has nothing that does this: of its classes for threads the default one and "utility" changed nothing, and with
//! "background" honest runs ended by their time.

use std::io;

#[cfg(target_os = "linux")]
use {
    crate::sys,
    std::{collections::HashSet, sync::OnceLock},
};

/// So much more than the service has. With 10 an honest run of 0.9 s took more than 10 s beside other programs that take all
/// processors, and ended by its time. The figures for 5 are in docs/api.md, "Who has the processor first?".
#[cfg(target_os = "linux")]
const MORE: i32 = 5;

/// The highest there is.
#[cfg(target_os = "linux")]
const MOST: i32 = 19;

/// What threads that work for programs get. Empty if they have their turn as all others.
#[cfg(target_os = "linux")]
static THEIRS: OnceLock<i32> = OnceLock::new();

/// From the next [`start_v8`](crate::start_v8) on, programs have their turn on a processor after the rest of this process, and after other
/// processes with the nice value that this thread has now: theirs is 5 higher, 19 at most. The same holds for V8's own threads, which
/// collect their garbage. Without this call they have their turn as all others do.
///
/// Call it before anything else of isotape, and start no threads during `start_v8`: they could be taken for V8's.
///
/// An error says why the system does not let threads do that, and then nothing changes. Only on Linux threads can. It needs `/proc`. If the
/// system changes its mind before `start_v8`, that calls its `die`.
///
/// ```
/// if let Err(why) = isotape_core::programs_give_way() {
///     eprintln!("programs have the same turn on a processor as this service: {why}");
/// }
/// isotape_core::start_v8(|why| panic!("{why}"));
/// ```
pub fn programs_give_way() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let own = sys::nice()?;
        let thread = sys::own_thread();
        // These change nothing, and are what is asked of the system later, by each thread for programs and for those of V8. Rules may
        // allow the first alone.
        sys::set_nice(own)?;
        sys::set_nice_of(thread, own)?;
        if !sys::threads()?.contains(&thread) {
            return Err(io::Error::other(
                "/proc is that of another process namespace, and has other numbers for the threads of this process; \
                 mount one of its own",
            ));
        }
        THEIRS.get_or_init(|| (own + MORE).min(MOST));
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "only on Linux a thread has a nice value of its own",
    ))
}

/// From now on this thread has its turn after those of the service. Calling it again changes nothing.
pub(crate) fn give_way() {
    #[cfg(target_os = "linux")]
    if let Some(&theirs) = THEIRS.get() {
        // The system has let this process do so before. The lock of a worker allows it.
        let _ = sys::set_nice(theirs);
    }
}

/// Runs `start_v8`, and has the threads that it leaves behind give way: they collect the garbage of programs, and those with large
/// heaps would else take many turns from the service through them.
///
/// They could inherit it from a thread that starts V8 and has given way. But where a processor has keys for memory, V8 wants
/// all threads that use it to come from the one that has started it.
pub(crate) fn with_threads_that_give_way(start_v8: impl FnOnce()) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    if let Some(&theirs) = THEIRS.get() {
        let before: HashSet<_> = sys::threads()?.into_iter().collect();
        start_v8();
        for thread in sys::threads()? {
            if before.contains(&thread) {
                continue;
            }
            match sys::set_nice_of(thread, theirs) {
                // One of the caller's that has ended meanwhile: V8's stay.
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
                done => done?,
            }
        }
        return Ok(());
    }
    start_v8();
    Ok(())
}
