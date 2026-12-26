//! V8 itself: started once per process, never shut down.

use std::cell::Cell;
use std::fmt::{self, Display};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once, OnceLock, PoisonError};
use std::{panic, thread};

use crate::lost::Lost;
use crate::sys;
use crate::{counts, heap, isolate, malloc, platform, priority, wasm_places};

/// The flags isotape starts V8 with. They hold for the whole process. One more comes right after the start:
/// `--single-threaded`, which means only there that V8 checks WebAssembly on the thread of the program.
///
/// ```
/// println!("V8 runs with {}", isotape_core::V8_FLAGS.join(" "));
/// ```
pub const V8_FLAGS: &[&str] = &[
    // Isolates in one process share V8's read-only heap, which the first of them fills. By
    // default a snapshot may bring its own; V8 then does not notice when the next isolate needs
    // another one, and corrupts memory. Without this, a process could not use two snapshots, or
    // one snapshot and none.
    "--no-extensible-ro-snapshot",
    // V8 compiles hot functions on threads of its own, and puts the code on the program's heap.
    // If that is full, such a thread can neither stop the program nor ask us for room, and V8
    // ends the process. On the thread of the run both work. Cost: the program waits for its
    // compiler. https://github.com/rifty-labs/isotape/issues/15
    // Why it stays, and what would change that:
    // docs/decisions.md, "2026-12-26 V8 compiles hot functions on the program's own thread".
    "--no-concurrent-recompilation",
    "--no-concurrent-sparkplug",
    // By default V8 also goes by time. From 95% of the limit on it looks whether the program got
    // less than 40% of the time around its last collections. If so once, it gives up sooner on an
    // allocation that finds no room; if so four times in a row, it calls the heap full. That ends
    // programs that fit, the more so on a busy machine. Without it V8 goes by size. Cost: up to
    // two more collections before such an allocation gives up, and a program that stays just
    // below its limit goes on collecting garbage until its wall time. If it makes that garbage in
    // V8's own functions, it may lose its thread there, as `Outlet::leaving` says.
    // https://github.com/rifty-labs/isotape/issues/24
    "--no-detect-ineffective-gcs-near-heap-limit",
    // By default V8 begins a full collection on other threads while the program runs. What dies
    // after they have looked at it still counts, and right after such a collection V8 compares
    // with the limit: how fast those threads were decided whether a program that fits was ended.
    // Without it the program waits while V8 looks at the whole heap, still on several threads.
    // https://github.com/rifty-labs/isotape/issues/45
    // Cost: memory. V8 no longer begins a full collection because what survives the young ones, or
    // the `ArrayBuffer`s, have grown. What died among them often stays until a limit is near, so a
    // program that holds little can fill its heap. When the programs of a tenant hold much, isotape asks for one: see
    // `garbage.rs`.
    // Some programs also take more processor time: `bench/README.md` has a hint of how much.
    "--no-incremental-marking",
    // V8 keeps what it works out for `Intl.DateTimeFormat` for the whole process. One of the
    // tables grows for ever by default; with this it is emptied at 9 locales, like the others.
    "--intl-date-time-pattern-generator-cache-eviction",
    // By default a buffer with exactly one view keeps a weak link to it. When V8 loads a state it follows that link
    // before it has the address of the buffer, and a `DataView` gets a wrong one: hot code then reads and writes
    // elsewhere. The state of almost any `DataView` would have to be refused; `views.rs` finds what is left. All
    // processes need the flag, not only those of setups: V8 trusts that a buffer without the link has no view.
    // Cost: once a program, or the setup it starts from, has transferred a buffer, V8 checks in all its code whether
    // views still have theirs. The same once a WebAssembly memory with a `buffer` has grown.
    "--no-track-array-buffer-views",
    // V8 keeps the places of large new objects that are garbage, up to 32 MiB, and gives them to the next program that
    // needs one, without asking us. We know whose a large object is only from the moment it is opened, see `heap.rs`:
    // the program that had dropped it still paid for it, and could be ended for what a neighbour keeps.
    // Cost: V8 opens and closes a piece for each such object. The store of pages for small objects stays.
    "--no-large-page-pool",
    // The same for WebAssembly: V8 compiles hot functions on the program's thread. On threads of V8's
    // own nobody would count the memory, which can be gigabytes, nor the time.
    // https://github.com/rifty-labs/isotape/issues/15
    "--wasm-sync-tier-up",
    "--wasm-num-compilation-tasks=0",
    // V8 would give two programs that bring the same module one copy of it, with the machine code. Then
    // the first pays for what the second uses, and either can tell whether the other is there.
    "--no-wasm-native-module-cache",
    // When one program needs memory, V8 would throw away the simple code of the modules of all programs. The others
    // would compile theirs again, and pay for it again.
    "--no-flush-liftoff-code",
    // V8 would give back the pages of functions it has optimized, one by one. Each gap is a memory mapping, and
    // five programs could make more than the 65,530 that Linux often allows, which ends the process. The code
    // stays on the program's account either way. For what is left of it afterwards see `pages`.
    "--no-wasm-code-gc",
    // V8 would hash the whole text of a module at each start from its compiled form, to see that the two belong together:
    // about 0.3 ms for 100 KB. V8 still compares the length, as it did up to 15.8.62.23. isotape gives V8 a form in two
    // places, and in both text and form cannot come apart:
    // - `compile` in `modules.rs`: the form comes out of the same `KeptText` as the text it was made from.
    // - `compile` in `own_script.rs`: the text is a constant of this binary, and each has its own form beside it, made from it there.
    // **Whoever gives V8 a form in another place has to keep it with its text all the time in the same way, or take this
    // flag out.** With the form of another text of the same length V8 runs that other program, and says nothing.
    "--no-code-cache-source-hash-sha256",
    // For `set_late_flag`, which makes up for it.
    KEEP_FLAGS_OPEN,
];

/// V8 then takes [`set_late_flag`], which closes them.
const KEEP_FLAGS_OPEN: &str = "--no-freeze-flags-after-init";

/// V8's own threads help to collect the garbage of programs, so they [give way](priority) as those do: else programs with large heaps
/// take many turns from the service through them. They inherit that from the thread that starts them, and this one has to
/// keep what it has.
fn start_platform() {
    let start = || {
        priority::give_way();
        v8::V8::initialize_platform(platform::new());
    };
    let started = thread::Builder::new()
        .name("isotape-start".into())
        .stack_size(256 * 1024)
        .spawn(start)
        .map(|thread| thread.join());
    match started {
        Ok(Ok(())) => {}
        Ok(Err(why)) => panic::resume_unwind(why),
        Err(error) => die(format_args!("a thread cannot start: {error}")),
    }
}

static DIE: OnceLock<fn(&str) -> !> = OnceLock::new();

static UNCOUNTED_MALLOC: AtomicBool = AtomicBool::new(false);

/// For measurements only: lets programs run also where what V8 takes from `malloc` cannot be counted,
/// which is without the feature `ptrcomp`. A small program can fill the memory of the machine there.
/// Where it can be counted, this changes nothing.
///
/// Call it before [`start`]. Without it, that ends the process there.
///
/// ```
/// isotape_core::allow_uncounted_malloc();
/// isotape_core::start_v8(|why| panic!("{why}"));
/// ```
pub fn allow_uncounted_malloc() {
    UNCOUNTED_MALLOC.store(true, Ordering::Relaxed);
}

/// How V8 is configured, once per process, and nothing that isotape adds to V8: that belongs into
/// [`start`]. The baseline of `bench` calls this too, so whatever is here drops out of the overhead.
#[doc(hidden)]
pub fn set_up(flags: &[&str]) {
    configure(flags, || {
        v8::V8::initialize_platform(
            v8::new_default_platform(platform::threads(), false).make_shared(),
        );
    });
}

/// The platform is apart because ours counts pages: that is isotape's own work.
fn configure(flags: &[&str], start_platform: fn()) {
    // Before the platform, which starts V8's threads.
    if !malloc::cache_per_thread() {
        die(
            "the `malloc` of this build of V8 makes all threads wait for each other, so programs would pay for \
             what others do; build isotape with the V8 that `.cargo/config.toml` in its repository names",
        );
    }
    if !malloc::finds_pool() {
        die(
            "the `malloc` of this build of V8 does not say how many of its addresses are taken, so a program could take \
             all, and that would end the process; build isotape with the V8 that `.cargo/config.toml` in its repository names",
        );
    }
    // By default V8 opens a file for each isolate, and takes the clock if it cannot.
    v8::V8::set_entropy_source(|bytes| sys::fill_random(bytes).is_ok());
    v8::icu::set_default_locale("en-US");
    for flag in flags {
        v8::V8::set_flags_from_string(flag);
    }
    start_platform();
    v8::V8::initialize();
    if flags.contains(&KEEP_FLAGS_OPEN) {
        set_late_flag();
    }
}

/// Starts V8 if this process has not done so yet. The first run does it by itself; call this if
/// V8 has to be up before that, such as before a process gives up its access to files.
///
/// When V8 finds itself broken, or out of memory outside a program, the process cannot go on.
/// `die` is called then, with one line that says why. It has to end the process at once: V8 may be
/// in any state, and other threads still run programs. The first `start` decides; a run without one
/// writes the line to stderr and aborts.
/// Memory for an isolate that no run waits for is another matter: [`keep_a_spare`](crate::keep_a_spare) takes a function for that.
///
/// V8 also prints to C's `stderr`, and so could a program's text get there. From here on it goes
/// nowhere. Rust's `eprintln` is not affected. Other threads must not print through C during this
/// call: C has no safe way to give a process another `stderr` meanwhile.
///
/// If the V8 that is linked has another version than the bindings of the crate `v8`, the process ends here.
pub fn start(die: fn(&str) -> !) {
    start_linked_with(v8_version, die);
}

fn start_linked_with(linked: fn() -> &'static str, die: fn(&str) -> !) {
    static START: Once = Once::new();
    START.call_once(|| {
        DIE.set(die).expect("only this sets it");
        // Before anything of V8 is used. The build compares the bindings with the V8 whose memory we know, see `is_v8`,
        // but the archive with V8 itself comes as a file of its own.
        let linked = linked();
        if linked != v8::VERSION_STRING {
            die(&format!(
                "isotape is linked with V8 {linked}, but was built for V8 {}, and would look in the wrong places of its \
                 memory; docs/v8-bump.md in the repository of isotape says under `A build has another V8` where that can \
                 come from",
                v8::VERSION_STRING
            ));
        }
        // Before V8 allocates anything.
        if !malloc::install() && !UNCOUNTED_MALLOC.load(Ordering::Relaxed) {
            die(
                "what V8 takes from `malloc` cannot be counted with this build of V8, so no \
                 program could be kept within its limits; build isotape with the feature `ptrcomp`",
            );
        }
        // Both before V8 starts, so that `die` hears why it cannot.
        v8::V8::set_fatal_error_handler(broken);
        // And before V8 has threads.
        // SAFETY: V8 prints nothing before it starts, and nothing of isotape prints through C. Whoever calls this in a
        // process with more C code than that answers for it, see above; the worker has one thread here.
        unsafe { sys::take_c_output(printed, || isolate::lose_this_thread(Lost::ArrayTooLong)) };
        heap::get_ready();
        priority::remember();
        configure(V8_FLAGS, start_platform);
        if !heap::is_known() {
            die(
                "this build of V8 keeps its heaps where isotape cannot count them; build isotape with the \
                 V8 that `.cargo/config.toml` in its repository names",
            );
        }
        if !wasm_places::is_known() {
            die(
                "this build of V8 does not say how much of its table of WebAssembly functions is taken, so programs could \
                 take all, and that would end the process; build isotape with the V8 that `.cargo/config.toml` in its \
                 repository names",
            );
        }
        if let Err(error) = isolate::catch_overflows() {
            die(&format!(
                "the system refused what catches a full stack: {error}"
            ));
        }
    });
}

/// Sets `--single-threaded`, which means something else before V8 starts.
///
/// V8 checks the bodies of the functions in a WebAssembly module on all its threads at once. The memory
/// for that can be a hundred times the size of a function, and nobody would count it there, nor the time.
/// Only the flag `--single-threaded` keeps the check on the thread that compiles. Given before V8
/// starts, it brings others with it that also keep the collector of garbage there. Given after, it means
/// itself alone. The only place that still looks at it then is `ValidateFunctions` in V8's
/// `src/wasm/module-decoder.cc`. Nothing runs in V8 yet, and V8's flags become read-only afterwards, as
/// they do by default.
fn set_late_flag() {
    // A test in `isotape-worker`, `checking_functions_counts_however_many_there_are`, fails if this
    // does nothing any more.
    v8::V8::set_flags_from_string("--single-threaded");
    // Not in V8's API, but `src/flags/flags.h` has it. If a new V8 has it no more, we do not link.
    unsafe extern "C" {
        #[link_name = "_ZN2v88internal8FlagList11FreezeFlagsEv"]
        fn freeze_flags();
    }
    // SAFETY: takes and returns nothing, and only makes the pages with the flags read-only. Later changes of
    // a flag are an error V8 reports by itself.
    unsafe { freeze_flags() };
}

/// The process cannot go on. `why` is written here, because that takes memory, and a stack for it.
pub(crate) fn die(why: impl Display) -> ! {
    // A program without room must not be lost here: others would wait for the locks, and nobody would hear why.
    // V8 can fail anywhere on the stack. If there is too little left to say why, the thread is lost before the locks, and the
    // process ends for that: a little later, and with a full stack as the reason. That is better than to hang with them held.
    malloc::uncounted(|| {
        let doing = DOING.lock().unwrap_or_else(PoisonError::into_inner);
        let why = match *doing {
            Some(doing) => format!("{doing}: {why}"),
            None => why.to_string(),
        };
        match DIE.get() {
            Some(die) => die(&why),
            None => abort(&why),
        }
    })
}

/// For the whole process, since V8 has threads of its own that may be the ones to fail.
static DOING: Mutex<Option<&str>> = Mutex::new(None);

/// If the process ends in `body`, the reason begins with `what`.
pub(crate) fn while_doing<R>(what: &'static str, body: impl FnOnce() -> R) -> R {
    let set = |doing| *DOING.lock().unwrap_or_else(PoisonError::into_inner) = doing;
    set(Some(what));
    let result = body();
    set(None);
    result
}

/// For [`start`] in a process that does not care how it ends.
pub(crate) fn abort(why: &str) -> ! {
    eprintln!("isotape: the process ends: {why}");
    std::process::abort()
}

/// V8 found itself broken: one of its own checks failed. Its memory may be corrupt, so nothing of it
/// may run any more.
pub(crate) fn broken(_: &str, _: i32, message: &str) {
    die(format_args!("V8 failed a check of its own: {message}"));
}

/// V8 ends the process when a program asks for an array longer than V8 can make, such as
/// `'a'.repeat(2 ** 28).split('')`. It asks no handler, but it prints two texts first, on the thread
/// that asked: [`HEADER`] and one that begins with [`TOO_LONG`]. Nothing is broken then: V8 looks at
/// the length before it does anything, and only this program cannot go on. So the second text is our
/// handler, and the thread is lost as when its heap is full.
/// <https://github.com/rifty-labs/isotape/issues/11>
///
/// A program must not be able to say any of this. V8 prints words of a program only for an exception
/// that leaves a job and that nobody listens to, and [`left_a_job`](crate::ops::left_a_job) does.
///
/// Only these texts, one after the other, have that meaning. After any other, V8 may be in any state,
/// and the process ends at once. So it does too if a new V8 says it differently; a test of
/// `isotape-worker` fails then. A failed check of V8 gets to [`broken`] before it prints.
///
/// The lost thread may hold a lock of V8 that others wait for. So whoever hears of
/// [`Outlet::leaving`](crate::Outlet::leaving) has to end the process within a bounded time, whatever
/// the other runs do.
pub(crate) fn printed(text: &[u8]) -> sys::Printer {
    thread_local! {
        static AFTER_HEADER: Cell<bool> = const { Cell::new(false) };
    }
    let after_header = AFTER_HEADER.replace(text == HEADER);
    match meaning(text, after_header) {
        Meaning::None => sys::Printer::GoesOn,
        Meaning::TooLong => sys::Printer::IsLost,
        Meaning::Fatal => die(fmt::from_fn(|f| {
            write!(f, "V8 says: {}", String::from_utf8_lossy(text))
        })),
    }
}

const HEADER: &[u8] = b"\n\n#\n# Fatal error with no security impact:\n# ";
const TOO_LONG: &[u8] = b"Fatal JavaScript invalid size error ";

#[derive(Debug, PartialEq)]
enum Meaning {
    None,
    TooLong,
    Fatal,
}

fn meaning(text: &[u8], after_header: bool) -> Meaning {
    // V8 begins with it, after some of these.
    let words = text.iter().position(|byte| !b"\n# ".contains(byte));
    let says_fatal = words.is_some_and(|at| text[at..].starts_with(b"Fatal"));
    if after_header && text.starts_with(TOO_LONG) {
        Meaning::TooLong
    } else if after_header || says_fatal && text != HEADER {
        Meaning::Fatal
    } else {
        Meaning::None
    }
}

/// Whether V8 is this one, down to the last of its four numbers. For what we took from the inside of V8, which any version
/// may change without a word. A place that calls this does so while it compiles, with numbers of its own, so that somebody
/// looks at each one when V8 is a new one. Not every place does: docs/v8-bump.md has them all.
pub(crate) const fn is_v8(numbers: [u32; 4]) -> bool {
    numbers[0] == v8::MAJOR_VERSION
        && numbers[1] == v8::MINOR_VERSION
        && numbers[2] == v8::BUILD_NUMBER
        && numbers[3] == v8::PATCH_LEVEL
}

/// The version of the V8 this build is linked with.
///
/// ```
/// println!("V8 {}", isotape_core::v8_version()); // V8 15.8.62.113-rusty
/// ```
pub fn v8_version() -> &'static str {
    v8::V8::get_version()
}

/// Which V8 this program is linked with, asked of V8 itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub version: &'static str,
    /// Changes with the version, with pointer compression and with most flags.
    pub cache_tag: u32,
    /// What V8 grants when asked for a heap of 16 GiB: about 4 GiB with pointer compression.
    pub heap_ceiling_bytes: usize,
}

/// V8 must have been started.
#[doc(hidden)]
pub fn v8_identity() -> Identity {
    const ASKED: usize = 16 << 30;
    let params = v8::CreateParams::default().heap_limits(0, ASKED);
    let mut isolate = counts::isolate(params);
    Identity {
        version: v8_version(),
        cache_tag: v8::script_compiler::cached_data_version_tag(),
        heap_ceiling_bytes: isolate.get_heap_statistics().heap_size_limit(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Else one side of the bench would have more help than the other. <https://github.com/rifty-labs/isotape/issues/243>
    #[cfg(target_os = "linux")]
    #[test]
    fn the_baseline_has_as_many_threads_of_v8() {
        const SIDE: &str = "ISOTAPE_TEST_SIDE";
        // The system lists a thread for a moment after `join` has returned for it. Such a one has this flag, the kernel's
        // `PF_EXITING`, from before that.
        const ENDS: u32 = 4;
        let is_there = |task: std::io::Result<std::fs::DirEntry>| {
            let stat = std::fs::read_to_string(task.unwrap().path().join("stat"));
            stat.is_ok_and(|stat| {
                // The name can have blanks. Behind it the flags are the 7th.
                let (_, behind) = stat.rsplit_once(") ").unwrap();
                let flags: u32 = behind.split(' ').nth(6).unwrap().parse().unwrap();
                flags & ENDS == 0
            })
        };
        let threads = || {
            let tasks = std::fs::read_dir("/proc/self/task").unwrap();
            tasks.map(is_there).filter(|&is_there| is_there).count()
        };
        if let Some(side) = std::env::var_os(SIDE) {
            let before = threads();
            if side == "baseline" {
                set_up(V8_FLAGS);
            } else {
                // Without the thread of our own that `start` adds.
                configure(V8_FLAGS, start_platform);
            }
            println!("threads: {}.", threads() - before);
            return;
        }
        let [baseline, isotape] = ["baseline", "isotape"].map(|side| {
            // V8 starts once in a process.
            let ended = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "--nocapture"])
                .arg("engine::tests::the_baseline_has_as_many_threads_of_v8")
                .env(SIDE, side)
                .output()
                .unwrap();
            assert!(ended.status.success(), "{ended:?}");
            let said = String::from_utf8(ended.stdout).unwrap();
            let (_, said) = said.split_once("threads: ").expect("the child says it");
            let number = said.split_once('.').expect("with a dot behind").0;
            number.parse::<usize>().unwrap()
        });
        assert!(baseline > 0);
        assert_eq!(baseline, isotape);
    }

    #[test]
    fn a_v8_of_another_version_is_not_started() {
        const CHILD: &str = "ISOTAPE_TEST_LINKED";
        const HEARD: i32 = 7;
        if std::env::var_os(CHILD).is_some() {
            // No V8 is called that.
            start_linked_with(
                || "15.8.62.1-other",
                |why| {
                    eprintln!("heard: {why}");
                    std::process::exit(HEARD)
                },
            );
            return;
        }
        let ended = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .arg("engine::tests::a_v8_of_another_version_is_not_started")
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert_eq!(ended.status.code(), Some(HEARD), "{ended:?}");
        let said = String::from_utf8(ended.stderr).unwrap();
        let begin = format!(
            "heard: isotape is linked with V8 15.8.62.1-other, but was built for V8 {}, ",
            v8_version()
        );
        assert!(said.starts_with(&begin), "{said}");
    }

    /// V8 says it in two ways: it calls a handler when one of its checks fails, and only prints when it is out of memory.
    #[cfg(all(target_os = "linux", feature = "ptrcomp"))]
    #[test]
    fn why_v8_cannot_start_is_heard() {
        const ROOM: &str = "ISOTAPE_TEST_ROOM";
        const HEARD: i32 = 7;
        if let Some(room) = std::env::var_os(ROOM) {
            let room: u64 = room.to_str().unwrap().parse().unwrap();
            let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
            let pages: u64 = statm.split(' ').next().unwrap().parse().unwrap();
            // SAFETY: plain questions, and a local of ours.
            unsafe {
                let mut limit = std::mem::zeroed();
                assert_eq!(libc::getrlimit(libc::RLIMIT_AS, &mut limit), 0);
                limit.rlim_cur = pages * libc::sysconf(libc::_SC_PAGESIZE) as u64 + room;
                assert_eq!(libc::setrlimit(libc::RLIMIT_AS, &limit), 0);
            }
            start(|why| {
                eprintln!("heard: {why}");
                // SAFETY: ends the process, and nothing of V8 runs any more.
                unsafe { libc::_exit(HEARD) }
            });
            return;
        }
        for (room, begin, reason) in [
            // Less than the stack of a thread.
            (
                1_u64 << 20,
                "heard: V8 failed a check of its own: ",
                "Start()",
            ),
            // Enough for all threads. The heaps want 4 GiB of addresses and more.
            (3 << 30, "heard: V8 says: ", "Fatal process out of memory"),
        ] {
            let ended = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "--nocapture"])
                .arg("engine::tests::why_v8_cannot_start_is_heard")
                .env(ROOM, room.to_string())
                .output()
                .unwrap();
            assert_eq!(ended.status.code(), Some(HEARD), "{ended:?}");
            let said = String::from_utf8(ended.stderr).unwrap();
            assert!(said.starts_with(begin), "{said}");
            assert!(said.contains(reason), "{said}");
        }
    }

    #[test]
    fn only_v8s_words_for_a_long_array_spare_the_process() {
        let long = b"Fatal JavaScript invalid size error 268435456 (see crbug.com/1201626)";
        assert_eq!(meaning(HEADER, false), Meaning::None);
        assert_eq!(meaning(long, true), Meaning::TooLong);
        assert_eq!(meaning(long, false), Meaning::Fatal);
        for other in [
            &b"Aborting on stack overflow"[..],
            b"Invalid FixedArray size 5",
            b" Fatal JavaScript invalid size error 5",
            HEADER,
            b"",
        ] {
            assert_eq!(meaning(other, true), Meaning::Fatal);
        }
        let memory = b"\n\n#\n# Fatal process out of memory: Zone\n#";
        assert_eq!(meaning(memory, false), Meaning::Fatal);
        let failed = b"\n#\n# Fatal error in v8::Context::New\n# no\n#\n\n";
        assert_eq!(meaning(failed, false), Meaning::Fatal);
        assert_eq!(meaning(b"\n#\n", false), Meaning::None);
        assert_eq!(
            meaning(b"setup.js:0: Uncaught Error: Fatal\n", false),
            Meaning::None
        );
    }
}
