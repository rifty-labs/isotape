//! The worker's life: V8 up, the lock on, then messages until the pipe ends.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, Read};
use std::iter;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use isotape_core::{
    Answer, Answered, BytesFile, Error, Input, KeptText, Limits, Lost, Outlet, Program, Run, Setup,
    SharedBytes, SharedBytesById, SharedBytesInParts, Snapshot, Text,
};
use isotape_protocol::{
    self as protocol, ALIGNED_FROM, Code, FrameReader, Header, Kind, PREPARE_OUTPUT_BYTES, Prepare,
    Session, SetupLimits, Start, ToWorker, Unavailable, Violation, write_hello, write_unavailable,
    write_worn_out,
};

use isotape_sandbox::{close_inherited, lock_down};

use crate::calls::{Calls, Late};
use crate::end::{end, exit, get_ready, say_lost};
use crate::outbox::Outbox;
use crate::turns::{Bell, Turns};

const MIB: usize = 1024 * 1024;

/// How long the other runs may go on after a program that did not stop. docs/protocol.md has it too.
const LEAVE_WITHIN: Duration = Duration::from_secs(10);

/// A thread is lost: `Worker::leave` ends the process [`LEAVE_WITHIN`] after this.
static LEAVES: AtomicBool = AtomicBool::new(false);

/// `Worker::leave` runs. A thread allocates while it starts, and a lost program can make that
/// impossible.
static READY: Barrier = Barrier::new(2);

/// What the thread that reads the pipe and the threads of the runs share.
pub struct Worker {
    /// Is there from the start, and touches nothing that others can hold.
    leave: Thread,
    open: Mutex<Open>,
    pub outbox: Outbox,
    pub late: Late,
    pub turns: Turns,
    /// Programs of tenants that do not trust each other are here. Then none reads for others, on its own time.
    pub shared: bool,
}

/// Messages about runs are sent under this lock, so that nothing about a run comes after its end.
/// Sending does not wait for the service.
#[derive(Default)]
pub struct Open {
    pub session: Session,
    pub runs: HashMap<u32, Run>,
}

impl Worker {
    pub fn new(leave: Thread, outbox: Outbox, turns: Turns, shared: bool) -> Self {
        Self {
            leave,
            open: Mutex::default(),
            outbox,
            late: Late::default(),
            turns,
            shared,
        }
    }

    #[cfg(test)]
    pub fn for_tests(outbox: Outbox) -> Self {
        let nothing = File::open("/dev/null").unwrap();
        let turns = Turns::new(nothing, None, Bell::new().unwrap());
        Self::new(thread::current(), outbox, turns, false)
    }

    /// Whether this is the only run here.
    fn is_alone(&self, run: u32) -> bool {
        let open = self.lock();
        open.runs.len() == 1 && open.runs.contains_key(&run)
    }

    pub fn lock(&self) -> MutexGuard<'_, Open> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// V8 cannot go on with one of its threads: the process ends [`LEAVE_WITHIN`] after this.
    fn leave(&self, why: Lost) {
        // First of all, and without a lock: the lost thread may hold one of V8's, and others may
        // wait for it with one of ours. In a build that does not count, it may also hold
        // the one of `malloc`, so nothing up to here may allocate. Starting a thread would.
        LEAVES.store(true, Ordering::Release);
        self.leave.unpark();
        // Before the first lock that another one may keep for ever: then this line is all the service hears.
        say_lost(why);
        let mut open = self.lock();
        if open.session.leave() {
            self.outbox.send_first(Kind::Leaving, 0, Vec::new());
        }
    }
}

/// The way of one run to the service.
pub struct Line(pub Arc<Calls>);

impl Outlet for Line {
    fn call(&self, call: u32, body: &mut Vec<u8>) {
        self.0.call(call, body);
    }

    fn waits(&self) {
        self.0.let_go();
    }

    fn reads(&self, until: Option<Instant>, answers: &mut VecDeque<Answered>) -> bool {
        self.0.reads(until, answers)
    }

    fn ring(&self) {
        self.0.worker.turns.ring();
    }

    fn taken(&self, bytes: u32) {
        self.0.taken(bytes);
    }

    fn leaving(&self, why: Lost) {
        self.0.worker.leave(why);
    }

    fn worn_out(&self, by: u32) {
        let mut open = self.0.worker.lock();
        if open.session.wear_out(by) {
            let body = write_worn_out(by);
            self.0.worker.outbox.send_first(Kind::WornOut, 0, body);
        }
    }

    fn ended(&self, body: Vec<u8>) {
        self.0.ended(body);
    }

    fn back(&self) {
        self.0.back();
    }

    fn broken(&self, violation: Violation) -> ! {
        end(&violation.to_string())
    }
}

/// What the service wants the process for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum For {
    /// Programs of one tenant that waits for it, or a setup.
    Tenant,
    /// Programs of one tenant that is not there yet.
    Later,
    /// Programs of tenants that do not trust each other.
    All,
}

/// The options after `serve`.
#[derive(Clone, Copy)]
pub struct Task {
    whom: For,
    /// For tests, in MiB: what the process may have, and what comes on top for each run beside its limits.
    bound: Option<(isize, isize)>,
    /// There is a file at [`FILE`].
    has_file: bool,
}

/// The descriptor of the file by which long bytes come. docs/protocol.md, "The file".
pub const FILE: RawFd = 3;

impl Task {
    pub fn read(options: &[&str]) -> Option<Self> {
        let (options, has_file) = match options {
            [options @ .., "--file"] => (options, true),
            _ => (options, false),
        };
        let (options, bound) = match options {
            [options @ .., "--bound", for_all, for_each] => (
                options,
                Some((for_all.parse().ok()?, for_each.parse().ok()?)),
            ),
            _ => (options, None),
        };
        let whom = match options {
            [] => For::Tenant,
            ["--ahead"] => For::Later,
            ["--shared-process"] => For::All,
            _ => return None,
        };
        Some(Self {
            whom,
            bound,
            has_file,
        })
    }
}

pub fn serve(
    Task {
        whom,
        bound,
        has_file,
    }: Task,
) -> ! {
    allow_reports();
    get_ready();
    std::panic::set_hook(Box::new(|panic| {
        end(&format!(
            "this is a bug in isotape, please report it: {panic}"
        ))
    }));
    // SAFETY: the service gives descriptors 0 and 1 to this process for the protocol, and nothing
    // else here uses them.
    let (input, output) = unsafe { (File::from_raw_fd(0), File::from_raw_fd(1)) };
    let errors = io::stderr();
    let file = has_file.then(|| {
        // SAFETY: whoever starts this process with `--file` gives it this descriptor, and it stays open until
        // `close_inherited` below.
        let file = unsafe { BorrowedFd::borrow_raw(FILE) };
        BytesFile::map(file).unwrap_or_else(|error| {
            end(&format!("descriptor {FILE} is not a file to read: {error}"))
        })
    });
    // Before V8 starts its threads. They open files, and one closed under them would let them close shared
    // bytes later that got its number.
    // SAFETY: nothing here has opened a descriptor yet, and the process uses no other it was started with.
    // Nothing has looked at the environment. The file is needed no more: its mapping stays, and by that nobody can write
    // to it.
    let closed = unsafe { close_inherited(&[input.as_fd(), output.as_fd(), errors.as_fd()]) };
    isotape_core::start_v8(end);
    // It reads how many processors there are, and the lock forbids to open files.
    static WORKER: OnceLock<&'static Worker> = OnceLock::new();
    isotape_core::keep_a_spare(|why| {
        // It is there before anything makes an isolate.
        if let Some(worker) = WORKER.get() {
            worker.leave(why);
        }
    });
    // The lock forbids this change later.
    if let Err(error) = do_not_wait(output.as_raw_fd()) {
        end(&format!("descriptor 1 is not a pipe to write to: {error}"));
    }
    let bell =
        Bell::new().unwrap_or_else(|error| end(&format!("the system refused a pipe: {error}")));
    // SAFETY: the process uses no environment from here on. The only other threads are V8's and one of the core, and all of
    // them wait: there has been no isolate yet, so nobody gave them work. V8 looks at variables only for what a program
    // asks, such as its time zone, and no program comes before the lock. Nothing here uses a socket but the kept
    // descriptors, which stay open. Nothing made an io_uring, a thread with descriptors of its own or a shared
    // mapping of a file that was opened for writing: `BytesFile::map` refuses such a one.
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
    let worker: &'static Worker = Box::leak(Box::new(Worker::new(
        leave.thread().clone(),
        Outbox::new(output),
        Turns::new(input, file, bell),
        whom == For::All,
    )));
    WORKER.get_or_init(|| worker);
    match locked {
        Ok(mut memory) => {
            let held = move || memory.held();
            let bytes = |mib: isize| mib.saturating_mul(1 << 20);
            match bound {
                None => isotape_core::bound_process(held),
                Some((for_all, for_each)) => {
                    isotape_core::bound_process_at(bytes(for_all), bytes(for_each), held);
                }
            }
        }
        Err(unavailable) => {
            let why = unavailable.to_string();
            let mut body = write_unavailable(Unavailable::Sandbox, &why);
            // Instead of the greeting, which says that programs can run here.
            worker.outbox.send(Kind::Unavailable, 0, &mut body);
            end(&why);
        }
    }
    begin("isotape-write", || worker.outbox.write_out());
    begin("isotape-late", || worker.late.look());
    worker.outbox.send(Kind::Hello, 0, &mut write_hello());
    // After the greeting: a tenant may come meanwhile, and its run goes on beside this.
    if whom == For::Later
        && let Err(error) = isotape_core::warm_up()
    {
        end(&format!("V8 could not be warmed up: {error}"));
    }
    read(worker)
}

/// A thread for as long as the process lives.
fn begin(name: &str, life: impl FnOnce() + Send + 'static) {
    let thread = thread::Builder::new()
        .name(name.into())
        .stack_size(256 * 1024)
        .spawn(life);
    if let Err(error) = thread {
        end(&format!("the system refused a thread: {error}"));
    }
}

/// On Linux the lock reports a forbidden call by SIGSYS. Whoever started this process may have blocked it, and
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

pub fn do_not_wait(fd: RawFd) -> io::Result<()> {
    // SAFETY: these change nothing but a flag of a descriptor.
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

/// `malloc` here is the one that comes with V8, and that ends the process without a word when it is asked
/// for about 2 GiB at once. A message is one block.
const LARGEST_MESSAGE: u32 = 2032 << 20;

/// What the pipe has given, and what that has brought. For who has the [turn](Turns).
pub struct Reading {
    reader: FrameReader<File>,
    objects: Objects,
    arriving: Arriving,
    has_work: bool,
    has_setup: bool,
    /// They came together, and are given together.
    answers: Vec<(u32, Answered)>,
}

impl Reading {
    pub fn new(input: File, file: Option<BytesFile>) -> Self {
        Self {
            reader: FrameReader::new(input),
            objects: Objects {
                file,
                ..Objects::default()
            },
            arriving: Arriving::default(),
            has_work: false,
            has_setup: false,
            answers: Vec::new(),
        }
    }

    /// Whether the next message is an answer for this run, and all of it is in the buffer.
    fn has_answer_for(&self, run: u32) -> bool {
        self.reader.next_whole() == Some((Kind::Answer as u16, run))
    }

    /// Takes the answers for this run that have come, and nothing else. Reads once from the pipe if the buffer is empty. True if
    /// something else is there, or the pipe has ended: that is for the reader.
    pub fn answers_for(
        &mut self,
        worker: &'static Worker,
        run: u32,
        answers: &mut VecDeque<Answered>,
    ) -> bool {
        // What is wrong with the pipe the reader finds out too, and says so.
        if !self.reader.fill().unwrap_or(false) {
            return true;
        }
        while self.has_answer_for(run) {
            self.next(worker);
        }
        answers.extend(self.answers.drain(..).map(|(_, answer)| answer));
        !self.reader.is_empty()
    }

    /// Takes the next frame, and does what the message says that is complete with it. An answer waits in `answers`.
    fn next(&mut self, worker: &'static Worker) {
        let header = match self.reader.next_frame() {
            Ok(Some(header)) => header,
            Ok(None) => exit(0),
            Err(error) => end(&error.to_string()),
        };
        let checked = worker.lock().session.check(&header);
        match checked {
            Ok(kind) => {
                // A setup has the process for itself: every program would start from what comes out of
                // it, so no program may have been where it is made.
                let begins = header.offset == 0 && !matches!(kind, Kind::Hello | Kind::Cancel);
                let is_setup = kind == Kind::Prepare;
                if begins && (self.has_setup || is_setup && self.has_work) {
                    end("out-of-order: a setup shares its process with nothing");
                }
                self.has_work |= begins;
                self.has_setup |= begins && is_setup;
                if kind == Kind::Bytes {
                    // They do not go to `malloc`, but one rule for every message is easier to keep.
                    if header.total > LARGEST_MESSAGE {
                        end(&Violation::TooLarge.to_string());
                    }
                    match self.arriving.take(&mut self.reader, &header) {
                        Ok(None) => {}
                        Ok(Some(bytes)) => {
                            // Their body is not looked at.
                            if let Err(violation) = worker.lock().session.receive(&header, &[]) {
                                end(&violation.to_string());
                            }
                            self.objects.shared_bytes.insert(header.id, bytes);
                        }
                        Err(why) => end(&why),
                    }
                    return;
                }
            }
            Err(violation) => end(&violation.to_string()),
        }
        let (body, bytes) = match self.reader.body(header, LARGEST_MESSAGE) {
            Ok(Some(mut body)) => {
                if header.kind == Kind::Environment as u16 {
                    // It stays, and may have grown to twice its length.
                    body.shrink_to_fit();
                }
                let bytes = body.as_mut_ptr();
                (Arc::new(body), bytes)
            }
            Ok(None) => return,
            Err(error) => end(&error.to_string()),
        };
        let received = worker.lock().session.receive(&header, &body);
        let message = match received {
            Ok(Some(message)) => message,
            // About a run that has ended meanwhile.
            Ok(None) => return,
            Err(violation) => end(&violation.to_string()),
        };
        let id = header.id;
        match message {
            ToWorker::Hello => {}
            ToWorker::Text(_) | ToWorker::Environment | ToWorker::Release => {
                // SAFETY: the service sends only what a setup's process of its own gave it, a build of
                // this program, now or before a restart: then it kept the bytes in a file that no other
                // user can write or replace, and has checked the hash of the very bytes it sends. Nobody
                // else writes to this pipe. The descriptor is not shared.
                if let Err(error) = unsafe { self.objects.take(id, &message, &body) } {
                    end(&error.to_string());
                }
            }
            ToWorker::LoadAhead(ahead) => {
                let limits = Limits {
                    heap_bytes: ahead.heap_mib as usize * MIB,
                    array_buffer_bytes: ahead.buffers_mib as usize * MIB,
                    ..Limits::default()
                };
                // The session has checked that it is there.
                if let Err(error) = isotape_core::load_ahead(&self.objects.states[&id], &limits) {
                    end(&format!(
                        "an environment could not be loaded ahead: {error}"
                    ));
                }
            }
            ToWorker::Start(start) => {
                // SAFETY: `bytes` is of this body, which has not changed since. The program is made and started
                // here, and `body` goes before that.
                let mut program = unsafe { program(&body, bytes, &start, &self.objects) };
                drop(start);
                drop(body);
                if worker.shared {
                    program = program.among_strangers();
                }
                // The run may end before it is in the map: its end waits for the lock.
                let mut open = worker.lock();
                match isotape_core::start(program, Line(Arc::new(Calls::new(worker, id)))) {
                    Ok(run) => open.runs.insert(id, run),
                    Err(error) => end(&format!("a run could not start: {error}")),
                };
            }
            ToWorker::Answer { call, answer } => {
                let len = body.len() as u32;
                // SAFETY: `bytes` is of this body, which has not changed since. The answer goes to its run by
                // `give`, once, and nothing here looks at `body` after this.
                let answer = unsafe { in_message(&body, bytes, answer, &self.objects) };
                let answer = Answered {
                    call,
                    answer,
                    bytes: len,
                };
                self.answers.push((id, answer));
            }
            ToWorker::Cancel => {
                if let Some(run) = worker.lock().runs.get(&id) {
                    run.cancel();
                }
            }
            ToWorker::Prepare(prepare) => {
                let mut open = worker.lock();
                match isotape_core::prepare(
                    setup(&body, &prepare),
                    Line(Arc::new(Calls::new(worker, id))),
                ) {
                    Ok(run) => open.runs.insert(id, run),
                    Err(error) => end(&format!("a setup could not start: {error}")),
                };
            }
            ToWorker::Bytes => unreachable!("taken a frame at a time"),
        }
    }
}

/// Reads until the service closes the pipe. Never waits for a program, but for [`REST`](crate::turns) at most.
fn read(worker: &'static Worker) -> ! {
    loop {
        worker.turns.wait_for_turn();
        let mut reading = worker.turns.reading();
        loop {
            if !reading.reader.has_next() && !reading.answers.is_empty() {
                let mut answers = std::mem::take(&mut reading.answers);
                let run = answers[0].0;
                if reading.reader.is_empty() && !worker.shared && worker.is_alone(run) {
                    drop(reading);
                    worker.turns.rest();
                    give(worker, &mut answers);
                    break;
                }
                give(worker, &mut answers);
                // For the next ones.
                reading.answers = answers;
            }
            reading.next(worker);
        }
    }
}

/// Gives runs their answers. An id does not go to
/// another run meanwhile: the service uses it again only after it has read the end of the first one, so
/// that start comes with a later read of the pipe than these answers.
fn give(worker: &Worker, answers: &mut Vec<(u32, Answered)>) {
    if answers.is_empty() {
        return;
    }
    // Those for one run stay in their order.
    answers.sort_by_key(|&(run, _)| run);
    let open = worker.lock();
    let mut answers = answers.drain(..).peekable();
    while let Some(&(id, _)) = answers.peek() {
        let of_run = iter::from_fn(|| answers.next_if(|&(run, _)| run == id));
        let mut of_run = of_run.map(|(_, answer)| answer);
        if let Some(run) = open.runs.get(&id) {
            run.answer_all(&mut of_run);
        }
        // A run that is over or was stopped takes none.
        of_run.for_each(drop);
    }
}

/// Shared bytes that have not come whole. They go from the pipe to where they belong, and are never in
/// the memory of this process a second time as a whole.
#[derive(Default)]
struct Arriving {
    parts: HashMap<u32, SharedBytesInParts>,
    /// Room for a frame.
    frame: Vec<u8>,
}

impl Arriving {
    /// Takes the payload of the frame `header`, the one `reader` is at. Gives the bytes once this was
    /// their last frame, or why the process has to end.
    fn take(
        &mut self,
        reader: &mut FrameReader<File>,
        header: &Header,
    ) -> Result<Option<SharedBytes>, String> {
        let said = |error: Error| error.to_string();
        // A whole message may come between the parts of another with its id, and is not one of them.
        let parts = if header.offset == 0 {
            SharedBytesInParts::new(header.total as usize).map_err(said)?
        } else {
            let parts = self.parts.remove(&header.id);
            parts.expect("the first part is kept until the last one")
        };
        self.frame.resize(usize::from(u16::MAX), 0);
        let frame = &mut self.frame[..header.length.into()];
        reader
            .read_exact(frame)
            .map_err(|error| match error.kind() {
                io::ErrorKind::UnexpectedEof => Violation::Truncated.to_string(),
                _ => error.to_string(),
            })?;
        let parts = parts.append(frame).map_err(said)?;
        if header.is_last() {
            return parts.finish().map(Some).map_err(said);
        }
        self.parts.insert(header.id, parts);
        Ok(None)
    }
}

/// # Safety
///
/// That of [`Input::in_place`].
unsafe fn in_message(
    body: &Arc<Vec<u8>>,
    bytes: *mut u8,
    answer: protocol::Answer<'_>,
    objects: &Objects,
) -> Answer {
    match answer {
        protocol::Answer::Value(value) => {
            let mut value = objects.value(body, value.offset());
            if body.len() >= ALIGNED_FROM {
                // SAFETY: the caller promises it.
                value = unsafe { value.in_place(bytes) };
            }
            Answer::Value(value)
        }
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

/// What runs name by its id.
#[derive(Default)]
struct Objects {
    texts: HashMap<u32, KeptText>,
    states: HashMap<u32, Snapshot>,
    shared_bytes: SharedBytesById,
    /// Not named, and never another one.
    file: Option<BytesFile>,
}

impl Objects {
    /// The value at `at` in `body`, and what it may name.
    fn value(&self, body: &Arc<Vec<u8>>, at: usize) -> Input {
        let value = Input::in_message(body, at).shared_bytes(&self.shared_bytes);
        match &self.file {
            // SAFETY: the service writes a place before it names it, and never makes the file shorter. It uses the place
            // again after it has read the end of the run, and `back` too if that says that the program did not stop. The worker
            // says these after `Outlet::ended` and `Outlet::back` were called. A program that came to its result reads no value
            // any more, also while its thread makes forms. All this is in docs/protocol.md, "The
            // file", and nobody else writes to this pipe. Who else can write to the file is there too: no program can, and
            // other processes of the service's user are trusted not to.
            Some(file) => unsafe { value.file(file) },
            None => value,
        }
    }

    /// Keeps the text or state that `message` brings, or lets go of the object it releases. Other
    /// messages change nothing.
    ///
    /// # Safety
    ///
    /// The body of an `environment` is what [`Snapshot::from_state`] asks for.
    unsafe fn take(
        &mut self,
        id: u32,
        message: &ToWorker<'_>,
        body: &Arc<Vec<u8>>,
    ) -> Result<(), Error> {
        match message {
            ToWorker::Text(text) => {
                self.texts.insert(id, Text::in_message(body, *text).into());
            }
            ToWorker::Environment => {
                // SAFETY: the caller's promise.
                let state = unsafe { Snapshot::from_state(body.clone()) }?;
                self.states.insert(id, state);
            }
            ToWorker::Release => {
                self.texts.remove(&id);
                self.states.remove(&id);
                self.shared_bytes.remove(id);
            }
            _ => {}
        }
        Ok(())
    }
}

fn setup(body: &Arc<Vec<u8>>, prepare: &Prepare<'_>) -> Setup {
    let mut setup = Setup::new(Text::in_message(body, prepare.trusted_code)).limits(Limits {
        output_bytes: PREPARE_OUTPUT_BYTES as usize,
        ..limits(&prepare.limits)
    });
    for &(name, text) in &prepare.modules {
        setup = setup.module(Text::in_message(body, name), Text::in_message(body, text));
    }
    setup
}

fn limits(limits: &SetupLimits) -> Limits {
    Limits {
        heap_bytes: limits.heap_mib as usize * MIB,
        array_buffer_bytes: limits.buffers_mib as usize * MIB,
        wall_time: Duration::from_millis(limits.wall_ms.into()),
        cpu_time: Duration::from_millis(limits.cpu_ms.into()),
        ..Limits::default()
    }
}

/// # Safety
///
/// That of [`Input::in_place`].
unsafe fn program(
    body: &Arc<Vec<u8>>,
    bytes: *mut u8,
    start: &Start<'_>,
    objects: &Objects,
) -> Program {
    let mut input = objects.value(body, start.input.offset());
    // A name stays for the whole run. In a long message it would keep an input that the program has let go of.
    let is_long = body.len() >= ALIGNED_FROM;
    let name = |name| {
        if is_long {
            Text::from(name)
        } else {
            Text::in_message(body, name)
        }
    };
    if is_long {
        // SAFETY: the caller promises it, and no name is in this message.
        input = unsafe { input.in_place(bytes) };
    }
    // The session has checked that these objects are there.
    let mut program = Program::new(objects.texts[&start.code].clone())
        .tenant(start.tenant)
        .keep_ready(start.keep_ready)
        .limits(Limits {
            output_bytes: start.output_bytes as usize,
            value_bytes: start.value_bytes,
            host_calls: start.host_calls as usize,
            ..limits(&start.limits)
        })
        .input(input);
    if let Some(environment) = &start.environment {
        program = program.snapshot(&objects.states[environment]);
    }
    for (module, text) in &start.modules {
        program = program.module(name(*module), objects.texts[text].clone());
    }
    for function in &start.host {
        program = program.host_function(name(*function));
    }
    program
}

#[cfg(test)]
mod tests {
    use std::sync::{Weak, mpsc};

    use isotape_protocol::{KeepReady, Str};

    use super::*;

    /// Hears the end of a run, and nothing in place of it for each call.
    struct End(mpsc::Sender<Vec<u8>>);

    impl Outlet for End {
        fn call(&self, _: u32, _: &mut Vec<u8>) {
            self.0.send(Vec::new()).unwrap();
        }
        fn leaving(&self, _: Lost) {}
        fn worn_out(&self, _: u32) {}
        fn ended(&self, body: Vec<u8>) {
            self.0.send(body).unwrap();
        }
        fn broken(&self, violation: Violation) -> ! {
            panic!("{violation}")
        }
    }

    /// The bytes of the state in a message `ended`: the outcome 6, their number as a varint, and they.
    fn state() -> Arc<Vec<u8>> {
        let (sender, end) = mpsc::channel();
        isotape_core::prepare(Setup::new("globalThis.x = 1"), End(sender)).unwrap();
        let ended = end.recv().unwrap();
        assert_eq!(ended[0], 6);
        let (mut length, mut at) = (0, 1);
        loop {
            length |= usize::from(ended[at] & 0x7f) << (7 * (at - 1));
            at += 1;
            if ended[at - 1] < 0x80 {
                break;
            }
        }
        Arc::new(ended[at..at + length].to_vec())
    }

    /// Held by each test that gives answers: `counts` is of the whole process.
    static ANSWERS: Mutex<()> = Mutex::new(());

    enum Said {
        Call(u32),
        Ended(Vec<u8>),
    }

    struct Tell(mpsc::Sender<Said>);

    impl Outlet for Tell {
        fn call(&self, call: u32, _: &mut Vec<u8>) {
            self.0.send(Said::Call(call)).unwrap();
        }
        fn leaving(&self, _: Lost) {}
        fn worn_out(&self, _: u32) {}
        fn ended(&self, body: Vec<u8>) {
            self.0.send(Said::Ended(body)).unwrap();
        }
        fn broken(&self, violation: Violation) -> ! {
            panic!("{violation}")
        }
    }

    /// Two names, and at offset 8 a value: a `Uint8Array` of 1 MiB. With where its bytes are written.
    fn message_with_1_mib() -> (Arc<Vec<u8>>, *mut u8) {
        let mut body = b"mf\0\0\0\0\0\0\x09\x80\x80\x40\0\0\0\0".to_vec();
        body.reserve_exact(1 << 20);
        body.resize(body.len() + (1 << 20), 7);
        let bytes = body.as_mut_ptr();
        (Arc::new(body), bytes)
    }

    #[test]
    fn long_bytes_are_not_copied_and_go_when_the_program_lets_go() {
        let _alone = ANSWERS.lock().unwrap_or_else(PoisonError::into_inner);
        let mut objects = Objects::default();
        // With room for one of the two only.
        let code = "
            import 'm';
            export default async (x, { f }) => {
                if (x.length !== 2 ** 20 || x[2 ** 20 - 1] !== 7) throw new Error('input');
                x.buffer.transfer(0);
                const y = await f();
                if (y.length !== 2 ** 20 || y[2 ** 20 - 1] !== 7) throw new Error('answer');
            }";
        objects.texts.insert(1, code.into());
        objects.texts.insert(2, "".into());

        let (body, bytes) = message_with_1_mib();
        let start = Start {
            tenant: 1,
            environment: None,
            keep_ready: KeepReady::Auto,
            limits: SetupLimits {
                heap_mib: 16,
                buffers_mib: 1,
                cpu_ms: 60_000,
                wall_ms: 60_000,
            },
            output_bytes: 0,
            value_bytes: 1024,
            host_calls: 1,
            code: 1,
            modules: vec![(Str::OneByte(&body[..1]), 2)],
            host: vec![Str::OneByte(&body[1..2])],
            input: protocol::EncodedValue::at(&body, 8),
        };
        // SAFETY: `bytes` is of this body, and nothing looks at `body` or `start` after this.
        let program = unsafe { program(&body, bytes, &start, &objects) };
        let input = Arc::downgrade(&body);
        drop(start);
        drop(body);

        let copies = isotape_core::counts().long_copies;
        let (sender, says) = mpsc::channel();
        let run = isotape_core::start(program, Tell(sender)).unwrap();
        let Said::Call(call) = says.recv().unwrap() else {
            panic!("ended before the call");
        };
        assert!(input.upgrade().is_none(), "a name keeps the whole input");

        let (body, bytes) = message_with_1_mib();
        let value = protocol::Answer::Value(protocol::EncodedValue::at(&body, 8));
        // SAFETY: `bytes` is of this body, and nothing looks at `body` after this.
        let answer = unsafe { in_message(&body, bytes, value, &objects) };
        drop(body);
        run.answer(call, answer);
        let Said::Ended(ended) = says.recv().unwrap() else {
            panic!("one call too many");
        };
        // A value.
        assert_eq!(ended[0], 0, "{}", String::from_utf8_lossy(&ended));
        assert_eq!(isotape_core::counts().long_copies, copies);
    }

    /// So a program wakes once for them. What it does with them is the same either way, so only the count
    /// shows it.
    #[test]
    fn a_run_is_handed_all_its_answers_at_once() {
        let _alone = ANSWERS.lock().unwrap_or_else(PoisonError::into_inner);
        let nowhere = File::options().write(true).open("/dev/null").unwrap();
        let worker = Worker::for_tests(Outbox::new(nowhere));
        let (sender, said) = mpsc::channel();
        for id in [1, 2] {
            let code = "export default async (_, { ask }) => {
                          await Promise.allSettled([ask(), ask(), ask()]);
                        }";
            let program = Program::new(code).host_function("ask");
            let run = isotape_core::start(program, End(sender.clone())).unwrap();
            worker.lock().runs.insert(id, run);
        }
        for _ in 0..6 {
            assert_eq!(said.recv().unwrap(), [], "a call");
        }
        let failed = |call| Answered {
            call,
            answer: Answer::Failed,
            bytes: 2,
        };
        let of_both = |call| [1, 2].map(|run| (run, failed(call)));
        let mut answers = [1, 2, 3].into_iter().flat_map(of_both).collect();
        let before = isotape_core::counts().answers_handed;
        give(&worker, &mut answers);
        let handed = isotape_core::counts().answers_handed - before;
        assert_eq!(handed, 2, "once for each run");
        for _ in 0..2 {
            assert_eq!(said.recv().unwrap()[0], 0, "finished");
        }
    }

    #[test]
    fn what_is_released_is_not_kept() {
        let mut objects = Objects::default();
        let bytes = SharedBytes::new(b"abc").unwrap();
        objects.shared_bytes.insert(4, bytes);
        let mut take = |id, message: ToWorker<'_>, body: &Arc<Vec<u8>>| {
            // SAFETY: this process has just stored the only state there is.
            unsafe { objects.take(id, &message, body) }.unwrap();
            let shared_bytes = objects.shared_bytes.len();
            (objects.texts.len(), objects.states.len(), shared_bytes)
        };
        let (text, state) = (Arc::new(b"export default x".to_vec()), state());
        let kept: [Weak<_>; 2] = [Arc::downgrade(&text), Arc::downgrade(&state)];
        assert_eq!(
            take(1, ToWorker::Text(Str::OneByte(&text)), &text),
            (1, 0, 1)
        );
        assert_eq!(take(2, ToWorker::Environment, &state), (1, 1, 1));
        assert_eq!(take(3, ToWorker::Environment, &state), (1, 2, 1));
        drop((text, state));

        let nothing = Arc::default();
        assert_eq!(take(2, ToWorker::Release, &nothing), (1, 1, 1));
        assert!(kept.iter().all(|body| body.upgrade().is_some()));
        assert_eq!(take(3, ToWorker::Release, &nothing), (1, 0, 1));
        assert_eq!(take(1, ToWorker::Release, &nothing), (0, 0, 1));
        assert!(kept.iter().all(|body| body.upgrade().is_none()));
        assert_eq!(take(4, ToWorker::Release, &nothing), (0, 0, 0));
    }

    #[test]
    fn runs_of_one_text_share_what_v8_compiled() {
        let mut objects = Objects::default();
        for (id, text) in [
            (1, "import { x } from 'x'; export default x"),
            (2, "export const x = 1"),
        ] {
            let text = Arc::new(text.as_bytes().to_vec());
            // SAFETY: it is no state.
            unsafe { objects.take(id, &ToWorker::Text(Str::OneByte(&text)), &text) }.unwrap();
        }
        // The name of the module, and `undefined`.
        let mut body = vec![b'x', 0];
        let bytes = body.as_mut_ptr();
        let body = Arc::new(body);
        let start = Start {
            tenant: 1,
            environment: None,
            keep_ready: KeepReady::Auto,
            limits: SetupLimits {
                heap_mib: 16,
                buffers_mib: 16,
                cpu_ms: 10_000,
                wall_ms: 10_000,
            },
            output_bytes: 0,
            value_bytes: 100,
            host_calls: 1,
            code: 1,
            modules: vec![(Str::OneByte(&body[..1]), 2)],
            host: Vec::new(),
            input: protocol::EncodedValue::at(&body, 1),
        };
        let used = || isotape_core::counts().forms_used;
        let before = used();
        for used_so_far in [0, 0, 2, 4] {
            let (sender, end) = mpsc::channel();
            // SAFETY: `bytes` is of this body, and so short a message is only read.
            let program = unsafe { program(&body, bytes, &start, &objects) };
            isotape_core::start(program, End(sender)).unwrap();
            // The value 1.
            assert_eq!(end.recv().unwrap()[..3], [0, 4, 2]);
            // Nothing of the run is left.
            assert!(end.recv().is_err());
            assert_eq!(used() - before, used_so_far);
        }
    }
}
