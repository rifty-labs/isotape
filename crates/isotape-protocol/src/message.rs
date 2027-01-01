use crate::{
    EncodeError, EncodedValue, Frame, Source, Str, Violation, frames,
    value::write_value_for_service,
    wire::{ALIGNMENT, Reader, put_bytes, put_text, put_varint, varint_len},
};

/// Raised with every change of the format; both sides must have the same. A test in packages/isotape/test/protocol/messages.test.ts
/// fails if `vectors.json` changes without it.
pub const PROTOCOL_VERSION: u32 = 3;
const GREETING: &[u8; 8] = b"isotape\0";

/// The longest name, message, stack or code of a program's error, in UTF-16 units. The writer
/// cuts them.
const MAX_ERROR_TEXT: usize = 8192;

/// The most output of a preparation, both streams together. The rest is dropped, as with
/// [`Start::output_bytes`].
pub const PREPARE_OUTPUT_BYTES: u32 = 1 << 20;

/// How many bytes of answers a program has taken when the worker says so, at least. The service sends a run more
/// while twice as much is on its way or waits in the worker, so what was not said yet never holds up an answer.
pub const TAKEN_STEP: u32 = 2 << 20;

/// What a message is. The numbers are the wire's; docs/protocol.md has the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
#[allow(missing_docs, reason = "the names are those of the messages")]
pub enum Kind {
    Hello = 1,
    Start = 2,
    Answer = 3,
    Cancel = 4,
    Prepare = 5,
    Text = 6,
    Bytes = 7,
    Environment = 8,
    Release = 9,
    LoadAhead = 10,
    Unavailable = 17,
    Call = 18,
    Ended = 19,
    Leaving = 20,
    WornOut = 21,
    Taken = 22,
    Back = 23,
}

impl Kind {
    /// The kind of a frame from the service.
    pub fn to_worker(kind: u16) -> Result<Self, Violation> {
        Ok(match kind {
            1 => Self::Hello,
            2 => Self::Start,
            3 => Self::Answer,
            4 => Self::Cancel,
            5 => Self::Prepare,
            6 => Self::Text,
            7 => Self::Bytes,
            8 => Self::Environment,
            9 => Self::Release,
            10 => Self::LoadAhead,
            _ => return Err(Violation::UnknownKind),
        })
    }

    /// The frames of a message of this kind, as [`frames`] cuts them.
    pub fn frames(self, id: u32, body: &[u8]) -> impl Iterator<Item = Frame<'_>> {
        frames(self as u16, id, body)
    }
}

/// A message from the service.
#[derive(Debug)]
pub enum ToWorker<'a> {
    /// The service speaks the same version.
    Hello,
    /// Run a program. The id is the run's until [`Session::ended`](crate::Session::ended).
    Start(Start<'a>),
    /// What a host function gave back. The call's id is free again.
    Answer {
        /// The id [`write_call`] was given.
        call: u32,
        /// What to settle the call's promise with.
        answer: Answer<'a>,
    },
    /// Stop the run or the preparation and end it as cancelled, unless it ends by itself first.
    Cancel,
    /// Run setup code and store the state it leaves.
    Prepare(Prepare<'a>),
    /// Source text of a program or a module. The id names it from now on.
    Text(Str<'a>),
    /// Shared bytes have arrived whole. The id names them from now on.
    Bytes,
    /// A stored state has arrived whole. The id names it from now on.
    Environment,
    /// Forget the object. Runs that have it keep it.
    Release,
    /// Load this environment now, for a first run with these limits. Once, and before any run.
    LoadAhead(HeapLimits),
}

/// What the isolate of a run is made with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs, reason = "docs/api.md has the table")]
pub struct HeapLimits {
    pub heap_mib: u32,
    pub buffers_mib: u32,
}

/// Limits of any code that runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs, reason = "docs/api.md has the table")]
pub struct SetupLimits {
    pub heap_mib: u32,
    pub buffers_mib: u32,
    pub cpu_ms: u32,
    pub wall_ms: u32,
}

/// What a worker may keep ready for runs like this one before they come. The service decides it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum KeepReady {
    /// Nothing is made ahead.
    Nothing,
    /// An isolate, with the state of the run if that is not large, and as long as such runs come.
    #[default]
    Auto,
    /// The same with any state that leaves enough room for the programs, and for as long as the process and the state are there.
    Everything,
}

/// Everything a run needs.
#[derive(Debug)]
pub struct Start<'a> {
    /// The same number for all runs of one tenant, different for two tenants that have runs at a time.
    pub tenant: u32,
    /// The id of a stored state to start from.
    pub environment: Option<u32>,
    /// What may be made ahead for the next run like this one.
    pub keep_ready: KeepReady,
    /// Heap, buffers and time.
    pub limits: SetupLimits,
    /// Output kept, both streams together.
    pub output_bytes: u32,
    /// The largest size of a result, and of the arguments of all host calls in flight together: see
    /// [`write_value`](crate::write_value).
    pub value_bytes: u32,
    /// Host calls in flight at once.
    pub host_calls: u32,
    /// The id of the program's text.
    pub code: u32,
    /// Modules it may import: exact name, and the id of the text.
    pub modules: Vec<(Str<'a>, u32)>,
    /// Names of the host functions. A call refers to one by its place here.
    pub host: Vec<Str<'a>>,
    /// The program's first argument.
    pub input: EncodedValue<'a>,
}

/// Setup code to run.
#[derive(Debug)]
pub struct Prepare<'a> {
    /// Heap, buffers and time.
    pub limits: SetupLimits,
    /// The service's own code.
    pub trusted_code: Str<'a>,
    /// Modules it may import, by exact name, with their source.
    pub modules: Vec<(Str<'a>, Str<'a>)>,
}

/// The `code` of an error.
#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(missing_docs, reason = "the names say it")]
pub enum Code<T> {
    None,
    Text(T),
    Number(f64),
}

/// How a host call ended.
#[derive(Debug)]
pub enum Answer<'a> {
    /// The function returned this.
    Value(EncodedValue<'a>),
    /// It threw `ErrorForGuest`.
    Error {
        /// The error's message.
        message: Str<'a>,
        /// The error's code.
        code: Code<Str<'a>>,
    },
    /// It failed otherwise. The program learns no more than that.
    Failed,
}

pub(crate) fn read<'a>(kind: Kind, body: &'a [u8]) -> Result<ToWorker<'a>, Violation> {
    let mut reader = Reader::at(body, 0);
    let message = match kind {
        Kind::Hello => {
            // Only greeting and version have a fixed place, so that any two releases can tell
            // each other apart.
            if reader.take(8) != Ok(GREETING) {
                return Err(Violation::NoHello);
            }
            let version = reader.take(4).map_err(|_| Violation::NoHello)?;
            if version != PROTOCOL_VERSION.to_le_bytes() {
                return Err(Violation::WrongVersion);
            }
            ToWorker::Hello
        }
        Kind::Start => return read_start(reader),
        Kind::Answer => {
            let call = reader.varint()?;
            let answer = match reader.u8()? {
                0 => {
                    let answer = Answer::Value(EncodedValue::new(reader));
                    return Ok(ToWorker::Answer { call, answer });
                }
                1 => Answer::Error {
                    message: reader.string()?,
                    code: match reader.u8()? {
                        0 => Code::None,
                        1 => Code::Text(reader.string()?),
                        2 => Code::Number(reader.f64()?),
                        _ => return Err(Violation::BadField),
                    },
                },
                2 => Answer::Failed,
                _ => return Err(Violation::BadField),
            };
            ToWorker::Answer { call, answer }
        }
        Kind::Cancel => ToWorker::Cancel,
        Kind::Prepare => ToWorker::Prepare(Prepare {
            limits: read_limits(&mut reader)?,
            trusted_code: reader.string()?,
            modules: reader.list(2, |reader| Ok((reader.string()?, reader.string()?)))?,
        }),
        Kind::Text => ToWorker::Text(reader.string()?),
        Kind::Bytes => return Ok(ToWorker::Bytes),
        Kind::Environment => return Ok(ToWorker::Environment),
        Kind::Release => ToWorker::Release,
        Kind::LoadAhead => ToWorker::LoadAhead(HeapLimits {
            heap_mib: reader.varint()?,
            buffers_mib: reader.varint()?,
        }),
        Kind::Unavailable
        | Kind::Call
        | Kind::Ended
        | Kind::Leaving
        | Kind::WornOut
        | Kind::Taken
        | Kind::Back => {
            return Err(Violation::UnknownKind);
        }
    };
    reader.end()?;
    Ok(message)
}

fn read_start(mut reader: Reader<'_>) -> Result<ToWorker<'_>, Violation> {
    Ok(ToWorker::Start(Start {
        tenant: reader.varint()?,
        environment: Some(reader.varint()?).filter(|&id| id != 0),
        keep_ready: match reader.u8()? {
            0 => KeepReady::Nothing,
            1 => KeepReady::Auto,
            2 => KeepReady::Everything,
            _ => return Err(Violation::BadField),
        },
        limits: read_limits(&mut reader)?,
        output_bytes: reader.varint()?,
        value_bytes: reader.varint()?,
        host_calls: reader.varint()?,
        code: reader.varint()?,
        modules: reader.list(2, |reader| Ok((reader.string()?, reader.varint()?)))?,
        host: reader.list(1, Reader::string)?,
        input: {
            reader.align(ALIGNMENT)?;
            EncodedValue::new(reader)
        },
    }))
}

fn read_limits(reader: &mut Reader<'_>) -> Result<SetupLimits, Violation> {
    Ok(SetupLimits {
        heap_mib: reader.varint()?,
        buffers_mib: reader.varint()?,
        cpu_ms: reader.varint()?,
        wall_ms: reader.varint()?,
    })
}

/// The first message, before any program runs. From a worker it says that programs can run in it, and one where they
/// cannot sends [`write_unavailable`] instead. Kind [`Kind::Hello`], id 0.
pub fn write_hello() -> Vec<u8> {
    [GREETING.as_slice(), &PROTOCOL_VERSION.to_le_bytes()].concat()
}

/// Why the worker cannot run programs at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    /// The operating system refused the sandbox.
    Sandbox,
    /// Anything else.
    Other,
}

/// The only message of a worker that cannot run programs, instead of its greeting. `message` names the missing
/// feature or has the system's reason. Kind [`Kind::Unavailable`], id 0.
pub fn write_unavailable(what: Unavailable, message: &str) -> Vec<u8> {
    let mut body = vec![what as u8];
    put_text(&mut body, message, MAX_ERROR_TEXT);
    body
}

/// Programs that are gone have left too much in this process, and those of `tenant`, as [`Start::tenant`] has it, the most.
/// Kind [`Kind::WornOut`], id 0. See [`wear_out`](crate::Session::wear_out).
pub fn write_worn_out(tenant: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(varint_len(tenant as usize));
    put_varint(&mut body, tenant);
    body
}

/// A program calls a host function. Kind [`Kind::Call`], the id is the run's. Replaces what is in
/// `body`.
///
/// `call` is any number no other waiting call of this run has; `function` is the place of the name
/// in [`Start::host`]. The number returned is the size of the value. The sizes of all calls
/// without an answer together have to stay within [`Start::value_bytes`].
pub fn write_call<S: Source>(
    body: &mut Vec<u8>,
    call: u32,
    function: u32,
    source: &mut S,
    value: &S::Value,
    most: u32,
) -> Result<u32, EncodeError> {
    body.clear();
    put_varint(body, call);
    put_varint(body, function);
    write_value_for_service(body, source, value, most)
}

/// The program was given answers whose messages have `bytes` bytes together, since this was said last. At least
/// [`TAKEN_STEP`]. Kind [`Kind::Taken`], the id is the run's. Replaces what is in `body`.
pub fn write_taken(body: &mut Vec<u8>, bytes: u32) {
    debug_assert!(bytes >= TAKEN_STEP);
    body.clear();
    put_varint(body, bytes);
}

/// Why a run was stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
#[allow(missing_docs, reason = "docs/api.md has the table")]
pub enum Limit {
    Memory = 0,
    Cpu = 1,
    Wall = 2,
    Value = 3,
    ProcessMemory = 4,
    ProcessMemoryOfAll = 5,
}

/// Plain text taken from what a program threw. Longer text is cut.
#[derive(Debug, Clone, Copy)]
#[allow(missing_docs, reason = "docs/api.md has them")]
pub struct ErrorText<'a> {
    pub name: &'a str,
    pub message: &'a str,
    pub stack: &'a str,
    pub code: Code<&'a str>,
}

/// How a run or a preparation ended, other than with a value.
#[derive(Debug, Clone, Copy)]
pub enum Outcome<'a> {
    /// The program, or the setup, failed by itself.
    Error(ErrorText<'a>),
    /// It reached a limit.
    Limit(Limit),
    /// A run or a preparation that was cancelled. Only after [`ToWorker::Cancel`].
    Cancelled,
    /// Nothing of the program ran: the input does not fit into its memory limits.
    InputTooLarge,
    /// Nothing of the program ran: the environment needs larger limits.
    LimitsTooSmall {
        /// The least `heapMiB` that works.
        heap_mib: u32,
        /// The least `buffersMiB` that works.
        buffers_mib: u32,
    },
    /// A preparation succeeded. The state is opaque to the service, and at most as large as the
    /// setup's heap and buffer limits together.
    Environment(&'a [u8]),
    /// The setup left something that cannot be stored. The text says what.
    CannotBeKept(&'a str),
    /// Nothing of the run or the preparation has begun, and nothing will: this process
    /// has said that it is [leaving](crate::Session::leave), or V8 has no room for the types of one more program
    /// here, see [`wear_out`](crate::Session::wear_out). The service gives it to another process.
    NotBegun,
    /// Nothing of the run has begun, and nothing will: programs that go on in this process have the heap it needs,
    /// or have left it in pieces that are too small. Or one that ended after the run came has it, and its memory was not
    /// free within a quarter of a second. Programs may have more than their limits, which the service cannot know. It gives the run to another
    /// process, never to this one again, and asks here last with others while a run goes on that was here then. Never if no other run was there.
    NoRoom,
}

/// Time a program waited and took, in milliseconds.
#[derive(Debug, Clone, Copy)]
#[allow(missing_docs, reason = "docs/api.md has them")]
pub struct Usage {
    /// In this process, until its code began to run or was given up. What was before that only the service knows.
    pub waited_ms: f64,
    pub wall_ms: f64,
    pub cpu_ms: f64,
}

/// The last message about a run or a preparation, being written. Kind [`Kind::Ended`], the id is
/// the run's. Replaces what is in the buffer it is given.
///
/// The value comes first and the output after it, because a value that cannot cross turns into
/// another outcome.
#[derive(Debug)]
pub struct Ended<'a> {
    body: &'a mut Vec<u8>,
    stays: bool,
    makes_forms: bool,
    clears_up: bool,
    calls_not_sent: u32,
}

impl<'a> Ended<'a> {
    /// The program finished with `value`.
    pub fn ok<S: Source>(
        body: &'a mut Vec<u8>,
        source: &mut S,
        value: &S::Value,
        most: u32,
    ) -> Result<Self, EncodeError> {
        body.clear();
        body.push(0);
        write_value_for_service(body, source, value, most)?;
        Ok(Self {
            body,
            stays: false,
            makes_forms: false,
            clears_up: false,
            calls_not_sent: 0,
        })
    }

    /// It ended in another way.
    pub fn other(body: &'a mut Vec<u8>, outcome: Outcome<'_>) -> Self {
        body.clear();
        match outcome {
            Outcome::Error(error) => {
                body.push(1);
                for text in [error.name, error.message, error.stack] {
                    put_text(body, text, MAX_ERROR_TEXT);
                }
                match error.code {
                    Code::None => body.push(0),
                    Code::Text(code) => {
                        body.push(1);
                        put_text(body, code, MAX_ERROR_TEXT);
                    }
                    Code::Number(code) => {
                        body.push(2);
                        body.extend(code.to_le_bytes());
                    }
                }
            }
            Outcome::Limit(limit) => body.extend([2, limit as u8]),
            Outcome::Cancelled => body.push(3),
            Outcome::InputTooLarge => body.push(4),
            Outcome::LimitsTooSmall {
                heap_mib,
                buffers_mib,
            } => {
                body.push(5);
                put_varint(body, heap_mib);
                put_varint(body, buffers_mib);
            }
            Outcome::Environment(state) => {
                body.push(6);
                put_bytes(body, state);
            }
            Outcome::CannotBeKept(message) => {
                body.push(7);
                put_text(body, message, MAX_ERROR_TEXT);
            }
            Outcome::NotBegun => body.push(8),
            Outcome::NoRoom => body.push(9),
        }
        Self {
            body,
            stays: false,
            makes_forms: false,
            clears_up: false,
            calls_not_sent: 0,
        }
    }

    /// The program did not stop, and its thread goes on. If it comes back, [`Kind::Back`] says so, with the id of the
    /// run and an empty body. Until then the service gives that id to no other run.
    #[must_use]
    pub fn staying(self) -> Self {
        Self {
            stays: true,
            ..self
        }
    }

    /// The program finished with a value, and its thread goes on for a while: it makes the compiled forms that the next runs
    /// start from. [`Kind::Back`] comes when it is done, as after [`staying`](Self::staying).
    #[must_use]
    pub fn making_forms(self) -> Self {
        Self {
            makes_forms: true,
            ..self
        }
    }

    /// The program has ended and held much, and its thread goes on until that is given back. [`Kind::Back`] comes then, as after
    /// [`staying`](Self::staying). Of a run that has begun, and never together with that.
    #[must_use]
    pub fn clearing_up(self) -> Self {
        Self {
            clears_up: true,
            ..self
        }
    }

    /// Host calls of the program that were never sent, because they still waited for room when it ended. Without
    /// this: none. If the program is [`staying`](Self::staying), nobody can count them, and the message says no number.
    #[must_use]
    pub fn calls_not_sent(self, calls: u32) -> Self {
        Self {
            calls_not_sent: calls,
            ..self
        }
    }

    /// Adds what the program printed, at most [`Start::output_bytes`] or
    /// [`PREPARE_OUTPUT_BYTES`] together, and its times. The message is complete then.
    pub fn finish(self, stdout: &[u8], stderr: &[u8], truncated: bool, usage: Usage) {
        let body = self.body;
        // Exactly: doubling a large body could be more than a worker can get at once.
        let printed = [stdout, stderr].map(|it| varint_len(it.len()) + it.len());
        // Most programs leave none, and their message is no byte longer for it.
        let calls = Some(self.calls_not_sent).filter(|&calls| calls > 0 && !self.stays);
        let more = calls.map_or(0, |calls| varint_len(calls as usize));
        body.reserve_exact(printed.iter().sum::<usize>() + 1 + 3 * size_of::<f64>() + more);
        put_bytes(body, stdout);
        put_bytes(body, stderr);
        body.push(
            u8::from(truncated)
                | u8::from(self.stays) << 1
                | u8::from(calls.is_some()) << 2
                | u8::from(self.makes_forms) << 3
                | u8::from(self.clears_up) << 4,
        );
        for ms in [usage.waited_ms, usage.wall_ms, usage.cpu_ms] {
            body.extend(ms.max(0.0).to_le_bytes());
        }
        if let Some(calls) = calls {
            put_varint(body, calls);
        }
    }
}
