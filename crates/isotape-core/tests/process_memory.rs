//! What the process holds for others than programs is no reason to stop one. Alone in its file, and so in its process: there
//! is one bound for all.
#![cfg(all(feature = "ptrcomp", target_os = "linux"))]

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
    let status = std::fs::read_to_string("/proc/self/status")?;
    let kib = |name: &str| {
        let line = status
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .unwrap();
        line.trim().trim_end_matches(" kB").parse::<u64>().unwrap()
    };
    let held = (kib("RssAnon:") + kib("VmSwap:") + kib("VmPTE:")) * 1024;
    if held > 300 * MIB as u64 {
        LOOKS.fetch_add(1, Ordering::Relaxed);
    }
    Ok(held)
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

#[test]
fn nobody_stops_for_what_the_service_keeps_in_the_process() {
    // 100 MiB: far less than each of the things below, and enough for a debug build of the tests. The machine code of
    // JavaScript counts with the 512 MiB it can have, and there is next to none here.
    isotape_core::bound_process_at((100 - 512) * MIB.cast_signed(), held);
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

    // Its own copy of each page.
    let mut by_id = SharedBytesById::default();
    by_id.insert(7, SharedBytes::new(&vec![1; 300 * MIB]).unwrap());
    let input = Input::in_message(&Arc::new(vec![12, 7]), 0).shared_bytes(&by_id);
    let code = "export default (bytes) => { bytes.fill(2); while (true); }";
    goes_on(program(code).input(input).limits(limits()));

    // And the bound is there: nobody knows of this.
    // SAFETY: a new private mapping, which nothing else uses.
    let unknown = unsafe {
        let (read, private) = (
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
        );
        let start = libc::mmap(std::ptr::null_mut(), 300 * MIB, read, private, -1, 0);
        assert_ne!(start, libc::MAP_FAILED);
        std::slice::from_raw_parts_mut(start.cast::<u8>(), 300 * MIB)
    };
    unknown.fill(1);
    let (said, hears) = mpsc::channel();
    let run = isotape_core::start(
        program("while (true);").limits(limits()).tenant(7),
        Line(said),
    )
    .unwrap();
    let mut both = [hears.recv().unwrap(), hears.recv().unwrap()];
    drop(run);
    both.sort();
    // The program has done nothing, so there is nobody to choose and nobody to name. All go, and nothing begins here any more.
    assert_eq!(both, ["process-memory", "worn out by 0"]);
}
