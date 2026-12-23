//! The worker's life: V8 up, the lock on, then messages until the pipe ends.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Mutex, MutexGuard, PoisonError};
use std::thread::{self, Thread};
use std::time::Duration;

use isotape_core::{Answer, Input, Limits, Outlet, Program, Run, Text};
use isotape_protocol::{
    self as protocol, Code, FrameReader, Kind, Session, Start, ToWorker, Unavailable, Violation,
    write_hello, write_unavailable,
};

use isotape_sandbox::{Closed, close_inherited};

use crate::end::{end, exit, say};
use crate::outbox::Outbox;

/// How long the other runs may go on after a program that did not stop. docs/protocol.md has it too.
const LEAVE_WITHIN: Duration = Duration::from_secs(10);

/// A program is lost: `Worker::leave` ends the process [`LEAVE_WITHIN`] after this.
static LEAVES: AtomicBool = AtomicBool::new(false);

/// `Worker::leave` runs. A thread allocates while it starts, and a lost program can make that
/// impossible.
static READY: Barrier = Barrier::new(2);

/// What the thread that reads the pipe and the threads of the runs share.
struct Worker {
    /// Is there from the start, and touches nothing that others can hold.
    leave: Thread,
    open: Mutex<Open>,
    outbox: Outbox,
}

/// Messages about runs are sent under this lock, so that nothing about a run comes after its end.
/// Sending does not wait for the service.
#[derive(Default)]
struct Open {
    session: Session,
    runs: HashMap<u32, Run>,
}

impl Worker {
    fn lock(&self) -> MutexGuard<'_, Open> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The way of one run to the service.
struct Line {
    worker: &'static Worker,
    run: u32,
}

impl Outlet for Line {
    fn call(&self, call: u32, body: &mut Vec<u8>) {
        let mut open = self.worker.lock();
        // False if the run was given up a moment ago.
        if open.session.called(self.run, call) {
            self.worker.outbox.send(Kind::Call, self.run, body);
        }
    }

    fn leaving(&self) {
        // First of all, and without a lock: the lost thread may hold one of V8's, and others may
        // wait for it with one of ours. It may also hold the one of `malloc`, so nothing up to here
        // may allocate. Starting a thread would.
        LEAVES.store(true, Ordering::Release);
        self.worker.leave.unpark();
        let mut open = self.worker.lock();
        if open.session.leave() {
            self.worker.outbox.send_first(Kind::Leaving, 0);
            say("a program did not stop when told, or V8 could not go on with it");
        }
    }

    fn ended(&self, mut body: Vec<u8>) {
        let mut open = self.worker.lock();
        let run = open.runs.remove(&self.run);
        if open.session.ended(self.run) {
            self.worker.outbox.send(Kind::Ended, self.run, &mut body);
        }
        drop(open);
        drop(run);
    }

    fn broken(&self, violation: Violation) -> ! {
        end(&violation.to_string())
    }
}

/// [`isotape_sandbox::lock_down`], but for the program in `unlocked.rs`.
pub type Lock = unsafe fn(Closed) -> Result<(), isotape_sandbox::Unavailable>;

/// `shared` if tenants that do not trust each other share this process.
pub fn serve(lock_down: Lock, shared: bool) -> ! {
    allow_reports();
    std::panic::set_hook(Box::new(|panic| {
        end(&format!(
            "this is a bug in isotape, please report it: {panic}"
        ))
    }));
    // SAFETY: the service gives descriptors 0 and 1 to this process for the protocol, and nothing
    // else here uses them.
    let (input, output) = unsafe { (File::from_raw_fd(0), File::from_raw_fd(1)) };
    let errors = io::stderr();
    // Before V8 starts its threads. They open files, and one closed under them would let them close shared
    // bytes later that got its number.
    // SAFETY: nothing here has opened a descriptor yet, and the process uses no other it was started with.
    // Nothing has looked at the environment.
    let closed = unsafe { close_inherited(&[input.as_fd(), output.as_fd(), errors.as_fd()]) };
    isotape_core::start_v8(end);
    // The lock forbids this change later.
    if let Err(error) = do_not_wait(&output) {
        end(&format!("descriptor 1 is not a pipe to write to: {error}"));
    }
    // SAFETY: the process uses no environment from here on. V8's threads and one of the core are the
    // only others, and they do not either. Nothing made an io_uring, a shared mapping of a file or a
    // thread with descriptors of its own.
    let locked = closed.and_then(|closed| unsafe { lock_down(closed) });
    let leave = thread::Builder::new()
        .name("isotape-leave".into())
        .stack_size(64 * 1024)
        .spawn(|| {
            READY.wait();
            while !LEAVES.load(Ordering::Acquire) {
                thread::park();
            }
            thread::sleep(LEAVE_WITHIN);
            exit(1)
        })
        .unwrap_or_else(|error| end(&format!("the system refused a thread: {error}")));
    READY.wait();
    let worker: &'static Worker = Box::leak(Box::new(Worker {
        leave: leave.thread().clone(),
        open: Mutex::default(),
        outbox: Outbox::new(output),
    }));
    if let Err(unavailable) = locked {
        let why = unavailable.to_string();
        let mut body = write_unavailable(Unavailable::Sandbox, &why);
        // The service needs the greeting first to know who says it.
        worker.outbox.send(Kind::Hello, 0, &mut write_hello());
        worker.outbox.send(Kind::Unavailable, 0, &mut body);
        end(&why);
    }
    let writer = thread::Builder::new()
        .name("isotape-write".into())
        .stack_size(256 * 1024)
        .spawn(|| worker.outbox.write_out());
    if let Err(error) = writer {
        end(&format!("the system refused a thread: {error}"));
    }
    worker.outbox.send(Kind::Hello, 0, &mut write_hello());
    read(worker, input, shared)
}

/// The lock reports a forbidden call by SIGSYS. Whoever started this process may have blocked it, and
/// V8's threads will have the mask of this one.
fn allow_reports() {
    // SAFETY: both calls get a set that lives as long as they run, and the first one fills it.
    unsafe {
        let mut signals = std::mem::zeroed();
        libc::sigemptyset(&mut signals);
        libc::sigaddset(&mut signals, libc::SIGSYS);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &signals, std::ptr::null_mut());
    }
}

fn do_not_wait(pipe: &File) -> io::Result<()> {
    let fd = pipe.as_raw_fd();
    // SAFETY: `fd` is open, and these change nothing but a flag of it.
    let changed = unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    };
    if changed {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Reads until the service closes the pipe. Never waits for a program.
fn read(worker: &'static Worker, input: File, shared: bool) -> ! {
    let mut texts: HashMap<u32, Text> = HashMap::new();
    let mut reader = FrameReader::new(input);
    loop {
        let header = match reader.next_frame() {
            Ok(Some(header)) => header,
            Ok(None) => exit(0),
            Err(error) => end(&error.to_string()),
        };
        let checked = worker.lock().session.check(&header);
        match checked {
            Ok(Kind::Prepare) => end(&not_yet("prepare")),
            Ok(Kind::Bytes) => end(&not_yet("bytes")),
            Ok(Kind::Environment) => end(&not_yet("environment")),
            Ok(_) => {}
            Err(violation) => end(&violation.to_string()),
        }
        let body = match reader.body(header, u32::MAX) {
            Ok(Some(body)) => Arc::new(body),
            Ok(None) => continue,
            Err(error) => end(&error.to_string()),
        };
        let received = worker.lock().session.receive(&header, &body);
        let message = match received {
            Ok(Some(message)) => message,
            // About a run that has ended meanwhile.
            Ok(None) => continue,
            Err(violation) => end(&violation.to_string()),
        };
        let id = header.id;
        match message {
            ToWorker::Hello => {}
            ToWorker::Text(text) => {
                texts.insert(id, Text::in_message(&body, text));
            }
            ToWorker::Release => {
                texts.remove(&id);
            }
            ToWorker::Start(start) => {
                let mut program = program(&body, &start, &texts);
                if shared {
                    program = program.coarse_clock();
                }
                // The run may end before it is in the map: its end waits for the lock.
                let mut open = worker.lock();
                match isotape_core::start(program, Line { worker, run: id }) {
                    Ok(run) => open.runs.insert(id, run),
                    Err(error) => end(&format!("a run could not start: {error}")),
                };
            }
            ToWorker::Answer { call, answer } => {
                let answer = in_message(&body, answer);
                if let Some(run) = worker.lock().runs.get(&id) {
                    run.answer(call, answer);
                }
            }
            ToWorker::Cancel => {
                if let Some(run) = worker.lock().runs.get(&id) {
                    run.cancel();
                }
            }
            ToWorker::Prepare(_) | ToWorker::Bytes | ToWorker::Environment => {
                unreachable!("refused at the header")
            }
        }
    }
}

fn not_yet(message: &str) -> String {
    format!("not-supported: this version cannot take the message `{message}` yet")
}

fn in_message(body: &Arc<Vec<u8>>, answer: protocol::Answer<'_>) -> Answer {
    match answer {
        protocol::Answer::Value(value) => Answer::Value(Input::in_message(body, value.offset())),
        protocol::Answer::Error { message, code } => Answer::Error {
            message: Text::in_message(body, message),
            code: match code {
                Code::None => Code::None,
                Code::Text(text) => Code::Text(Text::in_message(body, text)),
                Code::Number(number) => Code::Number(number),
            },
        },
        protocol::Answer::Failed => Answer::Failed,
    }
}

fn program(body: &Arc<Vec<u8>>, start: &Start<'_>, texts: &HashMap<u32, Text>) -> Program {
    const MIB: usize = 1024 * 1024;
    let limits = Limits {
        heap_bytes: start.limits.heap_mib as usize * MIB,
        array_buffer_bytes: start.limits.buffers_mib as usize * MIB,
        wall_time: Duration::from_millis(start.limits.wall_ms.into()),
        cpu_time: Duration::from_millis(start.limits.cpu_ms.into()),
        output_bytes: start.output_bytes as usize,
        value_bytes: start.value_bytes,
        host_calls: start.host_calls as usize,
        ..Limits::default()
    };
    // The session has checked that these texts are there.
    let mut program = Program::new(texts[&start.code].clone())
        .limits(limits)
        .input(Input::in_message(body, start.input.offset()));
    for (name, text) in &start.modules {
        program = program.module(Text::in_message(body, *name), texts[text].clone());
    }
    for name in &start.host {
        program = program.host_function(Text::in_message(body, *name));
    }
    program
}
