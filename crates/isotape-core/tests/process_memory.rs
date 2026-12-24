//! What the process holds for others than programs is no reason to stop one. Alone in its file, and so in its process: there
//! is one bound for all.
#![cfg(all(feature = "ptrcomp", target_os = "linux"))]

mod common;

use std::hint::black_box;
use std::io;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, mpsc};

use common::{Ended, Outcome, program, small, try_run};
use isotape_core::{
    CountsLarge, Input, Limits, Lost, Outlet, Program, SharedBytes, SharedBytesById,
};
use isotape_protocol::Violation;

#[global_allocator]
static ALLOCATOR: CountsLarge = CountsLarge;

static LOOKS: AtomicU32 = AtomicU32::new(0);

fn held() -> io::Result<u64> {
    LOOKS.fetch_add(1, Ordering::Relaxed);
    let status = std::fs::read_to_string("/proc/self/status")?;
    let kib = |name: &str| {
        let line = status
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .unwrap();
        line.trim().trim_end_matches(" kB").parse::<u64>().unwrap()
    };
    Ok((kib("RssAnon:") + kib("VmSwap:") + kib("VmPTE:")) * 1024)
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
        let Outcome::Limit(limit) = Ended::read(&body).outcome else {
            panic!("no limit")
        };
        self.0.send(limit.into()).unwrap();
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("{violation}")
    }
}

fn run(program: Program) -> Ended {
    try_run(program).unwrap()
}

#[test]
fn nobody_stops_for_what_the_service_keeps_in_the_process() {
    const MIB: usize = 1024 * 1024;
    // 100 MiB: far less than each of the things below, and enough for a debug build of the tests. The machine code of
    // JavaScript counts with the 512 MiB it can have, and there is next to none here.
    isotape_core::bound_process_at((100 - 512) * MIB.cast_signed(), held);
    let limits = || Limits {
        array_buffer_bytes: 8 * MIB,
        ..small()
    };
    let wait = "const until = Date.now() + 700; while (Date.now() < until);";

    // A message, or a text or a state.
    let message = black_box(vec![1_u8; 300 * MIB]);
    let mut grown = Vec::new();
    for _ in 0..300 {
        grown.extend_from_slice(&message[..MIB]);
    }
    let ended = run(program(&format!("{wait} export default 1")).limits(limits()));
    ended.assert_value("1");
    drop(black_box((message, grown)));

    // Its own copy of each page.
    let mut by_id = SharedBytesById::default();
    by_id.insert(7, SharedBytes::new(&vec![1; 300 * MIB]).unwrap());
    let input = Input::in_message(&Arc::new(vec![12, 7]), 0).shared_bytes(&by_id);
    let code = format!(
        "export default (bytes) => {{ bytes.fill(2); {wait} return bytes.length / 2 ** 20 }}"
    );
    let ended = run(program(&code).input(input).limits(limits()));
    ended.assert_value("300");
    assert!(LOOKS.load(Ordering::Relaxed) >= 2);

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
