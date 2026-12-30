//! A process whose memory stays past its bound while short programs come one after the other, with breaks between them in
//! which it has none: <https://github.com/rifty-labs/isotape/issues/392>. Alone in its file, and so in its process: there is
//! one bound for all.
//!
//! The watchdog looks at the memory of the process only while programs run. Each program here gets exactly one look: the
//! next one waits in `held` until the program has ended and the next has begun. So no test needs a clock: which look a
//! program gets is counted. Nor does it wait for the break: it is as short as the test likes, see
//! [`isotape_core::breaks_after`].
//!
//! What ended programs leave in a process nobody has shown to be much (#392). Here a mapping of the test stands for it: the
//! bound counts it as it would count any memory of the process, and nothing explains it away.
#![cfg(feature = "ptrcomp")]

mod common;

use std::io;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use common::model::Model;
use common::{Ended, Outcome, small};
use isotape_core::{Answer, Limits, Lost, Outlet, Program};
use isotape_protocol::Violation;

const MIB: usize = 1024 * 1024;

/// How many looks have begun to ask how much the process holds, and how many may.
static LOOKS: AtomicU32 = AtomicU32::new(0);
static MAY_LOOK: AtomicU32 = AtomicU32::new(0);

/// What the system says, once the look may have it.
fn held() -> io::Result<u64> {
    let look = LOOKS.fetch_add(1, Ordering::SeqCst) + 1;
    while look > MAY_LOOK.load(Ordering::SeqCst) {
        thread::yield_now();
    }
    Ok(asks_the_system())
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
    // Nor does the worker find it in gVisor.
    if !status.contains("RssAnon:") {
        return (kib("VmRSS:") + kib("VmSwap:")) * 1024;
    }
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

#[derive(Debug, PartialEq)]
enum Said {
    Call(u32),
    WornOut(u32),
    Ended(Outcome),
}

struct Line(mpsc::Sender<Said>);

impl Outlet for Line {
    fn call(&self, call: u32, _: &mut Vec<u8>) {
        self.0.send(Said::Call(call)).unwrap();
    }
    fn leaving(&self, why: Lost) {
        eprintln!("a program was lost: {why:?}");
        std::process::abort();
    }
    fn worn_out(&self, by: u32) {
        self.0.send(Said::WornOut(by)).unwrap();
    }
    fn ended(&self, body: Vec<u8>) {
        self.0
            .send(Said::Ended(Ended::read(&body).outcome))
            .unwrap();
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("{violation}")
    }
}

/// Waits for an answer, and then comes to its end at once.
fn short() -> Program {
    let code = "export default async (_, { f }) => { await f().catch(() => {}); return 1 }";
    let limits = Limits {
        array_buffer_bytes: 8 * MIB,
        ..small()
    };
    Program::new(code).host_function("f").limits(limits)
}

const DONE: Said = Said::Ended(Outcome::Ok(Model::Number(1.0)));

/// Runs a [`short`] program while the watchdog looks once, and returns what the process said of it, but its call. The next
/// look waits for the next program.
fn with_one_look() -> Vec<Said> {
    let (says, hears) = mpsc::channel();
    let run = isotape_core::start(short(), Line(says)).unwrap();
    // The program runs, so the watchdog watches it.
    let Said::Call(call) = hears.recv().unwrap() else {
        panic!("no call");
    };
    // The look that waits, or the first.
    let look = MAY_LOOK.fetch_add(1, Ordering::SeqCst) + 1;
    // When the next one asks, this one is over, and what it has done is said.
    while LOOKS.load(Ordering::SeqCst) <= look {
        thread::yield_now();
    }
    run.answer(call, Answer::Failed);
    // So the isolate is gone, and the outlet with it.
    drop(run);
    let said: Vec<Said> = hears.iter().collect();
    assert!(said.ends_with(&[DONE]), "{said:?}");
    said
}

/// The program of a tenant comes to its end before a second look, and the next comes after a break. Once the look of before
/// did not count after a break, and so the process took such programs for as long as the tenant liked, whatever it held.
#[test]
fn a_process_found_past_its_bound_before_and_after_a_break_takes_no_more_runs() {
    // 150 MiB beside the limits of the run: enough for a debug build of the tests.
    let without_heap = -small().heap_bytes.cast_signed();
    isotape_core::bound_process_at(150 * MIB.cast_signed(), without_heap, held);
    isotape_core::breaks_after(Duration::ZERO);

    // Whatever the process holds in a break, it is reused if that has gone when the next program is there.
    let left = unknown_bytes(400 * MIB);
    assert_eq!(with_one_look(), [DONE]);
    drop(left);
    assert_eq!(with_one_look(), [DONE]);

    // Past the bound once is nothing: memory comes and goes.
    let left = unknown_bytes(400 * MIB);
    assert_eq!(with_one_look(), [DONE]);
    // Twice is enough, with a break between them. Nobody has to stop for that look: the program that has just come ends as it
    // would have. The process names nobody.
    assert_eq!(with_one_look(), [Said::WornOut(0), DONE]);

    // The next one goes to another process.
    let (says, hears) = mpsc::channel();
    drop(isotape_core::start(short(), Line(says)).unwrap());
    let said: Vec<Said> = hears.iter().collect();
    assert_eq!(said, [Said::Ended(Outcome::NotBegun)]);
    drop(left);
    MAY_LOOK.store(u32::MAX, Ordering::SeqCst);
}
