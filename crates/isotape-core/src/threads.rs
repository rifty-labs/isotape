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
/// take 7 ms if a program has arranged it so, and the next run is not to begin with it. Runs on other threads can still
/// wait in `malloc` meanwhile. It is not done after each run because a small one takes some 5% longer then.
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
                after_run(among_strangers);
                IDLE.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(sender.clone());
                // `sender` lives as long as this loop, so the thread never ends, as `guard_stack`
                // wants it.
                (among_strangers, body) = wait(&jobs, IDLE_AFTER, || ());
            }
        })
        .map(|_| ())
}

fn after_run(among_strangers: bool) {
    if among_strangers {
        malloc::empty_cache();
    }
}

/// `emptied` is for the test: it is called when the thread has waited for `idle_after` and has given back its blocks.
fn wait(jobs: &Receiver<Job>, idle_after: Duration, emptied: impl FnOnce()) -> Job {
    jobs.recv_timeout(idle_after).unwrap_or_else(|_| {
        malloc::empty_cache();
        emptied();
        jobs.recv().expect("the thread holds a sender itself")
    })
}

#[cfg(all(test, feature = "ptrcomp"))]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::run::tests::is_alone;

    /// Also what V8 frees for no program stays.
    fn fill_cache() {
        malloc::make_cache();
        for size in (1..=32).map(|step| step * 16) {
            let blocks: Vec<_> = (0..300).map(|_| Vec::<u8>::with_capacity(size)).collect();
            drop(blocks);
        }
        let full = malloc::kept_by_this_thread();
        assert!(full > 60_000, "{full}");
    }

    #[test]
    fn what_a_run_leaves_stays_for_the_next_one_but_not_among_strangers_nor_without_one() {
        engine::start(engine::abort);
        thread::spawn(|| {
            malloc::empties_by_itself();
            let (sender, jobs) = mpsc::channel::<Job>();
            let job = || (false, Box::new(|| ()) as Box<_>);

            fill_cache();
            after_run(false);
            sender.send(job()).unwrap();
            // It is there already.
            wait(&jobs, Duration::ZERO, || panic!("nothing to wait for")).1();
            assert!(malloc::kept_by_this_thread() > 60_000);

            after_run(true);
            assert_eq!(malloc::kept_by_this_thread(), 0);

            fill_cache();
            let mut left = None;
            let come = || {
                left = Some(malloc::kept_by_this_thread());
                sender.send(job()).unwrap();
            };
            wait(&jobs, Duration::ZERO, come).1();
            assert_eq!(left, Some(0));
        })
        .join()
        .unwrap();
    }

    /// In a process of its own: other tests use these threads too.
    #[test]
    fn no_run_among_strangers_finds_what_the_one_before_has_left() {
        if !is_alone("threads::tests::no_run_among_strangers_finds_what_the_one_before_has_left") {
            return;
        }
        let mut seen = HashSet::new();
        loop {
            let (sender, answer) = mpsc::channel();
            let job = move || {
                let before = malloc::kept_by_this_thread();
                fill_cache();
                sender.send((thread::current().id(), before)).unwrap();
            };
            run(true, job).unwrap();
            let (thread, before) = answer.recv().unwrap();
            // Until one comes again. To wait for the next run takes a few.
            if !seen.insert(thread) {
                assert!(before < 20_000, "{before}");
                break;
            }
        }
    }
}
