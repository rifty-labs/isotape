//! What the process holds for others than programs is no reason to stop one. Alone in its file, and so in its process: there
//! is one bound for all.
#![cfg(feature = "ptrcomp")]

mod common;

use std::hint::black_box;
use std::io;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use common::{Ended, Outcome, program, small};
use isotape_core::{
    CountsLarge, Input, Limits, Lost, Outlet, Program, SharedBytes, SharedBytesById,
};
use isotape_protocol::Violation;

#[global_allocator]
static ALLOCATOR: CountsLarge = CountsLarge;

const MIB: usize = 1024 * 1024;

/// How often the process was found to have more than 300 MiB.
static LOOKS: AtomicU32 = AtomicU32::new(0);

fn held() -> io::Result<u64> {
    let held = asks_the_system();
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
    let run = isotape_core::start(program, Line(said)).unwrap();
    while LOOKS.load(Ordering::Relaxed) < before + 4 {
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
    // 100 MiB: far less than each of the things below, and enough for a debug build of the tests. The machine code of
    // JavaScript counts with all that it can have, and there is next to none here.
    let code = if cfg!(target_arch = "aarch64") {
        256
    } else {
        512
    };
    isotape_core::bound_process_at((100 - code) * MIB.cast_signed(), held);
    let limits = || Limits {
        array_buffer_bytes: 8 * MIB,
        // Each ends by the test.
        wall_time: Duration::from_secs(600),
        cpu_time: Duration::from_secs(600),
        ..small()
    };
    // A message, or a text or a state.
    let message = black_box(vec![1_u8; 300 * MIB]);
    let mut grown = Vec::new();
    for _ in 0..300 {
        grown.extend_from_slice(&message[..MIB]);
    }
    goes_on(program("while (true);").limits(limits()));
    drop(black_box((message, grown)));

    // They are the service's, whoever uses them. On Linux they are no memory of the process alone.
    let shared = SharedBytes::new(&vec![1; 300 * MIB]).unwrap();
    let kept = black_box(vec![1_u8; 300 * MIB]);
    goes_on(program("while (true);").limits(limits()));
    drop(kept);

    // Its own copy of each page.
    let mut by_id = SharedBytesById::default();
    by_id.insert(7, shared);
    let input = Input::in_message(&Arc::new(vec![12, 7]), 0).shared_bytes(&by_id);
    let code = "export default (bytes) => { bytes.fill(2); while (true); }";
    goes_on(program(code).input(input).limits(limits()));

    // And the bound is there. Buffers have their part in it, so they do not count as known too, also not if they are the message
    // that they came in. Nobody can be chosen and nobody named: all go, and nothing begins here any more.
    // A `Uint8Array`: 9, its length, and the bytes from a multiple of 8 on.
    let mut message = vec![1; 8 + 200 * MIB];
    message[..8].copy_from_slice(&[9, 0x80, 0x80, 0x80, 0x64, 0, 0, 0]);
    let start = message.as_mut_ptr();
    let input = Input::in_message(&Arc::new(message), 0);
    // SAFETY: `start` is of this message, which nobody else has, and the input goes to one program.
    let input = unsafe { input.in_place(start) };
    let unknown = unknown_bytes(400 * MIB); // Nobody knows of this.
    let limits = Limits {
        array_buffer_bytes: 200 * MIB,
        ..limits()
    };
    let code = "export default (bytes) => { while (bytes); }";
    ends(program(code).input(input).limits(limits));
    drop(unknown);
}
