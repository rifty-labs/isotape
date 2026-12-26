//! Threads for runs. Each takes one run after another; one that is busy costs a new thread.

use std::io;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use crate::{engine, malloc, priority, sys};

/// V8 lets JavaScript use just under 1 MiB of it; the rest is for V8's own and our calls.
pub(crate) const STACK_BYTES: usize = 4 * 1024 * 1024;

/// A thread without a run for so long gives back what `malloc` keeps for it.
const IDLE_AFTER: Duration = Duration::from_secs(1);

type Job = Box<dyn FnOnce() + Send>;

static IDLE: Mutex<Vec<Sender<Job>>> = Mutex::new(Vec::new());

/// Runs `job` on a thread that has nothing else to do. After [`engine::start`].
///
/// The thread keeps for the next job what [`malloc::empty_cache`] would give back, or for [`IDLE_AFTER`].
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
            priority::give_way();
            if let Err(error) = sys::guard_stack() {
                engine::die(format_args!("the system refused to guard a stack: {error}"));
            }
            malloc::empties_by_itself();
            let (sender, jobs) = mpsc::channel::<Job>();
            let mut job = job;
            loop {
                job();
                // Nothing else of the run is left on this thread: a job drops all it owns.
                IDLE.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(sender.clone());
                // `sender` lives as long as this loop, so the thread never ends, as `guard_stack`
                // wants it.
                job = wait(&jobs, IDLE_AFTER, || ());
            }
        })
        .map(|_| ())
}

/// `emptied` is for the test: it is called when the thread has waited for `idle_after` and has given back its blocks.
fn wait(jobs: &Receiver<Job>, idle_after: Duration, emptied: impl FnOnce()) -> Job {
    jobs.recv_timeout(idle_after).unwrap_or_else(|_| {
        // Not in turn: this thread is in the list, so a run can be waiting for it already.
        malloc::empty_cache();
        emptied();
        jobs.recv().expect("the thread holds a sender itself")
    })
}

#[cfg(all(test, feature = "ptrcomp"))]
mod tests {
    use super::*;

    /// Also what V8 frees for no program stays.
    fn fill_cache() {
        malloc::make_cache();
        for size in (1..=32).map(|step| step * 16) {
            let blocks: Vec<_> = (0..300).map(|_| Vec::<u8>::with_capacity(size)).collect();
            drop(blocks);
        }
        let kept = malloc::kept_by_this_thread();
        assert!(kept > malloc::MOST_CACHED / 4, "{kept}");
    }

    #[test]
    fn what_a_run_leaves_stays_for_the_next_one_but_not_without_one() {
        engine::start(engine::abort);
        let (says, hears) = mpsc::channel();
        let test = move || {
            let (sender, jobs) = mpsc::channel::<Job>();
            fill_cache();
            sender.send(Box::new(|| ())).unwrap();
            // It is there already.
            wait(&jobs, Duration::ZERO, || panic!("nothing to wait for"))();
            assert!(malloc::kept_by_this_thread() > malloc::MOST_CACHED / 4);

            let mut left = None;
            let come = || {
                left = Some(malloc::kept_by_this_thread());
                sender.send(Box::new(|| ())).unwrap();
            };
            wait(&jobs, Duration::ZERO, come)();
            assert_eq!(left, Some(0));
            says.send(()).unwrap();
        };
        // On a thread for runs, or it would empty its cache while it fills it.
        run(Box::new(test)).unwrap();
        hears.recv().expect("the thread says what went wrong");
    }

    /// Its next run can be another tenant's than those whose threads empty their caches.
    #[test]
    fn a_thread_that_can_be_given_a_run_waits_for_no_turn() {
        engine::start(engine::abort);
        let (says, hears) = mpsc::channel();
        let mut heard = None;
        malloc::keep_the_turn(|| {
            let idle = move || {
                let (sender, jobs) = mpsc::channel::<Job>();
                let come = || {
                    says.send(()).unwrap();
                    sender.send(Box::new(|| ())).unwrap();
                };
                wait(&jobs, Duration::ZERO, come)();
            };
            run(Box::new(idle)).unwrap();
            // Only so that the test ends if it does wait.
            heard = Some(hears.recv_timeout(Duration::from_secs(20)));
        });
        assert_eq!(heard, Some(Ok(())));
    }
}
