//! Whose turn it is on a processor. Threads that work for programs give way to the service, and to our own threads that
//! hold programs to their limits.
//!
//! On Linux only, where each thread has a nice value of its own and hands it on to the threads it starts. Without a right
//! of its own a thread can raise that value and not lower it again, so whatever enforces a limit must not be started by one of these.
//!
//! macOS has nothing that does this: of its classes for threads the default one and "utility" changed nothing, and with
//! "background" honest runs ended by their time.

/// So much more than the service has. With 10 an honest run of 0.9 s took more than 10 s beside other programs that take all
/// processors, and ended by its time; with 5 it took 4 to 5 s, and 1.3 to 1.9 s as things were before. The figures are in docs/api.md, "Who
/// has the processor first?".
#[cfg(target_os = "linux")]
const MORE: i32 = 5;

/// What the thread had that started V8. A lock may forbid to ask later.
#[cfg(target_os = "linux")]
static USUAL: std::sync::OnceLock<i32> = std::sync::OnceLock::new();

/// Remembers what this thread has as the usual. Before the first [`give_way`].
pub(crate) fn remember() {
    #[cfg(target_os = "linux")]
    if let Some(nice) = crate::sys::nice() {
        USUAL.get_or_init(|| nice);
    }
}

/// From now on this thread, and each it starts, has its turn after those of the service. Calling it again changes nothing.
///
/// If the system refuses, all goes on as without. The starter has tried the same call before there was any worker, and has told the service.
pub(crate) fn give_way() {
    #[cfg(target_os = "linux")]
    if let Some(usual) = USUAL.get() {
        // The system takes what is above its most, 19, for that.
        let _ = crate::sys::set_nice(usual + MORE);
    }
}
