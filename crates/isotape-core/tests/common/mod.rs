//! What a run ends in, read out of the message `ended` by code of its own, and a way to run a
//! program in this process and wait for it.
#![allow(dead_code, reason = "each test uses a part")]

#[path = "../../../isotape-protocol/tests/common/mod.rs"]
pub mod model;

use std::sync::mpsc;
use std::sync::{Arc, Weak};

use isotape_core::{Answer, Error, Input, Limits, Lost, Outlet, Program, Run, Setup, Snapshot};
use isotape_protocol::Violation;
use model::Model;

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Ok(Model),
    Error(Failure),
    Limit(&'static str),
    Cancelled,
    InputTooLarge,
    LimitsTooSmall {
        heap_mib: u32,
        buffers_mib: u32,
    },
    /// The state a setup left.
    Environment(Vec<u8>),
    CannotBeKept(String),
    NotBegun,
    NoRoom,
}

#[derive(Debug, PartialEq)]
pub struct Failure {
    pub name: String,
    pub message: String,
    pub stack: String,
    /// `undefined` if there is none.
    pub code: Model,
}

#[derive(Debug)]
pub struct Ended {
    pub outcome: Outcome,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
    /// Its thread is not back.
    pub stays: bool,
    /// Its thread makes compiled forms now, and will be back.
    pub makes_forms: bool,
    /// Its thread gives back what the program held, and will be back.
    pub clears_up: bool,
    /// `None` if its thread is not back: nobody can count them then.
    pub calls_not_sent: Option<u32>,
    pub waited_ms: f64,
    pub wall_ms: f64,
    pub cpu_ms: f64,
}

impl Ended {
    pub fn read(body: &[u8]) -> Self {
        let mut reader = Reader(body, 0);
        let outcome = match reader.u8() {
            0 => Outcome::Ok(reader.value()),
            1 => Outcome::Error(Failure {
                name: reader.text(),
                message: reader.text(),
                stack: reader.text(),
                code: match reader.u8() {
                    0 => Model::Undefined,
                    1 => Model::String(reader.string()),
                    2 => Model::Number(reader.f64()),
                    other => panic!("no code starts with {other}"),
                },
            }),
            2 => Outcome::Limit(
                [
                    "memory",
                    "cpu",
                    "wall",
                    "value",
                    "process-memory",
                    "process-memory-of-all",
                ][reader.u8() as usize],
            ),
            3 => Outcome::Cancelled,
            4 => Outcome::InputTooLarge,
            5 => Outcome::LimitsTooSmall {
                heap_mib: reader.varint(),
                buffers_mib: reader.varint(),
            },
            6 => {
                let length = reader.varint() as usize;
                Outcome::Environment(reader.take(length).to_vec())
            }
            7 => Outcome::CannotBeKept(reader.text()),
            8 => Outcome::NotBegun,
            9 => Outcome::NoRoom,
            other => panic!("no outcome is {other}"),
        };
        let mut output = || {
            let length = reader.varint() as usize;
            reader.take(length).to_vec()
        };
        let (stdout, stderr) = (output(), output());
        let flags = reader.u8();
        let stays = flags & 2 != 0;
        assert!(flags < if stays { 4 } else { 30 }, "{flags}");
        let makes_forms = flags & 8 != 0;
        assert!(!makes_forms || matches!(outcome, Outcome::Ok(_)));
        let clears_up = flags & 16 != 0;
        let ended = Self {
            outcome,
            stdout,
            stderr,
            truncated: flags & 1 != 0,
            stays,
            makes_forms,
            clears_up,
            waited_ms: reader.f64(),
            wall_ms: reader.f64(),
            cpu_ms: reader.f64(),
            calls_not_sent: match flags & 4 {
                0 => (!stays).then_some(0),
                _ => Some(reader.varint()),
            },
        };
        assert_eq!(reader.1, body.len(), "bytes after the end");
        ended
    }

    /// The value as JavaScript would write it.
    #[track_caller]
    pub fn assert_value(&self, expected: &str) {
        match &self.outcome {
            Outcome::Ok(value) => assert_eq!(show(value), expected),
            _ => panic!("not a value: {self:?}"),
        }
    }

    #[track_caller]
    pub fn assert_limit(&self, limit: &str) {
        assert!(
            matches!(self.outcome, Outcome::Limit(reached) if reached == limit),
            "not {limit}: {self:?}"
        );
    }

    /// `text` is the name and the beginning of the message.
    #[track_caller]
    pub fn assert_error(&self, text: &str) -> &Failure {
        let Outcome::Error(failure) = &self.outcome else {
            panic!("not an error: {self:?}");
        };
        let said = match failure.name.as_str() {
            "" => failure.message.clone(),
            name => format!("{name}: {}", failure.message),
        };
        assert!(said.starts_with(text), "not {text:?}: {self:?}");
        failure
    }
}

/// Bytes and the place in them.
pub struct Reader<'a>(pub &'a [u8], pub usize);

impl<'a> Reader<'a> {
    pub fn take(&mut self, length: usize) -> &'a [u8] {
        let taken = &self.0[self.1..][..length];
        self.1 += length;
        taken
    }

    fn u8(&mut self) -> u8 {
        self.take(1)[0]
    }

    pub fn varint(&mut self) -> u32 {
        let mut value = 0;
        for shift in (0..).step_by(7) {
            let byte = self.u8();
            value |= u32::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                break;
            }
        }
        value
    }

    fn f64(&mut self) -> f64 {
        f64::from_le_bytes(self.take(8).try_into().unwrap())
    }

    fn string(&mut self) -> Vec<u16> {
        let head = self.varint() as usize;
        let units = head / 2;
        if head.is_multiple_of(2) {
            return self.take(units).iter().map(|&byte| byte.into()).collect();
        }
        if self.1 % 2 == 1 {
            assert_eq!(self.u8(), 0);
        }
        let pairs = self.take(units * 2).as_chunks().0;
        pairs.iter().map(|&pair| u16::from_le_bytes(pair)).collect()
    }

    pub fn text(&mut self) -> String {
        String::from_utf16_lossy(&self.string())
    }

    pub fn value(&mut self) -> Model {
        match self.u8() {
            0 => Model::Undefined,
            1 => Model::Null,
            2 => Model::Bool(false),
            3 => Model::Bool(true),
            4 => {
                let n = self.varint();
                Model::Number(((n >> 1) as i32 ^ -((n & 1) as i32)).into())
            }
            5 => Model::Number(self.f64()),
            6 => {
                let head = self.varint();
                let words = (0..head / 2)
                    .map(|_| u64::from_le_bytes(self.take(8).try_into().unwrap()))
                    .collect();
                Model::BigInt(head % 2 == 1, words)
            }
            7 => Model::String(self.string()),
            8 => Model::Date(self.f64()),
            9 => {
                let length = self.varint() as usize;
                if length >= 64 * 1024 {
                    let padding = self.1.next_multiple_of(8) - self.1;
                    assert!(self.take(padding).iter().all(|&byte| byte == 0));
                }
                Model::Bytes(self.take(length).to_vec())
            }
            10 => Model::Array((0..self.varint()).map(|_| self.value()).collect()),
            11 => Model::Object(
                (0..self.varint())
                    .map(|_| (self.string(), self.value()))
                    .collect(),
            ),
            // Where the longest bytes in it are. The service may do without.
            14 => {
                self.take(8);
                self.value()
            }
            tag => panic!("no value has the tag {tag}"),
        }
    }
}

pub fn show(value: &Model) -> String {
    let text = |units: &[u16]| format!("{:?}", String::from_utf16_lossy(units));
    let list = |parts: Vec<String>| parts.join(",");
    match value {
        Model::Undefined => "undefined".into(),
        Model::Null => "null".into(),
        Model::Bool(value) => value.to_string(),
        Model::Number(value) => value.to_string(),
        Model::BigInt(negative, words) => {
            let low = words.first().copied().unwrap_or(0);
            assert!(words.len() < 2, "not needed so far");
            format!("{}{low}n", if *negative { "-" } else { "" })
        }
        Model::String(units) => text(units),
        Model::Date(time) => format!("Date({time})"),
        Model::Bytes(bytes) => format!("bytes{bytes:?}"),
        Model::Array(elements) => format!("[{}]", list(elements.iter().map(show).collect())),
        Model::Object(entries) => {
            let entries = entries
                .iter()
                .map(|(key, value)| format!("{}:{}", text(key), show(value)));
            format!("{{{}}}", list(entries.collect()))
        }
        Model::Bad(_) => unreachable!("does not cross"),
    }
}

pub fn string(text: &str) -> Model {
    Model::String(model::units(text))
}

/// An array of long bytes that are in the file, each as where it begins and how long it is.
pub fn put_places(body: &mut Vec<u8>, places: &[(u32, u32)]) {
    body.extend([10, places.len() as u8]);
    for &(at, len) in places {
        body.push(13);
        body.extend(at.to_le_bytes());
        body.extend(len.to_le_bytes());
        while body.len() % 8 != len as usize % 8 {
            body.push(0);
        }
    }
}

pub fn input(value: &Model) -> Input {
    let message = model::encode(value, u32::MAX).unwrap();
    Input::in_message(&Arc::new(message), 0)
}

/// The same as the worker gives it: a program may have long bytes where they lie.
pub fn input_in_place(value: &Model) -> Input {
    input_in_its_message(value).0
}

/// The same, and what tells whether its message is still in memory.
pub fn input_in_its_message(value: &Model) -> (Input, Weak<Vec<u8>>) {
    let mut message = model::encode(value, u32::MAX).unwrap();
    // As the pipe is read: with room for the message and no more.
    message.shrink_to_fit();
    let start = message.as_mut_ptr();
    let message = Arc::new(message);
    let input = Input::in_message(&message, 0);
    // SAFETY: `start` is of this message, which nobody else has. Whoever calls this clones neither the input nor
    // the program it goes to.
    let input = unsafe { input.in_place(start) };
    (input, Arc::downgrade(&message))
}

/// For [`answered`].
struct Service(mpsc::Sender<Said>);

enum Said {
    Call(u32),
    Ended(Ended),
}

impl Outlet for Service {
    fn call(&self, call: u32, _: &mut Vec<u8>) {
        self.0.send(Said::Call(call)).unwrap();
    }
    fn leaving(&self, _: Lost) {
        eprintln!("a program did not stop");
        std::process::abort();
    }
    fn worn_out(&self, _: u32) {}
    fn ended(&self, body: Vec<u8>) {
        self.0.send(Said::Ended(Ended::read(&body))).unwrap();
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("{violation}")
    }
}

/// Runs `program` and answers each of its calls with `value`. How it ended, and the most of these messages that were
/// in memory at once. If not `in_place`, the program gets a copy each time.
pub fn answered(program: Program, value: &Model, in_place: bool) -> (Ended, usize) {
    let (mut messages, mut most) = (Vec::new(), 0);
    let (says, hears) = mpsc::channel();
    let run = isotape_core::start(program, Service(says)).unwrap();
    let ended = loop {
        match hears.recv().unwrap() {
            Said::Call(call) => {
                let input = if in_place {
                    let (input, message) = input_in_its_message(value);
                    messages.push(message);
                    input
                } else {
                    input(value)
                };
                messages.retain(|message| message.strong_count() > 0);
                most = most.max(messages.len());
                run.answer(call, Answer::Value(input));
            }
            Said::Ended(ended) => break ended,
        }
    };
    drop(run);
    // Until the isolate is gone.
    assert!(hears.recv().is_err());
    (ended, most)
}

/// For programs that call no host functions.
pub struct Quiet(mpsc::Sender<Vec<u8>>);

impl Outlet for Quiet {
    fn call(&self, _: u32, _: &mut Vec<u8>) {
        unreachable!("no host functions");
    }
    fn leaving(&self, _: Lost) {
        // Not on the thread of the test, which waits: a panic here would not end that.
        eprintln!("a program did not stop; such tests need a process of their own");
        std::process::abort();
    }
    fn worn_out(&self, _: u32) {
        eprintln!("programs left too much behind; such tests need a process of their own");
        std::process::abort();
    }
    fn ended(&self, body: Vec<u8>) {
        self.0.send(body).unwrap();
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("{violation}")
    }
}

/// A run in this process.
pub struct Running(mpsc::Receiver<Vec<u8>>, Run);

pub fn start(program: Program) -> Result<Running, Error> {
    let (ended, end) = mpsc::channel();
    let run = isotape_core::start(program, Quiet(ended))?;
    Ok(Running(end, run))
}

impl Running {
    /// The end of the run. Its isolate may still be there.
    pub fn end(&self) -> Ended {
        Ended::read(&self.body())
    }

    /// The same as the message it comes in.
    pub fn body(&self) -> Vec<u8> {
        self.0.recv().unwrap()
    }

    pub fn cancel(&self) {
        self.1.cancel();
    }

    /// Waits until the isolate is gone too: V8 must have nothing to do when the process ends.
    pub fn gone(self) {
        let Self(end, run) = self;
        drop(run);
        assert!(end.recv().is_err(), "a run ends once");
    }
}

pub fn try_run(program: Program) -> Result<Ended, Error> {
    let running = start(program)?;
    let ended = running.end();
    running.gone();
    Ok(ended)
}

/// Runs a setup in this process, as only a test may.
pub fn prepare(setup: Setup) -> Ended {
    let (ended, end) = mpsc::channel();
    isotape_core::prepare(setup, Quiet(ended)).unwrap();
    Ended::read(&end.recv().unwrap())
}

/// The state that `code` leaves, with [`small`] limits.
#[track_caller]
pub fn state(code: &str) -> Snapshot {
    state_of(Setup::new(code).limits(small()))
}

#[track_caller]
pub fn state_of(setup: Setup) -> Snapshot {
    match prepare(setup).outcome {
        // SAFETY: this process has just stored it.
        Outcome::Environment(state) => unsafe { Snapshot::from_state(Arc::new(state)) }.unwrap(),
        other => panic!("no state: {other:?}"),
    }
}

/// The default limits, but with room for as many programs at once as there are tests.
pub fn small() -> Limits {
    Limits {
        heap_bytes: 16 << 20,
        ..Limits::default()
    }
}

/// The module `code` with [`small`] limits.
pub fn program(code: &str) -> Program {
    Program::new(code).limits(small())
}

pub fn run(code: &str) -> Ended {
    try_run(program(code)).unwrap()
}
