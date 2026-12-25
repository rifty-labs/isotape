//! Runs that wait for the heap of one that has ended. Alone in its file, and so in its process: it
//! takes most of the heap a process has.
#![cfg(feature = "ptrcomp")]

mod common;

use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::Instant;

use common::{Ended, Outcome};
use isotape_core::{Limits, Lost, Outlet, Program, Run};
use isotape_protocol::Violation;

/// Each test needs the whole heap.
fn alone() -> MutexGuard<'static, ()> {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Says its end, and then keeps its isolate until `go_on` says something or is gone.
struct Line {
    ended: mpsc::Sender<Ended>,
    go_on: Option<Mutex<mpsc::Receiver<()>>>,
}

impl Outlet for Line {
    fn call(&self, _: u32, _: &mut Vec<u8>) {
        unreachable!("no host functions");
    }
    fn leaving(&self, _: Lost) {
        unreachable!("every program stops");
    }
    fn worn_out(&self, _: u32) {
        panic!("nothing was left behind");
    }
    fn ended(&self, body: Vec<u8>) {
        // A test that has failed does not hear it.
        _ = self.ended.send(Ended::read(&body));
        if let Some(go_on) = &self.go_on {
            _ = go_on.lock().unwrap().recv();
        }
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("{violation}")
    }
}

fn begin(heap_mib: usize, go_on: Option<mpsc::Receiver<()>>) -> (Run, mpsc::Receiver<Ended>) {
    let (ended, hears) = mpsc::channel();
    let program = Program::new("export default 'done'").limits(Limits {
        heap_bytes: heap_mib << 20,
        ..Limits::default()
    });
    let go_on = go_on.map(Mutex::new);
    let run = isotape_core::start(program, Line { ended, go_on }).unwrap();
    (run, hears)
}

/// A run that has ended and keeps 2 GiB of the heap, until something is sent.
fn ended_with_its_heap() -> mpsc::Sender<()> {
    let (go_on, waits) = mpsc::channel();
    let (_, hears) = begin(2048, Some(waits));
    hears.recv().unwrap().assert_value("\"done\"");
    go_on
}

/// A run that waits has its share for sure once that isolate is gone, so it holds back nobody for whom there is room now.
#[test]
fn a_run_begins_beside_one_that_waits_for_heap() {
    let _alone = alone();
    let go_on = ended_with_its_heap();
    let (_, large) = begin(2048, None);
    let (_, small) = begin(1000, None);
    small.recv().unwrap().assert_value("\"done\"");
    assert_eq!(large.try_recv().err(), Some(mpsc::TryRecvError::Empty));
    go_on.send(()).unwrap();
    large.recv().unwrap().assert_value("\"done\"");
}

/// Else nobody could tell why it took so long: its own time does not begin before.
#[test]
fn a_run_says_how_long_it_waited_for_heap() {
    let _alone = alone();
    let go_on = ended_with_its_heap();
    // There is room for both together, but for neither beside the one that has ended.
    let (_, waits) = begin(1700, None);
    let (cancelled, never_begins) = begin(1700, None);
    let accepted = Instant::now();
    for _ in 0..200_000 {
        thread::yield_now();
    }
    let at_least = accepted.elapsed().as_secs_f64() * 1000.0;
    cancelled.cancel();
    go_on.send(()).unwrap();
    for run in [waits, never_begins] {
        let ended = run.recv().unwrap();
        assert!(ended.waited_ms >= at_least, "{ended:?}, not {at_least}");
    }
}

/// What it would have had is free again.
#[test]
fn a_run_that_waits_for_heap_can_be_cancelled() {
    let _alone = alone();
    let go_on = ended_with_its_heap();
    let (waits, large) = begin(2048, None);
    waits.cancel();
    let ended = large.recv().unwrap();
    assert_eq!(ended.outcome, Outcome::Cancelled);
    assert_eq!((ended.wall_ms, ended.cpu_ms), (0.0, 0.0));
    // Refused if the other one still counted.
    let (_, next) = begin(2048, None);
    go_on.send(()).unwrap();
    next.recv().unwrap().assert_value("\"done\"");
}
