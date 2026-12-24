//! Threads for runs. Each takes one run after another; one that is busy costs a new thread.

use std::io;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use crate::{engine, malloc, sys};

/// V8 lets JavaScript use just under 1 MiB of it; the rest is for V8's own and our calls.
pub(crate) const STACK_BYTES: usize = 4 * 1024 * 1024;

/// A thread without a run for so long gives back what `malloc` keeps for it.
const IDLE_AFTER: Duration = Duration::from_secs(1);

/// Whether it is a run [among strangers](crate::Program::among_strangers), and what to do.
type Job = (bool, Box<dyn FnOnce() + Send>);

static IDLE: Mutex<Vec<Sender<Job>>> = Mutex::new(Vec::new());

/// Runs `body` on a thread that has nothing else to do. After [`engine::start`].
///
/// `malloc` keeps blocks that a run has freed for the next one on the thread, and with them pages that a program can
/// choose, see [`malloc::empty_cache`]. Not `among_strangers`: there they go before the thread is free for others. That can
/// take 7 ms if a program has arranged it so, and nobody else is to wait for it. It is not done after each run because a
/// small one takes some 5% longer then.
pub(crate) fn run(among_strangers: bool, body: impl FnOnce() + Send + 'static) -> io::Result<()> {
    let job: Job = (among_strangers, Box::new(body));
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
            malloc::empties_by_itself();
            let (sender, jobs) = mpsc::channel::<Job>();
            let (mut among_strangers, mut body) = job;
            loop {
                body();
                // Nothing else of the run is left on this thread: a job drops all it owns.
                if among_strangers {
                    malloc::empty_cache();
                }
                IDLE.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(sender.clone());
                // `sender` lives as long as this loop, so the thread never ends, as `guard_stack`
                // wants it.
                (among_strangers, body) = wait(&jobs, IDLE_AFTER);
            }
        })
        .map(|_| ())
}

fn wait(jobs: &Receiver<Job>, idle_after: Duration) -> Job {
    jobs.recv_timeout(idle_after).unwrap_or_else(|_| {
        malloc::empty_cache();
        jobs.recv().expect("the thread holds a sender itself")
    })
}

#[cfg(all(test, feature = "ptrcomp"))]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::run::tests::is_alone;

    /// Also what V8 frees for no program stays. Returns the bytes.
    fn fill_cache() -> usize {
        for size in (1..=32).map(|step| step * 16) {
            let blocks: Vec<_> = (0..300).map(|_| Vec::<u8>::with_capacity(size)).collect();
            drop(blocks);
        }
        malloc::kept_by_this_thread()
    }

    /// In a process of its own: other tests use these threads too.
    #[test]
    fn a_run_finds_what_the_one_before_has_left_but_not_among_strangers() {
        if !is_alone(
            "threads::tests::a_run_finds_what_the_one_before_has_left_but_not_among_strangers",
        ) {
            return;
        }
        engine::start(engine::abort);
        // On the first thread that comes again.
        let found = |among_strangers| {
            let mut seen = HashSet::new();
            loop {
                let (sender, answer) = mpsc::channel();
                let job = move || {
                    let before = malloc::kept_by_this_thread();
                    let after = fill_cache();
                    sender
                        .send((thread::current().id(), before, after))
                        .unwrap();
                };
                run(among_strangers, job).unwrap();
                let (thread, before, after) = answer.recv().unwrap();
                assert!(after > 60_000, "{after}");
                if !seen.insert(thread) {
                    return before;
                }
            }
        };
        // Not each time if the machine lets a thread wait for a second.
        assert!((0..100).any(|_| found(false) > 60_000));
        // To wait for the next run takes a few.
        let left = found(true);
        assert!(left < 20_000, "{left}");
    }

    #[test]
    fn a_thread_without_a_run_gives_back_what_the_last_one_has_left() {
        engine::start(engine::abort);
        thread::spawn(|| {
            malloc::empties_by_itself();
            let (sender, jobs) = mpsc::channel::<Job>();
            // The other thread may be the faster one, and then nothing has to wait.
            let is_empty_after_a_wait = (0..100).any(|_| {
                let full = fill_cache();
                assert!(full > 60_000, "{full}");
                let sender = sender.clone();
                thread::spawn(move || sender.send((false, Box::new(|| ()))));
                let (_, body) = wait(&jobs, Duration::ZERO);
                body();
                malloc::kept_by_this_thread() < 20_000
            });
            assert!(is_empty_after_a_wait);
        })
        .join()
        .unwrap();
    }
}
