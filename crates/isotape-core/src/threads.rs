//! Threads for runs. Each takes one run after another; one that is busy costs a new thread.

use std::io;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use crate::{engine, malloc, sys};

/// V8 lets JavaScript use just under 1 MiB of it; the rest is for V8's own and our calls.
pub(crate) const STACK_BYTES: usize = 4 * 1024 * 1024;

/// A thread that has had nothing to do for so long gives back the blocks that `malloc` keeps for it. Pages that a program
/// has chosen go with them, see [`malloc::empty_cache`]. Not after each run: a small one took some 3% longer then.
const IDLE_AFTER: Duration = Duration::from_secs(1);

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
                job = next(&jobs, IDLE_AFTER, malloc::empty_cache);
            }
        })
        .map(|_| ())
}

/// Waits for the next job, and does `when_idle` if there is none for `idle_after`.
fn next(jobs: &Receiver<Job>, idle_after: Duration, when_idle: impl FnOnce()) -> Job {
    jobs.recv_timeout(idle_after).unwrap_or_else(|_| {
        when_idle();
        jobs.recv().expect("we hold a sender ourselves")
    })
}

#[cfg(all(test, feature = "ptrcomp"))]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// Else a program could leave pages with the thread that nobody pays for, for as long as the process is there.
    #[test]
    fn an_idle_thread_keeps_no_blocks_of_the_run_before() {
        assert!(malloc::cache_per_thread());
        let run = || {
            let _owner = malloc::Owner::enter(Arc::new(malloc::Account::of(1)));
            for size in (1..=32).map(|step| step * 16) {
                let blocks: Vec<_> = (0..300).map(|_| Vec::<u8>::with_capacity(size)).collect();
                drop(blocks);
            }
            malloc::kept_by_this_thread()
        };
        let (busy, idle) = thread::spawn(move || {
            let (sender, jobs) = mpsc::channel::<Job>();
            let kept = run();
            assert!(kept > 60_000, "{kept}");
            // One that is there already does not wait for the cache.
            sender.send(Box::new(|| ())).unwrap();
            next(&jobs, Duration::ZERO, || panic!("there is a job"))();
            let busy = malloc::kept_by_this_thread();
            let mut idle = 0;
            next(&jobs, Duration::ZERO, || {
                malloc::empty_cache();
                idle = malloc::kept_by_this_thread();
                sender.send(Box::new(|| ())).unwrap();
            })();
            (busy, idle)
        })
        .join()
        .unwrap();
        assert!(busy > 60_000, "{busy}");
        assert_eq!(idle, 0);
    }
}
