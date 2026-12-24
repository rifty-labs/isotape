//! Threads for runs. Each takes one run after another; one that is busy costs a new thread.

use std::io;
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, PoisonError};
use std::thread;

use crate::{engine, sys};

/// V8 lets JavaScript use just under 1 MiB of it; the rest is for V8's own and our calls.
pub(crate) const STACK_BYTES: usize = 4 * 1024 * 1024;

type Job = Box<dyn FnOnce() + Send>;

static IDLE: Mutex<Vec<Sender<Job>>> = Mutex::new(Vec::new());

/// Runs `job` on a thread that has nothing else to do.
pub(crate) fn run(job: Job) -> io::Result<()> {
    let idle = IDLE.lock().unwrap_or_else(PoisonError::into_inner).pop();
    // It waits for a job as long as it is in the list, so sending cannot fail.
    let job = match idle {
        None => job,
        Some(thread) => match thread.send(job) {
            Ok(()) => return Ok(()),
            Err(mpsc::SendError(job)) => job,
        },
    };
    thread::Builder::new()
        .name("isotape-run".into())
        .stack_size(STACK_BYTES)
        .spawn(move || {
            if let Err(error) = sys::guard_stack() {
                engine::die(format_args!("the system refused to guard a stack: {error}"));
            }
            let (sender, jobs) = mpsc::channel::<Job>();
            let mut job = job;
            loop {
                job();
                // Nothing of the run is left on this thread: a job drops all it owns.
                IDLE.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(sender.clone());
                // `sender` lives as long as this loop, so the thread never ends, as `guard_stack`
                // wants it.
                job = jobs.recv().expect("we hold a sender ourselves");
            }
        })
        .map(|_| ())
}
