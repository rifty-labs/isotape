//! What the service gives the process to keep is no reason to stop one. Alone in its file, and so in its process: there
//! is one bound for all.
#![cfg(feature = "ptrcomp")]

mod common;

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use common::{Ended, Outcome, program, small};
use isotape_core::{
    Input, KeptText, Limits, Lost, Outlet, Program, Setup, SharedBytes, SharedBytesById, Snapshot,
};
use isotape_protocol::{KeepReady, Violation};

const MIB: usize = 1024 * 1024;

/// How often the process was found to have more than 300 MiB, and how often somebody looked.
static LOOKS: AtomicU32 = AtomicU32::new(0);
static ALL_LOOKS: AtomicU32 = AtomicU32::new(0);

fn held() -> io::Result<u64> {
    let held = asks_the_system();
    ALL_LOOKS.fetch_add(1, Ordering::Relaxed);
    if held > 300 * MIB as u64 {
        LOOKS.fetch_add(1, Ordering::Relaxed);
    }
    Ok(held)
}

#[cfg(target_os = "linux")]
fn asks_the_system() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let kib = |name: &str| {
        let line = status
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .unwrap();
        line.trim().trim_end_matches(" kB").parse::<u64>().unwrap()
    };
    (kib("RssAnon:") + kib("VmSwap:") + kib("VmPTE:")) * 1024
}

#[cfg(target_os = "macos")]
fn asks_the_system() -> u64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage_info_v0>::zeroed();
    // SAFETY: this version of the question writes one `rusage_info_v0`, for which all zeros is a valid value too.
    let usage = unsafe {
        let id = libc::getpid();
        let answer = libc::proc_pid_rusage(id, libc::RUSAGE_INFO_V0, usage.as_mut_ptr().cast());
        assert_eq!(answer, 0);
        usage.assume_init()
    };
    usage.ri_phys_footprint
}

struct Line(mpsc::Sender<String>);

impl Outlet for Line {
    fn call(&self, _: u32, _: &mut Vec<u8>) {
        unreachable!("no host functions");
    }
    fn leaving(&self, _: Lost) {
        eprintln!("a program was lost");
        std::process::abort();
    }
    fn worn_out(&self, by: u32) {
        self.0.send(format!("worn out by {by}")).unwrap();
    }
    fn ended(&self, body: Vec<u8>) {
        let end = match Ended::read(&body).outcome {
            Outcome::Limit(limit) => limit.into(),
            Outcome::Cancelled => "cancelled".into(),
            other => format!("{other:?}"),
        };
        self.0.send(end).unwrap();
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("{violation}")
    }
}

/// Lets `program`, which has no end, run until enough looks have found the process large to stop it.
#[track_caller]
fn goes_on(program: Program) {
    let (said, hears) = mpsc::channel();
    let before = LOOKS.load(Ordering::Relaxed);
    let all_before = ALL_LOOKS.load(Ordering::Relaxed);
    let run = isotape_core::start(program, Line(said)).unwrap();
    while LOOKS.load(Ordering::Relaxed) < before + 4 {
        assert!(
            ALL_LOOKS.load(Ordering::Relaxed) < all_before + 100,
            "what should be there is gone"
        );
        if let Ok(end) = hears.try_recv() {
            panic!("{end}");
        }
        std::thread::yield_now();
    }
    run.cancel();
    assert_eq!(hears.recv().unwrap(), "cancelled");
}

/// `program`, which has no end, is stopped for the memory of the process.
fn ends(program: Program) {
    let (said, hears) = mpsc::channel();
    let before = LOOKS.load(Ordering::Relaxed);
    let run = isotape_core::start(program.tenant(7), Line(said)).unwrap();
    // In this order: nobody may come to a process that all have to leave.
    for expected in ["worn out by 0", "process-memory"] {
        let says = loop {
            assert!(LOOKS.load(Ordering::Relaxed) < before + 40, "it goes on");
            match hears.try_recv() {
                Ok(says) => break says,
                Err(_) => std::thread::yield_now(),
            }
        };
        assert_eq!(says, expected);
    }
    drop(run);
}

/// An environment that takes 304 MiB of the heaps once it is loaded, and is stored in less than one. The process keeps an isolate
/// with it for the next run.
fn loaded_ahead() -> Snapshot {
    let large = || Limits {
        heap_bytes: 512 * MIB,
        ..small()
    };
    let code = "globalThis.rows = Array.from({ length: 19 }, () => new Array(4 << 20).fill(null))";
    let state = common::state_of(Setup::new(code).limits(large()));
    isotape_core::keep_a_spare(|_| std::process::abort());
    isotape_core::keep_a_spare_beside(8);
    let is_there = (0..3).any(|_| {
        let run = program("export default rows.length").snapshot(&state);
        let run = run.limits(large()).keep_ready(KeepReady::Everything);
        common::try_run(run).unwrap().assert_value("19");
        isotape_core::has_spare()
    });
    assert!(is_there);
    state
}

/// Memory of the process that nobody knows of.
struct Unknown(*mut libc::c_void, usize);

fn unknown_bytes(bytes: usize) -> Unknown {
    // SAFETY: a new private mapping, which nothing else uses.
    let start = unsafe {
        let (read, private) = (
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
        );
        let start = libc::mmap(std::ptr::null_mut(), bytes, read, private, -1, 0);
        assert_ne!(start, libc::MAP_FAILED);
        std::slice::from_raw_parts_mut(start.cast::<u8>(), bytes).fill(1);
        start
    };
    Unknown(start, bytes)
}

impl Drop for Unknown {
    fn drop(&mut self) {
        // SAFETY: the whole mapping, which nobody uses any more.
        unsafe { libc::munmap(self.0, self.1) };
    }
}

#[test]
fn nobody_stops_for_what_the_service_keeps_in_the_process() {
    let limits = || Limits {
        array_buffer_bytes: 8 * MIB,
        // Each ends by the test.
        wall_time: Duration::from_secs(600),
        cpu_time: Duration::from_secs(600),
        ..small()
    };
    // Before there is a bound: these runs have more on their heaps than it gives them.
    let state = loaded_ahead();

    // 150 MiB and its buffers: far less than each of the things below, and enough for a debug build of the tests.
    let without_heap = -limits().heap_bytes.cast_signed();
    isotape_core::bound_process_at(150 * MIB.cast_signed(), without_heap, held);

    goes_on(program("while (true);").limits(limits()));
    assert!(isotape_core::has_spare());
    drop(state);
    assert!(!isotape_core::has_spare());

    let kept = KeptText::from("a".repeat(300 * MIB).as_str());
    goes_on(program("while (true);").limits(limits()));
    drop(kept);

    // They are the service's, whoever uses them. On Linux they are no memory of the process alone. The program gets
    // its own copy of each page.
    let mut by_id = SharedBytesById::default();
    by_id.insert(7, SharedBytes::new(&vec![1; 300 * MIB]).unwrap());
    let input = Input::in_message(&Arc::new(vec![12, 7]), 0).shared_bytes(&by_id);
    let code = "export default (bytes) => { bytes.fill(2); while (true); }";
    goes_on(program(code).input(input).limits(limits()));
    drop(by_id);

    looks_once_more_when_nobody_is_there(&limits());

    isotape_core::bound_process_at(150 * MIB.cast_signed(), without_heap, held);
    // And the bound is there. Nobody can be chosen and nobody named: all go, and nothing begins here any more.
    let unknown = unknown_bytes(400 * MIB);
    ends(program("while (true);").limits(limits()));
    drop(unknown);
}

/// What stays is looked for when nobody is there any more.
fn looks_once_more_when_nobody_is_there(limits: &Limits) {
    static IS_ANYBODY_THERE: AtomicBool = AtomicBool::new(true);
    static WITH: AtomicU32 = AtomicU32::new(0);
    static WITHOUT: AtomicU32 = AtomicU32::new(0);
    isotape_core::bound_process_at(0, 0, || {
        let is_there = IS_ANYBODY_THERE.load(Ordering::Relaxed);
        let looks = if is_there { &WITH } else { &WITHOUT };
        looks.fetch_add(1, Ordering::Relaxed);
        Ok(0)
    });
    // It can come before we have heard the end and said so. Then the next one shows it.
    let comes = (0..60).any(|_| {
        IS_ANYBODY_THERE.store(true, Ordering::Relaxed);
        let before = WITH.load(Ordering::Relaxed);
        let (said, hears) = mpsc::channel();
        let program = program("while (true);").limits(limits.clone());
        let run = isotape_core::start(program, Line(said)).unwrap();
        while WITH.load(Ordering::Relaxed) == before {
            std::thread::yield_now();
        }
        run.cancel();
        assert_eq!(hears.recv().unwrap(), "cancelled");
        IS_ANYBODY_THERE.store(false, Ordering::Relaxed);
        let ended = Instant::now();
        while WITHOUT.load(Ordering::Relaxed) == 0 && ended.elapsed() < Duration::from_secs(1) {
            std::thread::yield_now();
        }
        WITHOUT.load(Ordering::Relaxed) > 0
    });
    assert!(comes);
}
