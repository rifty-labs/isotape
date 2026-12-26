//! Plays the service: starts the real worker process and speaks the protocol with it over real
//! pipes. Messages to the worker are written with code of its own, and those from it read so.
#![allow(dead_code, reason = "each test uses a part")]
#![allow(
    clippy::result_large_err,
    reason = "`Err` hands a message back that is kept for later"
)]

#[path = "../../../isotape-core/tests/common/mod.rs"]
pub mod run_end;

pub mod hostile;

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use isotape_protocol::{FrameReader, frames, write_hello};
#[allow(unused_imports, reason = "each test uses a part")]
pub use run_end::model::{Model, object};
#[allow(unused_imports, reason = "each test uses a part")]
pub use run_end::{Ended, Outcome, show, string};
use run_end::{Reader, model};

const HELLO: u16 = 1;
pub const START: u16 = 2;
pub const PREPARE: u16 = 5;
pub const ENVIRONMENT: u16 = 8;
pub const ANSWER: u16 = 3;
pub const CANCEL: u16 = 4;
pub const TEXT: u16 = 6;
pub const BYTES: u16 = 7;
pub const RELEASE: u16 = 9;
pub const LOAD_AHEAD: u16 = 10;

/// More than any program here needs, so that a slow machine does not change an outcome.
pub const LONG: u32 = 120_000;

#[derive(Debug)]
pub enum Message {
    Hello,
    Unavailable(String),
    Call(Call),
    Ended(u32, Ended),
    Leaving,
    /// The tenant that left the most, or 0.
    WornOut(u32),
    /// The run, and how many bytes of answers its program has taken.
    Taken(u32, u32),
    Back(u32),
}

#[derive(Debug)]
pub struct Call {
    pub run: u32,
    pub call: u32,
    pub function: u32,
    pub value: Model,
}

/// What a run gets. The defaults suit a small program that must not reach a limit.
pub struct Job<'a> {
    pub tenant: u32,
    pub code: &'a str,
    pub modules: &'a [(&'a str, &'a str)],
    /// 0 is none.
    pub environment: u32,
    /// 0 is nothing, 1 auto, 2 everything.
    pub keep_ready: u32,
    pub host: &'a [&'a str],
    pub input: Model,
    /// The input is an array of these shared bytes instead, if there are any.
    pub shared_bytes: &'a [u32],
    /// Or of long bytes in the file: where each begins, and how long it is.
    pub places: &'a [(u32, u32)],
    pub heap_mib: u32,
    pub buffers_mib: u32,
    pub cpu_ms: u32,
    pub wall_ms: u32,
    pub output_bytes: u32,
    pub value_bytes: u32,
    pub host_calls: u32,
}

impl Default for Job<'_> {
    fn default() -> Self {
        Self {
            tenant: 1,
            code: "",
            modules: &[],
            environment: 0,
            keep_ready: 1,
            host: &[],
            input: Model::Undefined,
            shared_bytes: &[],
            places: &[],
            heap_mib: 64,
            buffers_mib: 64,
            cpu_ms: LONG,
            wall_ms: LONG,
            output_bytes: 1 << 20,
            value_bytes: 8 << 20,
            host_calls: 8,
        }
    }
}

impl<'a> Job<'a> {
    pub fn new(code: &'a str) -> Self {
        Self {
            code,
            ..Self::default()
        }
    }

    /// An old-style script, whose result is its last expression.
    pub fn script(source: &str) -> Self {
        Self {
            input: string(source),
            ..Self::new("export default (script) => (0, eval)(script)")
        }
    }
}

pub struct Service {
    child: Child,
    input: Option<ChildStdin>,
    /// What [`Self::at_once`] collects.
    together: Option<Vec<u8>>,
    messages: Receiver<Message>,
    /// Came while a test waited for another one.
    kept: VecDeque<Message>,
    errors: JoinHandle<String>,
    last_run: u32,
    last_object: u32,
    pause: Arc<Pause>,
}

/// Whether the service reads what the worker sends.
#[derive(Default)]
struct Pause(Mutex<bool>, Condvar);

impl Pause {
    fn set(&self, is_on: bool) {
        *self.0.lock().unwrap() = is_on;
        self.1.notify_all();
    }

    fn wait(&self) {
        let is_on = self.0.lock().unwrap();
        drop(self.1.wait_while(is_on, |is_on| *is_on).unwrap());
    }
}

/// Counts the reads that brought something.
struct CountingReads<R>(R, Arc<AtomicU32>);

impl<R: Read> Read for CountingReads<R> {
    fn read(&mut self, room: &mut [u8]) -> std::io::Result<usize> {
        let read = self.0.read(room)?;
        self.1.fetch_add(u32::from(read > 0), Ordering::Relaxed);
        Ok(read)
    }
}

#[derive(Debug, PartialEq)]
pub struct End {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    /// What the process said on descriptor 2.
    pub said: String,
}

impl End {
    /// It ended because the service closed the pipe, and had nothing to say.
    #[track_caller]
    pub fn assert_quiet(&self) {
        assert_eq!((self.code, self.said.as_str()), (Some(0), ""), "{self:?}");
    }

    /// It ended by itself, and one line says why.
    #[track_caller]
    pub fn assert_said(&self, code: i32, why: &str) {
        let line = self
            .said
            .strip_prefix("isotape: the worker process ends: ")
            .unwrap_or_else(|| panic!("{self:?}"));
        assert!(line.contains(why), "no {why:?} in {self:?}");
        assert_eq!(self.said.lines().count(), 1, "{self:?}");
        assert_eq!(self.code, Some(code), "{self:?}");
    }
}

pub fn command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_isotape-worker"));
    command
        .arg("serve")
        .env_clear()
        .envs([("TZ", "UTC"), ("LC_ALL", "en_US.UTF-8")]);
    command
}

impl Service {
    /// A worker that has said hello.
    pub fn new() -> Self {
        let mut service = Self::with(command());
        let first = service.next();
        assert!(matches!(first, Message::Hello), "{first:?}");
        service
    }

    pub fn with(command: Command) -> Self {
        let mut service = Self::silent(command);
        service.send(HELLO, 0, &write_hello());
        service
    }

    /// Has said nothing yet.
    pub fn silent(command: Command) -> Self {
        Self::over(command, Stdio::piped(), |output| output.unwrap())
    }

    /// From the next frame on nothing is read, until it [reads on](Self::reads_on).
    pub fn stops_reading(&self) {
        self.pause.set(true);
    }

    pub fn reads_on(&self) {
        self.pause.set(false);
    }

    /// A worker that has said hello, and how often it has written to its pipe since it started. The
    /// pipe keeps every write of up to 4096 bytes apart, and gives one at a time.
    #[cfg(target_os = "linux")]
    pub fn counting_writes() -> (Self, Arc<AtomicU32>) {
        use std::fs::File;
        use std::os::fd::FromRawFd;

        let mut ends = [0; 2];
        // SAFETY: `ends` has room for the two descriptors.
        let made = unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_DIRECT | libc::O_CLOEXEC) };
        assert_eq!(made, 0, "{}", std::io::Error::last_os_error());
        // SAFETY: the system has just made them, and nobody else has them.
        let [reader, writer] = ends.map(|end| unsafe { File::from_raw_fd(end) });
        let writes = Arc::new(AtomicU32::new(0));
        let count = writes.clone();
        let mut service = Self::over(command(), writer.into(), |_| CountingReads(reader, count));
        service.send(HELLO, 0, &write_hello());
        let first = service.next();
        assert!(matches!(first, Message::Hello), "{first:?}");
        (service, writes)
    }

    /// `output` gives the end of the pipe that the worker's messages come out of.
    fn over<R: Read + Send + 'static>(
        mut command: Command,
        stdout: Stdio,
        output: impl FnOnce(Option<ChildStdout>) -> R,
    ) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(stdout)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // It holds an end of the pipe, which would then never close.
        drop(command);
        let output = output(child.stdout.take());
        let mut errors = child.stderr.take().unwrap();
        let (sender, messages) = channel();
        let pause = Arc::new(Pause::default());
        let paused = pause.clone();
        thread::spawn(move || {
            let mut reader = FrameReader::new(output);
            while let Some(header) = reader.next_frame().unwrap_or(None) {
                paused.wait();
                let Ok(body) = reader.body(header, u32::MAX) else {
                    return;
                };
                if let Some(body) = body
                    && sender.send(read(header.kind, header.id, &body)).is_err()
                {
                    return;
                }
            }
        });
        let errors = thread::spawn(move || {
            let mut said = Vec::new();
            errors.read_to_end(&mut said).unwrap();
            String::from_utf8_lossy(&said).into_owned()
        });
        Self {
            pause,
            input: child.stdin.take(),
            together: None,
            child,
            messages,
            kept: VecDeque::new(),
            errors,
            last_run: 0,
            last_object: 0,
        }
    }

    /// Of the process.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// The worker may have ended already: whoever cares looks at its end.
    pub fn write(&mut self, bytes: &[u8]) {
        if let Some(together) = &mut self.together {
            return together.extend_from_slice(bytes);
        }
        let _ = self.input.as_mut().unwrap().write_all(bytes);
    }

    /// What `send` sends goes to the pipe in one write, and the worker reads up to 4096 bytes of it in one.
    pub fn at_once(&mut self, send: impl FnOnce(&mut Self)) {
        self.together = Some(Vec::new());
        send(self);
        let bytes = self.together.take().unwrap();
        self.write(&bytes);
    }

    pub fn send(&mut self, kind: u16, id: u32, body: &[u8]) {
        let mut bytes = Vec::with_capacity(body.len() + 100);
        for frame in frames(kind, id, body) {
            frame.write_to(&mut bytes).unwrap();
        }
        self.write(&bytes);
    }

    pub fn text(&mut self, text: &str) -> u32 {
        self.last_object += 1;
        let mut body = Vec::new();
        put_string(&mut body, text);
        self.send(TEXT, self.last_object, &body);
        self.last_object
    }

    pub fn environment(&mut self, state: &[u8]) -> u32 {
        self.last_object += 1;
        self.send(ENVIRONMENT, self.last_object, state);
        self.last_object
    }

    pub fn load_ahead(&mut self, environment: u32, job: &Job) {
        let mut body = Vec::new();
        put_varint(&mut body, job.heap_mib);
        put_varint(&mut body, job.buffers_mib);
        self.send(LOAD_AHEAD, environment, &body);
    }

    pub fn shared_bytes(&mut self, bytes: &[u8]) -> u32 {
        self.last_object += 1;
        self.send(BYTES, self.last_object, bytes);
        self.last_object
    }

    pub fn release(&mut self, object: u32) {
        self.send(RELEASE, object, &[]);
    }

    /// Runs a setup: of a job only the code, the modules and the limits.
    pub fn prepare(&mut self, setup: &Job) -> u32 {
        let mut body = Vec::new();
        for number in [
            setup.heap_mib,
            setup.buffers_mib,
            setup.cpu_ms,
            setup.wall_ms,
        ] {
            put_varint(&mut body, number);
        }
        put_string(&mut body, setup.code);
        put_varint(&mut body, setup.modules.len() as u32);
        for (name, source) in setup.modules {
            put_string(&mut body, name);
            put_string(&mut body, source);
        }
        self.last_run += 1;
        self.send(PREPARE, self.last_run, &body);
        self.last_run
    }

    pub fn start(&mut self, job: &Job) -> u32 {
        let code = self.text(job.code);
        self.start_text(code, job)
    }

    /// Runs a text the worker has, instead of the job's.
    pub fn start_text(&mut self, code: u32, job: &Job) -> u32 {
        let body = self.start_body(code, job);
        self.last_run += 1;
        self.send(START, self.last_run, &body);
        self.last_run
    }

    pub fn start_body(&mut self, code: u32, job: &Job) -> Vec<u8> {
        let modules: Vec<(&str, u32)> = job
            .modules
            .iter()
            .map(|(name, source)| (*name, self.text(source)))
            .collect();
        let mut body = Vec::new();
        for number in [
            job.tenant,
            job.environment,
            job.keep_ready,
            job.heap_mib,
            job.buffers_mib,
            job.cpu_ms,
            job.wall_ms,
            job.output_bytes,
            job.value_bytes,
            job.host_calls,
            code,
            modules.len() as u32,
        ] {
            put_varint(&mut body, number);
        }
        for (name, text) in modules {
            put_string(&mut body, name);
            put_varint(&mut body, text);
        }
        put_varint(&mut body, job.host.len() as u32);
        for name in job.host {
            put_string(&mut body, name);
        }
        body.resize(body.len().next_multiple_of(8), 0);
        match (job.shared_bytes, job.places) {
            ([], []) => body.extend(model::encode(&job.input, u32::MAX).unwrap()),
            ([], places) => run_end::put_places(&mut body, places),
            (ids, _) => put_shared_bytes(&mut body, ids),
        }
        body
    }

    /// Answers with an array of shared bytes.
    pub fn answer_shared_bytes(&mut self, call: &Call, ids: &[u32]) {
        let mut body = Vec::new();
        put_varint(&mut body, call.call);
        body.push(0);
        put_shared_bytes(&mut body, ids);
        self.send(ANSWER, call.run, &body);
    }

    /// Answers with an array of long bytes in the file.
    pub fn answer_places(&mut self, call: &Call, places: &[(u32, u32)]) {
        let mut body = Vec::new();
        put_varint(&mut body, call.call);
        body.push(0);
        run_end::put_places(&mut body, places);
        self.send(ANSWER, call.run, &body);
    }

    pub fn answer(&mut self, call: &Call, value: &Model) {
        let mut body = Vec::new();
        put_varint(&mut body, call.call);
        body.push(0);
        // Strings are aligned by their place in the message, so the value cannot be made apart.
        model::encode_into(&mut body, value, u32::MAX).unwrap();
        self.send(ANSWER, call.run, &body);
    }

    pub fn answer_error(&mut self, call: &Call, message: &str, code: &str) {
        let mut body = Vec::new();
        put_varint(&mut body, call.call);
        body.push(1);
        put_string(&mut body, message);
        body.push(1);
        put_string(&mut body, code);
        self.send(ANSWER, call.run, &body);
    }

    pub fn answer_failed(&mut self, call: &Call) {
        let mut body = Vec::new();
        put_varint(&mut body, call.call);
        body.push(2);
        self.send(ANSWER, call.run, &body);
    }

    pub fn cancel(&mut self, run: u32) {
        self.send(CANCEL, run, &[]);
    }

    #[track_caller]
    pub fn next(&mut self) -> Message {
        self.kept.pop_front().unwrap_or_else(|| self.receive())
    }

    #[track_caller]
    fn receive(&mut self) -> Message {
        if let Ok(message) = self.messages.recv() {
            return message;
        }
        let status = self.child.wait();
        let errors = std::mem::replace(&mut self.errors, thread::spawn(String::new));
        let said = errors.join().unwrap();
        panic!(
            "the worker ended: {status:?}, {said:?}, after {:?}",
            self.kept
        )
    }

    /// The first message that `wanted` takes. The others are kept, in their order.
    #[track_caller]
    fn wait<T>(&mut self, wanted: impl Fn(Message) -> Result<T, Message>) -> T {
        for passed in 0..self.kept.len() {
            match wanted(self.kept.pop_front().unwrap()) {
                Ok(found) => {
                    // Those before it are at the back now, and go to the front again.
                    self.kept.rotate_right(passed);
                    return found;
                }
                Err(other) => self.kept.push_back(other),
            }
        }
        loop {
            match wanted(self.receive()) {
                Ok(found) => return found,
                Err(other) => self.kept.push_back(other),
            }
        }
    }

    #[track_caller]
    pub fn end_of(&mut self, run: u32) -> Ended {
        self.wait(|message| match message {
            Message::Ended(id, ended) if id == run => Ok(ended),
            other => Err(other),
        })
    }

    /// Waits until the worker says that it is worn out, and by whom.
    #[track_caller]
    pub fn worn_out(&mut self) -> u32 {
        self.wait(|message| match message {
            Message::WornOut(by) => Ok(by),
            other => Err(other),
        })
    }

    #[track_caller]
    pub fn first_end_of(&mut self, runs: &[u32]) -> (u32, Ended) {
        self.wait(|message| match message {
            Message::Ended(id, ended) if runs.contains(&id) => Ok((id, ended)),
            other => Err(other),
        })
    }

    /// Waits until the thread of a run that has ended is back.
    #[track_caller]
    pub fn back(&mut self, run: u32) {
        self.wait(|message| match message {
            Message::Back(id) if id == run => Ok(()),
            other => Err(other),
        });
    }

    /// `None` if the worker ends first.
    pub fn end_of_if_alive(&mut self, run: u32) -> Option<Ended> {
        loop {
            match self.messages.recv().ok()? {
                Message::Ended(id, ended) if id == run => return Some(ended),
                other => self.kept.push_back(other),
            }
        }
    }

    #[track_caller]
    pub fn call_of(&mut self, run: u32) -> Call {
        self.wait(|message| match message {
            Message::Call(call) if call.run == run => Ok(call),
            Message::Ended(id, ended) if id == run => panic!("no call: {ended:?}"),
            other => Err(other),
        })
    }

    /// Waits until the worker says that it is leaving. For after the end of the lost run: on a busy machine
    /// that can come before the worker knows that the program is lost. Another run waits until it does, and is
    /// handed back only after the word. If nothing is lost it just runs, so this has an end then, too.
    #[track_caller]
    pub fn leaving(&mut self) {
        let next = self.start(&Job::new("export default 'nothing was lost'"));
        self.wait(|message| match message {
            Message::Leaving => Ok(()),
            Message::Ended(id, ended) if id == next => panic!("it is not leaving: {ended:?}"),
            other => Err(other),
        });
        assert_eq!(self.end_of(next).outcome, Outcome::NotBegun);
    }

    #[track_caller]
    pub fn run(&mut self, job: &Job) -> Ended {
        let run = self.start(job);
        self.end_of(run)
    }

    /// Closes the pipe.
    pub fn close(mut self) -> End {
        self.input = None;
        self.end()
    }

    /// Waits until the worker ends by itself.
    pub fn end(mut self) -> End {
        self.reads_on();
        let status = self.child.wait().unwrap();
        let said = self.errors.join().unwrap();
        End {
            code: status.code(),
            signal: status.signal(),
            said,
        }
    }
}

fn read(kind: u16, id: u32, body: &[u8]) -> Message {
    match kind {
        1 => {
            assert_eq!(body, write_hello());
            Message::Hello
        }
        17 => {
            assert_eq!((id, body[0]), (0, 0), "not the sandbox");
            let text = Reader(body, 1).text();
            Message::Unavailable(text)
        }
        18 => {
            let mut reader = Reader(body, 0);
            let call = Call {
                run: id,
                call: reader.varint(),
                function: reader.varint(),
                value: reader.value(),
            };
            assert_eq!(reader.1, body.len(), "bytes after the end");
            Message::Call(call)
        }
        19 => Message::Ended(id, Ended::read(body)),
        20 => {
            assert_eq!((id, body.len()), (0, 0));
            Message::Leaving
        }
        21 => {
            let mut reader = Reader(body, 0);
            let tenant = reader.varint();
            assert_eq!((id, reader.1), (0, body.len()));
            Message::WornOut(tenant)
        }
        22 => {
            let mut reader = Reader(body, 0);
            let taken = Message::Taken(id, reader.varint());
            assert_eq!(reader.1, body.len(), "bytes after the end");
            taken
        }
        23 => {
            assert_eq!(body.len(), 0);
            Message::Back(id)
        }
        other => panic!("no message to the service has the kind {other}"),
    }
}

pub fn put_varint(body: &mut Vec<u8>, mut number: u32) {
    while number >= 0x80 {
        body.push(number as u8 | 0x80);
        number >>= 7;
    }
    body.push(number as u8);
}

pub fn put_string(body: &mut Vec<u8>, text: &str) {
    let units = model::units(text);
    let wide = units.iter().any(|&unit| unit > 0xff);
    put_varint(body, units.len() as u32 * 2 + u32::from(wide));
    if !wide {
        body.extend(units.iter().map(|&unit| unit as u8));
        return;
    }
    if body.len() % 2 == 1 {
        body.push(0);
    }
    body.extend(units.iter().flat_map(|unit| unit.to_le_bytes()));
}

/// An array of them.
pub fn put_shared_bytes(body: &mut Vec<u8>, ids: &[u32]) {
    body.push(10);
    put_varint(body, ids.len() as u32);
    for &id in ids {
        body.push(12);
        put_varint(body, id);
    }
}
