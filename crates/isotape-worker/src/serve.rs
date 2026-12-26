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
    Answer, Answered, BytesFile, Error, Input, KeptText, Limits, Lost, Outlet, Part, Program, Run,
    Setup, SharedBytes, SharedBytesById, SharedBytesInParts, Snapshot, Text,
};
use isotape_protocol::{
    self as protocol, ALIGNED_FROM, Code, FrameReader, Header, Kind, PREPARE_OUTPUT_BYTES, Prepare,
    ReadError, Session, SetupLimits, Start, ToWorker, Unavailable, Violation, write_hello,
    write_unavailable, write_worn_out,
};

use isotape_sandbox::{Closed, OwnMemory, close_inherited};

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

    fn takes_over(&self, until: Option<Instant>) -> bool {
        let worker = self.0.worker;
        !worker.shared && worker.turns.take(until)
    }

    fn reads(&self, until: Option<Instant>, answers: &mut VecDeque<Answered>) {
        self.0.reads(until, answers);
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
        self.0.ended(body, None);
    }

    fn ended_with(&self, body: Vec<u8>, part: Part) {
        self.0.ended(body, Some(part));
    }

    fn back(&self) {
        self.0.back(None);
    }

    fn back_with(&self, part: Part) {
        self.0.back(Some(part));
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
    /// The starter sends the rules of the sandbox, in front of all that the service sends.
    has_rules: bool,
}

/// The descriptor of the file by which long bytes come. docs/protocol.md, "The file".
pub const FILE: RawFd = 3;

impl Task {
    pub fn read(options: &[&str]) -> Option<Self> {
        let (options, has_rules) = match options {
            [options @ .., "--rules"] if cfg!(target_os = "macos") => (options, true),
            _ => (options, false),
        };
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
            has_rules,
        })
    }
}

/// How many mappings Linux allows this process, if its file has `said` so. Some services see nothing of `/proc` but the processes,
/// such as those of systemd with `ProcSubset=pid`.
#[cfg(target_os = "linux")]
fn most_mappings(said: io::Result<String>) -> usize {
    /// What Linux allows if nobody has changed it. Hardly anybody allows less.
    const USUAL: usize = 65_530;
    let number = said.ok().and_then(|said| said.trim().parse().ok());
    number.unwrap_or(USUAL)
}

pub fn serve(
    Task {
        whom,
        bound,
        has_file,
        has_rules,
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
    #[cfg(target_os = "linux")]
    isotape_core::bound_mappings(most_mappings(std::fs::read_to_string(
        "/proc/sys/vm/max_map_count",
    )));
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
    let locked = closed.and_then(|closed| unsafe { lock_down(closed, has_rules, &input) });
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

/// On macOS with the rules from the starter, if it sends some. Only they are read here: what the service has sent comes after the
/// lock.
///
/// # Safety
///
/// As [`isotape_sandbox::lock_down`].
unsafe fn lock_down(
    closed: Closed,
    has_rules: bool,
    input: &File,
) -> Result<OwnMemory, isotape_sandbox::Unavailable> {
    #[cfg(target_os = "macos")]
    if has_rules {
        let rules = isotape_sandbox::Rules::receive(input).unwrap_or_else(|error| {
            end(&format!("the rules of the sandbox did not come: {error}"))
        });
        // SAFETY: the contract is the same.
        return unsafe { isotape_sandbox::lock_down_by(closed, &rules) };
    }
    let _ = (has_rules, input);
    // SAFETY: the contract is the same.
    unsafe { isotape_sandbox::lock_down(closed) }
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

/// After answers that one read did not bring whole, the reader keeps the [turn](Turns) until it has given so many times others that
/// one did. To be wrong about the next one costs about as much as to be right saves, so among 16 it does not count.
const ENOUGH_IN_A_ROW: u32 = 16;

/// What the pipe has given, and what that has brought. For who has the [turn](Turns).
pub struct Reading {
    reader: FrameReader<File>,
    objects: Objects,
    arriving: Arriving,
    has_work: bool,
    has_setup: bool,
    /// They came together, and are given together.
    answers: Vec<(u32, Answered)>,
    /// One read brought each of them whole. Else the program could read only the beginning, and would wake once more for the rest.
    at_once: bool,
    /// How many times in a row that was so.
    in_a_row: u32,
    /// Why nothing more can be read. The system says it once.
    failed: Option<io::Error>,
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
            at_once: true,
            in_a_row: ENOUGH_IN_A_ROW,
            failed: None,
        }
    }

    /// Whether the next message is an answer for this run, and all of it is in the buffer.
    fn has_answer_for(&self, run: u32) -> bool {
        self.reader.next_whole() == Some((Kind::Answer as u16, run))
    }

    /// Takes the answers for this run that have come, and nothing else. Reads once from the pipe if the buffer is empty. True if
    /// something else is there, or the pipe has ended: that is for the reader, and so are the answers before it. They came
    /// together, and a `cancel` may be there.
    pub fn answers_for(
        &mut self,
        worker: &'static Worker,
        run: u32,
        answers: &mut VecDeque<Answered>,
    ) -> bool {
        match self.reader.fill() {
            Ok(true) => {}
            Ok(false) => return true,
            Err(error) => {
                self.failed = Some(error);
                return true;
            }
        }
        while self.has_answer_for(run) {
            self.next(worker);
        }
        if !self.reader.is_empty() {
            return true;
        }
        answers.extend(self.answers.drain(..).map(|(_, answer)| answer));
        false
    }

    /// Whether the program may read the next answers itself. For when the reader gives it those that are here.
    fn may_rest(&mut self) -> bool {
        self.in_a_row = if std::mem::replace(&mut self.at_once, true) {
            self.in_a_row.saturating_add(1)
        } else {
            0
        };
        // Not while a longer message comes: its frames may lie between the answers.
        self.in_a_row >= ENOUGH_IN_A_ROW && self.reader.is_empty()
    }

    /// Reads from the pipe if nothing is left of what was read. The program may have found the error before.
    fn fill(&mut self) -> io::Result<()> {
        match self.failed.take() {
            Some(error) => Err(error),
            None => self.reader.fill().map(drop),
        }
    }

    /// Takes the next frame, and does what the message says that is complete with it. An answer waits in `answers`.
    fn next(&mut self, worker: &'static Worker) {
        if let Err(error) = self.fill() {
            end(&ReadError::from(error).to_string());
        }
        let is_whole = self.reader.has_next();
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
                // SAFETY: `bytes` is of this body, which has not changed since. The answer goes to its run
                // once, by `give` or `answers_for`, and nothing here looks at `body` after this.
                let answer = unsafe { in_message(&body, bytes, answer, &self.objects) };
                let answer = Answered {
                    call,
                    answer,
                    bytes: len,
                };
                self.at_once &= is_whole && header.offset == 0;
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

/// Reads until the service closes the pipe. Never waits for a program that computes.
fn read(worker: &'static Worker) -> ! {
    let mut answers = Vec::new();
    loop {
        worker.turns.wait_for_turn();
        let mut reading = worker.turns.reading();
        while reading.answers.is_empty() || reading.reader.has_next() {
            reading.next(worker);
        }
        std::mem::swap(&mut reading.answers, &mut answers);
        let may_rest = reading.may_rest() && !worker.shared;
        drop(reading);
        give(worker, &mut answers, may_rest);
    }
}

/// Gives runs their answers. An id does not go to
/// another run meanwhile: the service uses it again only after it has read the end of the first one, so
/// that start comes with a later read of the pipe than these answers.
///
/// `may_rest`: lets go of the [turn](Turns) too, if there is only one run.
fn give(worker: &Worker, answers: &mut Vec<(u32, Answered)>, may_rest: bool) {
    // Those for one run stay in their order.
    answers.sort_by_key(|&(run, _)| run);
    let open = worker.lock();
    let may_rest = may_rest && open.runs.len() == 1;
    let mut answers = answers.drain(..).peekable();
    while let Some(&(id, _)) = answers.peek() {
        let of_run = iter::from_fn(|| answers.next_if(|&(run, _)| run == id));
        let mut of_run = of_run.map(|(_, answer)| answer);
        if let Some(run) = open.runs.get(&id) {
            // Is read after the answers, under the same lock of the run. So the program never finds one without the other: it
            // could read the next answer before it has these, or sleep while nobody reads.
            let rest = iter::from_fn(|| {
                if may_rest {
                    worker.turns.rest();
                }
                None
            });
            run.answer_all(of_run.by_ref().chain(rest));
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
            // says these after `Outlet::ended` and `Outlet::back` were called. A program that has stopped reads no value any
            // more, whatever it ended with, also while its thread makes forms or its isolate goes. All this is in
            // docs/protocol.md, "The file", and nobody else writes to this pipe. Who else can write to the file is there too: no program can, and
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

    use std::io::{PipeReader, PipeWriter, Write};
    use std::mem::ManuallyDrop;
    use std::os::fd::OwnedFd;

    use isotape_protocol::{HEADER_BYTES, KeepReady, READ_BYTES, Str};

    use super::*;
    use crate::turns::Holder;

    #[cfg(target_os = "linux")]
    #[test]
    fn a_system_that_does_not_say_how_many_mappings_it_allows_counts_as_a_usual_one() {
        assert_eq!(most_mappings(Ok("1048576\n".into())), 1_048_576);
        assert_eq!(most_mappings(Ok("?".into())), 65_530);
        let is_hidden = io::Error::from(io::ErrorKind::NotFound);
        assert_eq!(most_mappings(Err(is_hidden)), 65_530);
    }

    /// A worker with real pipes, whose reader reads. They stay open for good: at the end of one it would end the process.
    struct Played {
        worker: &'static Worker,
        input: ManuallyDrop<PipeWriter>,
        output: ManuallyDrop<FrameReader<PipeReader>>,
        /// The runs of which `back` was read.
        back: Vec<u32>,
    }

    /// Calls again and again, whatever comes back.
    const CALLS: &str = "export default async (_, { f }) => { for (;;) await f().catch(() => 0) }";

    impl Played {
        fn new(shared: bool) -> Self {
            let (theirs, input) = io::pipe().unwrap();
            let (output, ours) = io::pipe().unwrap();
            let [theirs, ours] = [OwnedFd::from(theirs), OwnedFd::from(ours)].map(File::from);
            let turns = Turns::new(theirs, None, Bell::new().unwrap());
            let worker = Worker::new(thread::current(), Outbox::new(ours), turns, shared);
            let worker: &'static Worker = Box::leak(Box::new(worker));
            thread::spawn(move || read(worker));
            let mut played = Self {
                worker,
                input: ManuallyDrop::new(input),
                output: ManuallyDrop::new(FrameReader::new(output)),
                back: Vec::new(),
            };
            played.send(Kind::Hello, 0, &write_hello());
            played
        }

        fn send(&mut self, kind: Kind, id: u32, body: &[u8]) {
            self.input.write_all(&wire(kind, id, body)).unwrap();
        }

        fn start(&mut self, run: u32, code: &str) {
            let length = (code.len() as u32 * 2).to_le_bytes();
            assert!(code.len() < 1 << 13);
            let low = (length[0] & 0x7f) | 0x80;
            let high = (u16::from_le_bytes([length[0], length[1]]) >> 7) as u8;
            let text = [&[low, high], code.as_bytes()].concat();
            self.send(Kind::Text, run, &text);
            // Tenant, no environment, nothing ahead, MiB of heap and buffers, a day of cpu and wall, bytes of output and of a
            // value (10,000: the arguments of all open calls count together), calls, the text, no modules, one function "f", and
            // at offset 24 `undefined`.
            let mut body = vec![run as u8, 0, 0, 64, 64];
            body.extend([0x80, 0xb8, 0x99, 0x29].repeat(2));
            body.extend([100, 0x90, 0x4e, 8, run as u8, 0, 1, 2, b'f']);
            body.resize(body.len().next_multiple_of(8), 0);
            body.push(0);
            self.send(Kind::Start, run, &body);
        }

        /// The next message: its kind, its run and the number it begins with, which for a call is its own.
        fn next(&mut self) -> (u16, u32, u32) {
            let header = self.output.next_frame().unwrap().unwrap();
            let body = self.output.body(header, u32::MAX).unwrap().unwrap();
            let mut number = 0;
            for (at, byte) in body.iter().take(5).enumerate() {
                number |= u32::from(byte & 0x7f) << (7 * at);
                if *byte < 0x80 {
                    break;
                }
            }
            if header.kind == Kind::Back as u16 {
                self.back.push(header.id);
            }
            (header.kind, header.id, number)
        }

        /// Of a program of [`CALLS`].
        fn call_of(&mut self, run: u32) -> u32 {
            loop {
                let (kind, id, call) = self.next();
                assert_ne!((kind, id), (Kind::Ended as u16, run));
                if (kind, id) == (Kind::Call as u16, run) {
                    return call;
                }
            }
        }

        fn end_of(&mut self, run: u32) {
            while !matches!(self.next(), (kind, id, _) if (kind, id) == (Kind::Ended as u16, run)) {
            }
        }

        /// Answers until the program waits with the turn. `call` is the one to answer. Gives the last one, which has no answer.
        fn until_it_reads(&mut self, run: u32, mut call: u32) -> u32 {
            // On a busy machine it may not come to wait in time.
            for _ in 0..10_000 {
                self.send(Kind::Answer, run, &failed(call));
                call = self.call_of(run);
                while self.worker.turns.holder() == Holder::Nobody {
                    thread::yield_now();
                }
                if self.worker.turns.holder() == Holder::Program {
                    return call;
                }
            }
            panic!("it never reads");
        }

        /// Answers some times, and the reader has the turn all the time.
        fn assert_only_the_reader_reads(&mut self, run: u32, mut call: u32, length: usize) -> u32 {
            for _ in 0..100 {
                let answer = if length == 0 {
                    failed(call)
                } else {
                    error_of(call, length)
                };
                self.send(Kind::Answer, run, &answer);
                call = self.call_of(run);
                for _ in 0..20 {
                    assert_eq!(self.worker.turns.holder(), Holder::Reader);
                    thread::yield_now();
                }
            }
            call
        }
    }

    fn wire(kind: Kind, id: u32, body: &[u8]) -> Vec<u8> {
        let mut wire = Vec::new();
        for frame in kind.frames(id, body) {
            frame.write_to(&mut wire).unwrap();
        }
        wire
    }

    fn varint(mut number: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        while number >= 0x80 {
            bytes.push(number as u8 | 0x80);
            number >>= 7;
        }
        bytes.push(number as u8);
        bytes
    }

    fn failed(call: u32) -> Vec<u8> {
        [varint(call), vec![2]].concat()
    }

    /// Of so many bytes, an error with a long text.
    fn error_of(call: u32, length: usize) -> Vec<u8> {
        let head = [varint(call), vec![1]].concat();
        // The length of the text goes before it, and one byte comes after it.
        let most = length - head.len() - 1;
        let text = (1..4).map(|bytes| most - bytes);
        let text = text
            .into_iter()
            .find(|text| varint(*text as u32 * 2).len() + text == most);
        let text = text.expect("a text of that length");
        [head, varint(text as u32 * 2), vec![b'x'; text], vec![0]].concat()
    }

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
        give(&worker, &mut answers, false);
        let handed = isotape_core::counts().answers_handed - before;
        assert_eq!(handed, 2, "once for each run");
        for _ in 0..2 {
            assert_eq!(said.recv().unwrap()[0], 0, "finished");
        }
    }

    #[test]
    fn what_comes_while_a_program_reads_reaches_who_it_is_for() {
        let _alone = ANSWERS.lock().unwrap_or_else(PoisonError::into_inner);
        let mut played = Played::new(false);
        played.start(1, CALLS);
        let first = played.call_of(1);
        let call = played.until_it_reads(1, first);
        // Another run ends, though nobody answers the first.
        played.start(2, "export default 1");
        played.end_of(2);

        // Half a message, then the rest.
        let mut call = call;
        for half in 1..HEADER_BYTES + 2 {
            call = played.until_it_reads(1, call);
            let answer = wire(Kind::Answer, 1, &failed(call));
            let (begin, rest) = answer.split_at(half);
            played.input.write_all(begin).unwrap();
            while played.worker.turns.holder() != Holder::Reader {
                thread::yield_now();
            }
            played.input.write_all(rest).unwrap();
            call = played.call_of(1);

            // An answer, and half of something else. The rest comes only after the next call.
            call = played.until_it_reads(1, call);
            let other = wire(Kind::Bytes, 100 + half as u32, b"abc");
            let (begin, rest) = other.split_at(half);
            let both = [&wire(Kind::Answer, 1, &failed(call)), begin].concat();
            played.input.write_all(&both).unwrap();
            call = played.call_of(1);
            played.input.write_all(rest).unwrap();
        }

        played.until_it_reads(1, call);
        played.send(Kind::Cancel, 1, &[]);
        played.end_of(1);
        played.start(3, "export default 1");
        played.end_of(3);
    }

    #[test]
    fn a_program_reads_nothing_beside_another_one_or_among_strangers() {
        let _alone = ANSWERS.lock().unwrap_or_else(PoisonError::into_inner);
        let mut played = Played::new(false);
        played.start(1, CALLS);
        let call = played.call_of(1);
        played.start(2, CALLS);
        played.call_of(2);
        let call = played.assert_only_the_reader_reads(1, call, 0);
        played.send(Kind::Cancel, 2, &[]);
        played.end_of(2);
        played.until_it_reads(1, call);

        let mut shared = Played::new(true);
        shared.start(1, CALLS);
        let call = shared.call_of(1);
        shared.assert_only_the_reader_reads(1, call, 0);
    }

    /// The program could read only the beginning of it, and the reader would have to wake each time for the rest.
    #[test]
    fn after_an_answer_that_is_not_read_at_once_the_reader_goes_on() {
        let _alone = ANSWERS.lock().unwrap_or_else(PoisonError::into_inner);
        let mut played = Played::new(false);
        played.start(1, CALLS);
        let most = READ_BYTES - HEADER_BYTES;
        let call = played.call_of(1);
        let call = played.assert_only_the_reader_reads(1, call, most + 1);
        played.until_it_reads(1, call);
    }

    /// The same if one read does not bring them all, or only some of them: else it would be wrong about each long one.
    #[test]
    fn beside_answers_that_are_not_read_at_once_the_reader_goes_on() {
        let _alone = ANSWERS.lock().unwrap_or_else(PoisonError::into_inner);
        for (together, lengths) in [(8, [3000, 3000]), (1, [100, 20_000]), (1, [100, 70_000])] {
            let mut played = Played::new(false);
            let calls = format!(
                "export default async (_, {{ f }}) => {{
                   for (;;) await Promise.allSettled(Array.from({{ length: {together} }}, () => f()));
                 }}"
            );
            played.start(1, &calls);
            for round in 0..100 {
                let calls: Vec<_> = (0..together).map(|_| played.call_of(1)).collect();
                // It learns of them with the first long one.
                for _ in 0..if round < 2 { 0 } else { 20 } {
                    assert_eq!(played.worker.turns.holder(), Holder::Reader);
                    thread::yield_now();
                }
                // No page of the pipe ends where one of the short ones does.
                let answers = calls
                    .iter()
                    .map(|&call| wire(Kind::Answer, 1, &error_of(call, lengths[round % 2])));
                let answers: Vec<_> = answers.flatten().collect();
                played.input.write_all(&answers).unwrap();
            }
        }
    }

    /// Until then the next one that is not read at once may come soon.
    #[test]
    fn the_reader_lets_go_after_answers_that_were_read_at_once_enough_times_in_a_row() {
        let (theirs, _input) = io::pipe().unwrap();
        let mut reading = Reading::new(File::from(OwnedFd::from(theirs)), None);
        assert!(reading.may_rest(), "nothing has come yet");
        for _ in 0..2 {
            reading.at_once = false;
            for _ in 0..16 {
                assert!(!reading.may_rest());
            }
            assert!(reading.may_rest());
            assert!(reading.may_rest());
        }
    }

    /// A timer or the bell ends it. The reader would wake for each, for nothing: the answer may take long.
    #[test]
    fn the_reader_goes_on_after_a_long_wait_in_which_nothing_came() {
        let _alone = ANSWERS.lock().unwrap_or_else(PoisonError::into_inner);
        let mut played = Played::new(false);
        played.start(1, CALLS);
        let call = played.call_of(1);
        played.until_it_reads(1, call);
        let turns = &played.worker.turns;
        while !turns.waits().1 {
            thread::yield_now();
        }
        let before = turns.waits().0;
        turns.ring();
        while turns.waits().0 == before {
            thread::yield_now();
        }
        assert_eq!(turns.holder(), Holder::Reader);
    }

    /// Its frames come between the answers, and the program would read the beginning of each, on its own processor time.
    #[test]
    fn while_a_long_message_comes_in_parts_the_reader_goes_on() {
        let _alone = ANSWERS.lock().unwrap_or_else(PoisonError::into_inner);
        let mut played = Played::new(false);
        played.start(1, CALLS);
        let mut call = played.call_of(1);
        for (kind, id) in [(Kind::Bytes, 8), (Kind::Text, 9)] {
            call = played.until_it_reads(1, call);
            // A text of 70,000 characters. As bytes they are any.
            let body = [&varint(140_000)[..], &[b' '; 70_000]].concat();
            let message = wire(kind, id, &body);
            let (begin, rest) = message.split_at(64 * 1024);
            played.input.write_all(begin).unwrap();
            while played.worker.turns.holder() != Holder::Reader {
                thread::yield_now();
            }
            call = played.assert_only_the_reader_reads(1, call, 0);
            played.input.write_all(rest).unwrap();
        }
        played.until_it_reads(1, call);
    }

    /// The reader lets go only together with answers that a program takes. Else nobody would read for a while.
    #[test]
    fn the_reader_keeps_the_turn_if_the_program_is_over() {
        let _alone = ANSWERS.lock().unwrap_or_else(PoisonError::into_inner);
        let nowhere = File::options().write(true).open("/dev/null").unwrap();
        let worker = Worker::for_tests(Outbox::new(nowhere));
        let answer = |call| {
            let answer = Answered {
                call,
                answer: Answer::Failed,
                bytes: 2,
            };
            vec![(1, answer)]
        };
        for (code, holder) in [
            ("export default 1", Holder::Reader),
            (
                "export default (_, { f }) => {
                   for (let i = 0; i < 2; i++) f().catch(() => 0);
                   return new Promise(() => setTimeout(() => {}, 1e8));
                 }",
                Holder::Nobody,
            ),
        ] {
            let (sender, said) = mpsc::channel();
            let program = Program::new(code).host_function("f");
            let run = isotape_core::start(program, Tell(sender)).unwrap();
            let calls = match said.recv().unwrap() {
                Said::Ended(_) => [1, 2],
                Said::Call(first) => match said.recv().unwrap() {
                    Said::Call(second) => [first, second],
                    Said::Ended(_) => panic!("{code}"),
                },
            };
            worker.lock().runs.insert(1, run);
            give(&worker, &mut answer(calls[0]), false);
            assert_eq!(worker.turns.holder(), Holder::Reader);
            give(&worker, &mut answer(calls[1]), true);
            assert_eq!(worker.turns.holder(), holder, "{code}");
            if holder == Holder::Nobody {
                worker.lock().runs[&1].cancel();
                said.recv().unwrap();
            }
        }
    }

    /// It keeps its place until its isolate is gone. The service may start the next one before that if there is another place.
    #[test]
    fn a_program_reads_itself_while_the_isolate_of_a_large_one_goes() {
        let _alone = ANSWERS.lock().unwrap_or_else(PoisonError::into_inner);
        let mut played = Played::new(false);
        // Freeing so many blocks takes much longer than to start a small program, but a busy machine may do that late.
        let large = "const all = Array.from({ length: 200_000 }, () => new Uint8Array(100));
            export default async (_, { f }) => { for (;;) try { await f() } catch (e) { if (e.message[0] === 'x') return } }";
        for run in (1..100).step_by(2) {
            played.start(run, large);
            let call = played.call_of(run);
            // It has the turn at its end, or had it just before.
            let call = played.until_it_reads(run, call);
            played.send(Kind::Answer, run, &error_of(call, 100));
            played.end_of(run);
            played.start(run + 1, CALLS);
            let call = played.call_of(run + 1);
            played.until_it_reads(run + 1, call);
            let was_there = !played.back.contains(&run);
            played.send(Kind::Cancel, run + 1, &[]);
            played.end_of(run + 1);
            while !played.back.contains(&run) {
                played.next();
            }
            if was_there {
                return;
            }
        }
        panic!("the isolate was always gone before");
    }

    /// Else it would do the work for others, on its own processor time.
    #[test]
    fn a_program_leaves_all_but_its_answers_to_the_reader() {
        let (theirs, mut input) = io::pipe().unwrap();
        let worker = Worker::for_tests(Outbox::new(File::open("/dev/null").unwrap()));
        let worker: &'static Worker = Box::leak(Box::new(worker));
        let mut reading = Reading::new(File::from(OwnedFd::from(theirs)), None);
        let messages = [
            wire(Kind::Hello, 0, &write_hello()),
            wire(Kind::Text, 1, b"\x02x"),
        ];
        input.write_all(&messages.concat()).unwrap();
        reading.next(worker);
        let mut answers = VecDeque::new();
        assert!(reading.answers_for(worker, 1, &mut answers));
        assert!(answers.is_empty() && reading.objects.texts.is_empty());
        reading.next(worker);
        assert_eq!(reading.objects.texts.len(), 1);
        // Else it would find the end again and again.
        drop(input);
        assert!(reading.answers_for(worker, 1, &mut answers));
    }

    /// The system says only once that a pipe is broken, and the reader is to end the process with the reason.
    #[cfg(target_os = "linux")]
    #[test]
    fn why_the_pipe_failed_is_kept_for_the_reader() {
        use std::os::unix::net::UnixStream;

        let broken = || {
            let (theirs, ours) = UnixStream::pair().unwrap();
            (&theirs).write_all(b"never read").unwrap();
            drop(ours);
            Reading::new(File::from(OwnedFd::from(theirs)), None)
        };
        assert!(broken().fill().is_err(), "the reader finds it");
        let worker = Worker::for_tests(Outbox::new(File::open("/dev/null").unwrap()));
        let worker: &'static Worker = Box::leak(Box::new(worker));
        let mut reading = broken();
        let mut answers = VecDeque::new();
        assert!(reading.answers_for(worker, 1, &mut answers), "it lets go");
        assert!(reading.fill().is_err());
        assert!(reading.fill().is_ok(), "the system does not say it again");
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
