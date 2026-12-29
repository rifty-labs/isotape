//! What a program may use.

use std::time::Duration;

use crate::Error;

const MIB: usize = 1024 * 1024;

/// The room beside [`Limits::heap_bytes`] that each program has, for V8 to stop it in once it has reached that. V8 can
/// pass this too, see there.
///
/// With less, V8 runs out of memory for good while it is still collecting garbage, and the process
/// has to end: see [`Outlet::leaving`](crate::Outlet::leaving).
pub const HEAP_CUSHION: usize = 48 * MIB;

/// Limits for one run.
///
/// ```
/// use isotape_core::Limits;
///
/// let limits = Limits {
///     heap_bytes: 32 * 1024 * 1024,
///     ..Limits::default()
/// };
/// # assert_eq!(limits.wall_time.as_secs(), 10);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    /// JavaScript objects, strings and compiled code. A program that reaches it is stopped
    /// and cannot catch that. From [`Limits::MIN_HEAP_BYTES`] to [`Limits::MAX_HEAP_BYTES`].
    /// Default: 128 MiB.
    ///
    /// What a program holds at one time has to fit [`old_heap_bytes`](Self::old_heap_bytes), in
    /// whole pages of 256 KiB, half empty ones too. With the default, about 108 MiB of small objects
    /// fit. Objects of about 30 to 128 KiB can leave up to half of each page empty, and then only
    /// half as much fits. Just below what fits, the outcome may differ from run to run.
    ///
    /// V8 often frees what a program has dropped only when this limit or
    /// [`array_buffer_bytes`](Self::array_buffer_bytes) is nearly reached, so a program that holds
    /// little may still take all of both.
    ///
    /// V8 passes it by up to [`HEAP_CUSHION`] while it stops the program, and by up to half of that again, or a quarter of
    /// what is on the heap, if a call of its own code does not stop. If that leaves other programs less than their
    /// limit, this one is lost at once: see [`Outlet::leaving`](crate::Outlet::leaving). One large string or array needs
    /// its whole size at once, and what grows, such as a `Map`, the old size and the new one together. A
    /// program that passes the limit and the cushion with one is stopped too. The object itself is still made, and others
    /// that the same call needs, up to 1 GiB in all, if no other program needs the room. Otherwise the program is lost: see
    /// [`Outlet::leaving`](crate::Outlet::leaving).
    ///
    /// All heaps of a process share 4 GiB of addresses, in steps of 256 KiB, and a string or array of more than
    /// 128 KiB has steps to itself. So a program can take twice its limit of them, and many times that with arrays
    /// that it makes shorter: the last step of each stays. It is stopped for that if
    /// the other programs need the rest, or if there is no place of about 290 MiB left in one piece, and until it ends, new ones may find [no room](crate::start). Each has its
    /// limit and [`HEAP_CUSHION`] for itself, whatever the others need. To stop in it gets a tenth of that on top, once
    /// and 16 MiB at most, but only if collecting all its garbage was not enough, and if that much is free with 128 MiB to spare.
    /// An array or a `Map` that grows can need far more. One program at a time gets that, up to 256 MiB. The others wait for their turn, for 3 seconds at
    /// most, which count for [`wall_time`](Self::wall_time), and no longer once they are told to stop.
    /// A program that needs more, or whose turn comes too late, is lost if the others need the rest, and one in which many
    /// arrays grow in turn can be in any case: see [`Outlet::leaving`](crate::Outlet::leaving).
    ///
    /// What V8 keeps for the program outside the heap has bounds of its own, which cannot be set:
    /// the parser's and compiler's working memory (30 times the source and more), WebAssembly modules
    /// and their machine code (also of modules that are gone), `Intl` and `Temporal` objects with their C++ halves, what
    /// `String.prototype.normalize` and `JSON.stringify` work with, what is kept for each promise that was
    /// rejected and not handled, and about 150 bytes for each `ArrayBuffer`, empty ones included. A program that holds more than
    /// 256 MiB of it is stopped, as if it had reached this limit. The C++ halves may be garbage, so it is
    /// asked to collect first, and stopped if it still holds more after that. If V8 does not stop it before it
    /// asks for more than 512 MiB, 576 in blocks of less than 8 KiB, or 896 while it makes an instance of WebAssembly, the program is lost: see
    /// [`Outlet::leaving`](crate::Outlet::leaving). When all programs of the process hold more than
    /// 2 GiB together, without the C++ halves, those of the [tenant](crate::Program::tenant) who holds the most are stopped,
    /// the largest first, until the others fit. What a stopped program still holds does not count for that.
    /// It does count toward 3 GiB in all, again without the C++ halves: past that, any program that was told to stop, also for its time
    /// or by a cancel, is lost when it asks for more. If it asks for blocks of less than 8 KiB, that is past
    /// 3 GiB and 64 MiB.
    ///
    /// Loading a [snapshot](crate::Snapshot) is not counted: the setup decides what that takes, and not the
    /// program. It goes by the number of objects. The most we measured was 5.3 times the size of the state
    /// while it loads. Nor is storing one counted, after the code of the
    /// [setup](crate::Setup) has run; that code itself has the same bounds as a program.
    ///
    /// Some of what is counted outlives the program, and is counted for nobody then. V8 keeps what
    /// it works out for `Intl` in the process: tables of dates for the Islamic, Hebrew, Chinese and
    /// Dangi calendars, up to about 0.5 GB, and names of locales, without a bound, until the process
    /// ends; names of time zones for some minutes or longer. Replace a process that has grown too
    /// large.
    pub heap_bytes: usize,
    /// The contents of `ArrayBuffer`s and `SharedArrayBuffer`s, and of WebAssembly memories. One more byte
    /// throws a `RangeError`, which the program may catch, and `memory.grow` gives -1. So does a single
    /// buffer of more than 2032 MiB, whatever the limit, unless it is resizable or a memory.
    /// Default: 128 MiB.
    ///
    /// With the feature `ptrcomp` the same `RangeError` comes for one large buffer more, from about 960 KiB on, when the program has 1024
    /// of them, or beside others its equal part, but at least 64; and for a smaller one when 8 GiB of addresses for those are taken in the process and the
    /// program has used up its part of the next 4 GiB.
    ///
    /// A resizable buffer counts in whole pages of memory, 4 KiB on most machines, however few bytes it has.
    /// One that shrinks counts for the most it has held, until the program lets go of it. A program can
    /// have 128 memories and resizable buffers at a time, and they can take 1 TiB of addresses together:
    /// 4 GiB for a memory without a maximum.
    ///
    /// Counted is what is in use. A program that frees most of its buffers but keeps a few of each size
    /// keeps the memory between them too, until it ends: one with the default limits brought its process
    /// to 1.4 GB. [`bound_process`](crate::bound_process) bounds that.
    pub array_buffer_bytes: usize,
    /// From the start of the program, compiling it included, until its result is ready. Making
    /// its isolate comes before and does not count. Nor do up to 5 s in which it stands still for something that is not its own, such as an isolate
    /// that no run waited for and that has to go first, see [`keep_a_spare`](crate::keep_a_spare). A program that is not done is stopped and
    /// cannot catch that. Default: 10 s.
    pub wall_time: Duration,
    /// Processor time of the thread the program runs on, from the same start. Compiling happens on
    /// that thread and counts; most of the work of collecting garbage does not. A program that
    /// reaches it is stopped and cannot catch that. Default: 1 s.
    pub cpu_time: Duration,
    /// What `console` and `isotape.write` keep, stdout and stderr together. More is dropped and
    /// the end of the run says so. Default: 1 MiB.
    pub output_bytes: usize,
    /// The size of the largest value that may leave the isolate, and of the arguments of all host
    /// calls in flight together. Default: 8 MiB.
    ///
    /// V8 lists the keys of an object before we can count them. An object with so many that the
    /// list does not fit the heap, 8 million in 128 MiB, ends in the heap limit instead.
    pub value_bytes: u32,
    /// Host calls in flight at once. More wait, on the program's heap. At least 1. Default: 64.
    pub host_calls: usize,
    /// Timers waiting at the same time. One more makes `setTimeout` throw a
    /// `RangeError`. Default: 10 000.
    pub timers: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            heap_bytes: 128 * MIB,
            array_buffer_bytes: 128 * MIB,
            wall_time: Duration::from_secs(10),
            cpu_time: Duration::from_secs(1),
            output_bytes: MIB,
            value_bytes: 8 << 20,
            host_calls: 64,
            timers: 10_000,
        }
    }
}

impl Limits {
    /// V8 cannot start with much less.
    pub const MIN_HEAP_BYTES: usize = 8 * MIB;
    /// With pointer compression all heaps in the process share 4 GiB.
    pub const MAX_HEAP_BYTES: usize = 2048 * MIB;

    pub(crate) fn check(&self) -> Result<(), Error> {
        if !(Self::MIN_HEAP_BYTES..=Self::MAX_HEAP_BYTES).contains(&self.heap_bytes) {
            return Err(Error::HeapLimit(self.heap_bytes));
        }
        if self.host_calls == 0 {
            return Err(Error::NoHostCalls);
        }
        Ok(())
    }

    /// The part of [`heap_bytes`](Self::heap_bytes) that V8 may use for new objects; the rest is
    /// for those that survived. The smaller it is, the more often V8 collects garbage. Not a
    /// setting: it follows from `heap_bytes`.
    ///
    /// ```
    /// use isotape_core::Limits;
    ///
    /// let limits = Limits {
    ///     heap_bytes: 64 * 1024 * 1024,
    ///     ..Limits::default()
    /// };
    /// assert_eq!(limits.young_heap_bytes(), 8 * 1024 * 1024);
    /// ```
    pub fn young_heap_bytes(&self) -> usize {
        young_heap_of(self.heap_bytes)
    }

    /// The part of [`heap_bytes`](Self::heap_bytes) for objects that survived: all but
    /// [`young_heap_bytes`](Self::young_heap_bytes). 0 if that leaves nothing; no program runs
    /// with so small a heap, see [`Limits::MIN_HEAP_BYTES`].
    ///
    /// ```
    /// use isotape_core::Limits;
    ///
    /// let limits = Limits {
    ///     heap_bytes: 64 * 1024 * 1024,
    ///     ..Limits::default()
    /// };
    /// assert_eq!(limits.old_heap_bytes(), 56 * 1024 * 1024);
    /// ```
    pub fn old_heap_bytes(&self) -> usize {
        old_heap_of(self.heap_bytes)
    }

    /// The least `heap_bytes` with room for `old` bytes that survived.
    pub(crate) fn heap_bytes_for_old(old: usize) -> usize {
        // A state says how many, and that need not be true.
        old.saturating_add(old.saturating_sub(1) / 7)
            .min(old.saturating_add(16 * MIB))
            .max(Self::MIN_HEAP_BYTES)
    }
}

/// Of a heap of `heap_bytes`, the part for new objects. See [`Limits::young_heap_bytes`].
fn young_heap_of(heap_bytes: usize) -> usize {
    (heap_bytes / 8).clamp(MIB, 16 * MIB)
}

/// The rest of it, which is all that V8 lets the old objects have. See [`Limits::old_heap_bytes`].
pub(crate) fn old_heap_of(heap_bytes: usize) -> usize {
    heap_bytes.saturating_sub(young_heap_of(heap_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_heap_too_small_for_new_objects_has_no_old_part() {
        // `check` refuses it later, but anybody may ask before.
        for heap_bytes in [0, MIB - 1, MIB] {
            let limits = Limits {
                heap_bytes,
                ..Limits::default()
            };
            assert_eq!(limits.old_heap_bytes(), 0);
        }
    }

    #[test]
    fn the_least_heap_has_room_for_what_it_is_for() {
        for old in [8 * MIB, 50 * MIB + 3, 112 * MIB, 113 * MIB, 900 * MIB + 1] {
            let heap_bytes = Limits::heap_bytes_for_old(old);
            let room = |heap_bytes| {
                let limits = Limits {
                    heap_bytes,
                    ..Limits::default()
                };
                limits.old_heap_bytes()
            };
            assert!(room(heap_bytes) >= old, "{old}");
            assert!(room(heap_bytes - 1) < old, "{old}");
        }
    }
}
