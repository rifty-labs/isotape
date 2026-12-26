//! The functions of the service that a program may call. Each call is a message with an id; its
//! promise waits here until the answer with that id comes.
//!
//! No call waits for the service inside V8. What a program may have in flight is bounded; further
//! calls wait on the program's own heap, already as messages, so that they count toward its limit
//! and hold what the argument was at the time of the call.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;

use isotape_protocol::{Code, DecodeError, EncodeError, MAX_PAYLOAD, Violation, write_call};

use crate::codec::{self, NoRoom, Walking};
use crate::control::{Control, Stop};
use crate::malloc;
use crate::outcome::{GuestError, Limit};
use crate::program::{Answer, Answered, Program};
use crate::run::{End, Running, unmappable};
use crate::text::Text;

/// Lives in a slot of the isolate.
pub(crate) struct Calls {
    running: Arc<Running>,
    names: Vec<Text>,
    most: usize,
    /// For the arguments of all calls in flight together.
    most_bytes: u32,
    state: RefCell<State>,
}

#[derive(Default)]
struct State {
    last_id: u32,
    in_flight: HashMap<u32, InFlight>,
    bytes: u32,
    waiting: Option<Waiting>,
    /// Calls that had to wait and were not sent yet.
    not_sent: u32,
    /// Answers that came, but the program was not given yet.
    arrived: VecDeque<Answered>,
    /// Messages are written here. Most go to the pipe at once, and the next one uses it again.
    body: Vec<u8>,
}

struct InFlight {
    promise: v8::Global<v8::PromiseResolver>,
    function: u32,
    size: u32,
}

/// A list on the program's heap that it cannot reach. An entry is an array: see [`entry`].
struct Waiting {
    first: v8::Global<v8::Array>,
    last: v8::Global<v8::Array>,
}

/// Places in an entry.
mod entry {
    pub(super) const NEXT: u32 = 0;
    pub(super) const PROMISE: u32 = 1;
    pub(super) const ID: u32 = 2;
    pub(super) const FUNCTION: u32 = 3;
    pub(super) const SIZE: u32 = 4;
    /// The message, in strings of one byte a character.
    pub(super) const MESSAGE: u32 = 5;
}

/// The most room that stays for the next message. The outlet leaves none that is longer than one frame, and room that grew by
/// doubling is less than twice that.
const MOST_KEPT: usize = 2 * MAX_PAYLOAD;

/// V8 has a longest string, and a message may be longer.
const PIECE: usize = 64 * 1024 * 1024;

type Scope<'s, 'i, 'a> = &'a mut v8::PinScope<'s, 'i>;

/// Makes the object `host`, with exactly the names the service gave.
pub(crate) fn install<'s>(
    scope: Scope<'s, '_, '_>,
    program: &Program,
    running: &Arc<Running>,
) -> Option<v8::Local<'s, v8::Object>> {
    let mut names: Vec<v8::Local<v8::Name>> = Vec::with_capacity(program.host.len());
    let mut functions: Vec<v8::Local<v8::Value>> = Vec::with_capacity(program.host.len());
    for (index, name) in program.host.iter().enumerate() {
        let name = codec::string(scope, name.as_str(), v8::NewStringType::Internalized)?;
        let index = v8::Integer::new_from_unsigned(scope, index as u32);
        let function = v8::Function::builder(call)
            .data(index.into())
            .length(1)
            .constructor_behavior(v8::ConstructorBehavior::Throw)
            .build(scope)?;
        function.set_name(name);
        names.push(name.into());
        functions.push(function.into());
    }
    let null = v8::null(scope).into();
    let host = v8::Object::with_prototype_and_properties(scope, null, &names, &functions);
    host.set_integrity_level(scope, v8::IntegrityLevel::Frozen)?;
    scope.set_slot(Rc::new(Calls {
        running: running.clone(),
        names: program.host.clone(),
        most: program.limits.host_calls,
        most_bytes: program.limits.value_bytes,
        state: RefCell::default(),
    }));
    Some(host)
}

fn calls(scope: &v8::PinScope<'_, '_>) -> Option<Rc<Calls>> {
    scope.get_slot::<Rc<Calls>>().cloned()
}

/// Whether an answer is still to come, or came and was not given to the program yet.
pub(crate) fn expects_answers(scope: &v8::PinScope<'_, '_>) -> bool {
    calls(scope).is_some_and(|calls| {
        let state = calls.state.borrow();
        !state.in_flight.is_empty()
    })
}

/// How many calls wait for room. When the program has ended, they are never sent.
pub(crate) fn not_sent(scope: &v8::PinScope<'_, '_>) -> u32 {
    calls(scope).map_or(0, |calls| calls.state.borrow().not_sent)
}

/// Every host function: the data says which one.
fn call(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    if Walking::is_getter(scope) {
        return;
    }
    let Some(calls) = calls(scope) else { return };
    let Some(promise) = v8::PromiseResolver::new(scope) else {
        return;
    };
    result.set(promise.get_promise(scope).into());
    let function = args.data().cast::<v8::Uint32>().value();
    if let Err(error) = calls.start(scope, promise, function, &args)
        && let Some(error) = error.to_exception(scope)
    {
        promise.reject(scope, error);
    }
}

impl Calls {
    fn start(
        &self,
        scope: Scope<'_, '_, '_>,
        promise: v8::Local<v8::PromiseResolver>,
        function: u32,
        args: &v8::FunctionCallbackArguments,
    ) -> Result<(), GuestError> {
        if args.length() > 1 {
            return Err(GuestError::with_code(
                "TypeError",
                "A host function takes one value. Put several things into one object.".into(),
                "VALUE_CANNOT_CROSS",
            ));
        }
        let control = &self.running.control;
        let (id, mut body) = {
            let mut state = self.state.borrow_mut();
            // After 2^32 calls ids come again; one that is still waiting for its answer is skipped.
            loop {
                state.last_id = state.last_id.wrapping_add(1);
                if !state.in_flight.contains_key(&state.last_id) {
                    break;
                }
            }
            (state.last_id, std::mem::take(&mut state.body))
        };
        let argument = args.get(0);
        let written = codec::walk(scope, control, |values| {
            let argument = values.own(argument);
            write_call(&mut body, id, function, values, &argument, self.most_bytes)
        });
        let size = match written {
            Ok(size) => size,
            Err(error) => {
                self.keep(body);
                return Err(match error {
                    EncodeError::Refused(refusal) => GuestError::with_code(
                        "TypeError",
                        refusal.to_string(),
                        "VALUE_CANNOT_CROSS",
                    ),
                    EncodeError::TooLarge => GuestError::with_code(
                        "RangeError",
                        format!(
                            "The argument is larger than the {} bytes a value may take.",
                            self.most_bytes
                        ),
                        "VALUE_TOO_LARGE",
                    ),
                });
            }
        };
        if self.state.borrow().waiting.is_none() && self.has_room(size) {
            let promise = v8::Global::new(scope, promise);
            self.send(id, promise, function, size, body);
        } else {
            self.wait(scope, promise, id, function, size, &body);
            self.keep(body);
        }
        Ok(())
    }

    /// For the next message. No limit of the program counts the room of a large one, so that goes at once.
    fn keep(&self, body: Vec<u8>) {
        if body.capacity() <= MOST_KEPT {
            self.state.borrow_mut().body = body;
        }
    }

    fn has_room(&self, size: u32) -> bool {
        let state = self.state.borrow();
        state.in_flight.len() < self.most && size <= self.most_bytes - state.bytes
    }

    fn send(
        &self,
        id: u32,
        promise: v8::Global<v8::PromiseResolver>,
        function: u32,
        size: u32,
        mut body: Vec<u8>,
    ) {
        {
            let mut state = self.state.borrow_mut();
            state.bytes += size;
            let call = InFlight {
                promise,
                function,
                size,
            };
            state.in_flight.insert(id, call);
        }
        // The service may be sent this under a lock that all runs share.
        malloc::uncounted(|| self.running.outlet.call(id, &mut body));
        self.keep(body);
    }

    /// If V8 has no room for this, the run is being stopped, and nobody asks for the call again.
    fn wait(
        &self,
        scope: Scope<'_, '_, '_>,
        promise: v8::Local<v8::PromiseResolver>,
        id: u32,
        function: u32,
        size: u32,
        body: &[u8],
    ) {
        self.state.borrow_mut().not_sent += 1;
        v8::scope!(let scope, scope);
        let undefined = v8::undefined(scope).into();
        let number = |number| v8::Integer::new_from_unsigned(scope, number).into();
        let mut parts: Vec<v8::Local<v8::Value>> = vec![
            undefined,
            promise.into(),
            number(id),
            number(function),
            number(size),
        ];
        for piece in body.chunks(PIECE) {
            if self.running.control.is_stopped() {
                return;
            }
            let kind = v8::NewStringType::Normal;
            match v8::String::new_from_one_byte(scope, piece, kind) {
                Some(piece) => parts.push(piece.into()),
                None => return,
            }
        }
        let new = v8::Array::new_with_elements(scope, &parts);
        let kept = v8::Global::new(scope, new);
        let mut state = self.state.borrow_mut();
        match &mut state.waiting {
            None => {
                state.waiting = Some(Waiting {
                    first: kept.clone(),
                    last: kept,
                });
            }
            Some(waiting) => {
                // It has an element there already, so no setter of the program is asked.
                v8::Local::new(scope, &waiting.last).set_index(scope, entry::NEXT, new.into());
                waiting.last = kept;
            }
        }
    }

    /// Sends calls that waited, oldest first, as long as there is room.
    fn send_waiting(&self, scope: Scope<'_, '_, '_>) {
        loop {
            v8::scope!(let scope, scope);
            let first = match &self.state.borrow().waiting {
                None => return,
                Some(waiting) => v8::Local::new(scope, &waiting.first),
            };
            let get = |place| {
                first
                    .get_index(scope, place)
                    .expect("an entry has all its elements")
            };
            let number = |place| get(place).cast::<v8::Uint32>().value();
            let size = number(entry::SIZE);
            if !self.has_room(size) {
                return;
            }
            let pieces = entry::MESSAGE..first.length();
            let pieces: Vec<_> = pieces.map(|at| get(at).cast::<v8::String>()).collect();
            let mut body = std::mem::take(&mut self.state.borrow_mut().body);
            body.clear();
            let length = pieces.iter().map(|piece| piece.length()).sum();
            malloc::uncounted(|| body.reserve_exact(length));
            for piece in pieces {
                let start = body.len();
                body.resize(start + piece.length(), 0);
                let flags = v8::WriteFlags::empty();
                piece.write_one_byte_v2(scope, 0, &mut body[start..], flags);
            }
            match get(entry::NEXT).try_cast::<v8::Array>() {
                Err(_) => self.state.borrow_mut().waiting = None,
                Ok(next) => {
                    let next = v8::Global::new(scope, next);
                    if let Some(waiting) = &mut self.state.borrow_mut().waiting {
                        waiting.first = next;
                    }
                }
            }
            // SAFETY: `wait` put a resolver there, and the program cannot reach the entry.
            let promise =
                unsafe { v8::Local::<v8::PromiseResolver>::cast_unchecked(get(entry::PROMISE)) };
            let promise = v8::Global::new(scope, promise);
            let (id, function) = (number(entry::ID), number(entry::FUNCTION));
            self.state.borrow_mut().not_sent -= 1;
            self.send(id, promise, function, size, body);
        }
    }
}

/// Keeps answers for [`give_next`].
pub(crate) fn arrive(scope: &v8::PinScope<'_, '_>, answers: VecDeque<Answered>) {
    if let Some(calls) = calls(scope) {
        calls.state.borrow_mut().arrived.extend(answers);
    }
}

/// Settles the promise of the call whose answer came first. False if there is no answer.
pub(crate) fn give_next(scope: &mut v8::PinScope<'_, '_>) -> Result<bool, End> {
    let Some(calls) = calls(scope) else {
        return Ok(false);
    };
    let (call, answer, bytes) = {
        let mut state = calls.state.borrow_mut();
        let Some(next) = state.arrived.pop_front() else {
            return Ok(false);
        };
        let call = state
            .in_flight
            .remove(&next.call)
            .expect("only calls in flight are answered, and once");
        state.bytes -= call.size;
        (call, next.answer, next.bytes)
    };
    v8::scope!(let scope, scope);
    // Settling a promise can run code of the program: a getter `then` on `Object.prototype`. No
    // borrow of ours is open here. What it throws, V8 puts into the promise.
    v8::tc_scope!(let scope, scope);
    let promise = v8::Local::new(scope, &call.promise);
    let value = calls.value_of(scope, &call, answer)?;
    // Its message is gone, and what the program has now counts toward its limits.
    malloc::uncounted(|| calls.running.outlet.taken(bytes));
    match value {
        Ok(value) => promise.resolve(scope, value),
        Err(Some(error)) => promise.reject(scope, error),
        Err(None) => None,
    };
    if calls.running.control.is_stopped() {
        return Err(End::Stopped);
    }
    calls.send_waiting(scope);
    Ok(true)
}

impl Calls {
    /// What to resolve the promise with, or to reject it with. `Err(None)` if V8 has no room for the
    /// error: the run is being stopped.
    #[allow(clippy::type_complexity, reason = "it is what the text says")]
    fn value_of<'s>(
        &self,
        scope: Scope<'s, '_, '_>,
        call: &InFlight,
        answer: Answer,
    ) -> Result<Result<v8::Local<'s, v8::Value>, Option<v8::Local<'s, v8::Value>>>, End> {
        let control: &Control = &self.running.control;
        let ours =
            |scope: &v8::PinScope<'s, '_>, error: GuestError| Ok(Err(error.to_exception(scope)));
        match answer {
            Answer::Value(input) => match input.read(scope, control) {
                Ok(value) => Ok(Ok(value)),
                Err(DecodeError::Violation(violation)) => self.running.outlet.broken(violation),
                Err(DecodeError::Sink(NoRoom::UnknownBytes)) => {
                    self.running.outlet.broken(Violation::UnknownObject)
                }
                Err(DecodeError::Sink(NoRoom::Heap)) => {
                    control.stop(Stop::Limit(Limit::Memory));
                    Err(End::Stopped)
                }
                Err(DecodeError::Sink(NoRoom::Buffers)) => ours(
                    scope,
                    GuestError::with_code(
                        "RangeError",
                        format!(
                            "The bytes in the answer of the host function \"{}\" do not fit into the \
                         limit for ArrayBuffers.",
                            self.names[call.function as usize]
                        ),
                        "VALUE_TOO_LARGE",
                    ),
                ),
                // All have to go. Before the program could take the refusal for an error of the host.
                Err(DecodeError::Sink(NoRoom::Unmappable(_))) if control.memory.is_over() => {
                    control.stop(Stop::Limit(Limit::Memory));
                    Err(End::Stopped)
                }
                Err(DecodeError::Sink(NoRoom::Unmappable(error))) => {
                    let name = &self.names[call.function as usize];
                    let place = format!("the answer of the host function \"{name}\"");
                    ours(
                        scope,
                        GuestError::with_code(
                            "Error",
                            unmappable(&place, &error),
                            "HOST_FUNCTION_FAILED",
                        ),
                    )
                }
            },
            Answer::Error { message, code } => {
                let error = codec::string(scope, message.as_str(), v8::NewStringType::Normal)
                    .map(|message| v8::Exception::error(scope, message));
                let code = match code {
                    Code::None => return Ok(Err(error)),
                    Code::Number(number) => Some(v8::Number::new(scope, number).into()),
                    Code::Text(text) => {
                        codec::string(scope, text.as_str(), v8::NewStringType::Normal)
                            .map(Into::into)
                    }
                };
                Ok(Err(error.zip(code).and_then(|(error, code)| {
                    crate::outcome::set_code(scope, error, code)
                })))
            }
            Answer::Failed => ours(
                scope,
                GuestError::with_code(
                    "Error",
                    format!(
                        "The host function \"{}\" failed",
                        self.names[call.function as usize]
                    ),
                    "HOST_FUNCTION_FAILED",
                ),
            ),
        }
    }
}
