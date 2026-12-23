use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::Error;
use crate::control::Control;
use crate::engine::{self, HeapShare};
use crate::ops::SharedOutput;
use crate::outcome::{Limit, Outcome, Report};
use crate::program::Program;
use crate::run;

/// V8 lets JavaScript use just under 1 MiB of it; the rest is for V8's own and our calls.
const STACK_BYTES: usize = 4 * 1024 * 1024;

/// How long a program may take to stop once its wall time is over. V8 stops JavaScript at
/// once, but a few of its own functions, such as `indexOf` on an object that claims a length
/// of 2^53, loop without ever looking. Those programs are left behind on their thread.
pub const STOP_GRACE: Duration = Duration::from_secs(1);

/// Runs programs one after another on a thread of its own, each in a fresh isolate.
///
/// Workers are independent: use as many as you want programs to run at once. After a program
/// that reached a limit, or was given up, the worker takes the next one.
///
/// **A program can end the whole process**, and every other program in it. Do not run a `Worker`
/// in a process that you cannot afford to lose. V8 ends it, and lets nobody step in,
///
/// - when it is asked for an array longer than it can make, as in
///   `'a'.repeat(2 ** 28).split('')` (<https://github.com/rifty-labs/isotape/issues/11>);
/// - when a program starts while others fill the 4 GiB all heaps share, which takes four that
///   hold a string of 1 GiB each (<https://github.com/rifty-labs/isotape/issues/3>).
///
/// ```
/// use isotape_core::{Limit, Limits, Outcome, Program, Worker};
/// use std::time::Duration;
///
/// let mut worker = Worker::new();
///
/// let endless = Program::new("while (true) {}").limits(Limits {
///     wall_time: Duration::from_millis(50),
///     ..Limits::default()
/// });
/// assert_eq!(worker.run(&endless)?.outcome, Outcome::Limit(Limit::WallTime));
///
/// let next = Program::new("'still ' + 'here'");
/// assert_eq!(worker.run(&next)?.outcome, Outcome::Value(Some("\"still here\"".into())));
/// # Ok::<(), isotape_core::Error>(())
/// ```
#[derive(Default)]
pub struct Worker {
    /// Started by the first run, and again after a run whose thread was lost.
    thread: Option<RunThread>,
}

struct RunThread {
    jobs: mpsc::Sender<Job>,
    handle: JoinHandle<()>,
}

pub(crate) struct Job {
    pub(crate) program: Program,
    pub(crate) heap: HeapShare,
    pub(crate) control: Arc<Control>,
    pub(crate) output: SharedOutput,
    pub(crate) reply: SyncSender<Report>,
}

impl Worker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs `program` and waits for its outcome: until its isolate is made, then for its wall
    /// time and at most [`STOP_GRACE`] more.
    pub fn run(&mut self, program: &Program) -> Result<Report, Error> {
        program.check()?;
        let control = Arc::new(Control::new(program.limits.wall_time));
        let output = SharedOutput::new(program.limits.output_bytes);
        let (reply, reports) = mpsc::sync_channel(1);
        let job = Job {
            program: program.clone(),
            heap: HeapShare::take(program.limits.heap_bytes)?,
            control: control.clone(),
            output: output.clone(),
            reply,
        };
        self.thread()?
            .jobs
            .send(job)
            .map_err(|_| Error::RunThreadPanicked)?;

        // The time counts from the start of the program, which is later than this. We look when
        // that was only after a first wait, so that a run that ends in time wakes us once.
        let mut left = control.time_left();
        let received = loop {
            match reports.recv_timeout(left) {
                Err(RecvTimeoutError::Timeout) => {}
                received => break received,
            }
            left = control.time_left();
            if left.is_zero() {
                control.stop(Limit::WallTime);
                break reports.recv_timeout(STOP_GRACE);
            }
        };
        let report = match received {
            Ok(report) => report,
            Err(RecvTimeoutError::Timeout) => Report {
                outcome: Outcome::Limit(control.stopped().unwrap_or(Limit::WallTime)),
                output: output.take(),
                leaked: true,
            },
            Err(RecvTimeoutError::Disconnected) => {
                self.thread = None;
                return Err(Error::RunThreadPanicked);
            }
        };
        if report.leaked {
            // That thread is of no use for another program, and may never end.
            self.thread = None;
        }
        Ok(report)
    }

    fn thread(&mut self) -> Result<&RunThread, Error> {
        if self.thread.is_none() {
            engine::start();
            let (jobs, queue) = mpsc::channel::<Job>();
            let handle = thread::Builder::new()
                .name("isotape-run".into())
                .stack_size(STACK_BYTES)
                .spawn(move || {
                    for job in queue {
                        run::run(job);
                    }
                })
                .map_err(|error| Error::System("a thread", error))?;
            self.thread = Some(RunThread { jobs, handle });
        }
        Ok(self.thread.as_ref().expect("set above"))
    }
}

impl Drop for Worker {
    /// Waits until the thread is gone, so that none is inside V8 when the process ends.
    fn drop(&mut self) {
        if let Some(RunThread { jobs, handle }) = self.thread.take() {
            drop(jobs);
            // A panic there was reported by `run` already.
            let _ = handle.join();
        }
    }
}
