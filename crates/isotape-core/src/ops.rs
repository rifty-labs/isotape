//! The native operations a program finds on the global object `isotape`.
//!
//! None of them calls back into JavaScript: arguments are checked by type and never
//! converted, so no guest code runs while the state of the run is borrowed.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use v8::MapFnTo;

use crate::codec::Walking;
use crate::malloc;
use crate::outcome::Output;
use crate::run::RunState;
use crate::sys;

type Scope<'s, 'i, 'a> = &'a mut v8::PinScope<'s, 'i>;

/// What a program wrote so far, shared with whoever reports for a program that is lost.
#[derive(Clone)]
pub(crate) struct SharedOutput(Arc<Mutex<Writer>>);

struct Writer {
    room: usize,
    output: Output,
}

impl SharedOutput {
    pub(crate) fn new(limit: usize) -> Self {
        Self(Arc::new(Mutex::new(Writer {
            room: limit,
            output: Output::default(),
        })))
    }

    pub(crate) fn take(&self) -> Output {
        let mut writer = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut writer.output)
    }

    /// How many bytes [`append`](Self::append) still keeps.
    fn room(&self) -> usize {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).room
    }

    /// Keeps `bytes` as far as there is room. `all` is false if something behind them was left
    /// out already. Once something is dropped, so is everything after it: what is kept is the
    /// beginning of what the program wrote.
    ///
    /// Takes bytes and nothing of V8: a call into V8 can run out of memory, and then the
    /// thread stops for ever and keeps our lock. Whoever reports for it takes the output too.
    fn append(&self, stream: Stream, bytes: &[u8], all: bool) {
        let mut writer = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Writer { room, output } = &mut *writer;
        let target = match stream {
            Stream::Out => &mut output.stdout,
            Stream::Err => &mut output.stderr,
        };
        let taken = &bytes[..bytes.len().min(*room)];
        // It has a limit of its own.
        malloc::uncounted(|| target.extend_from_slice(taken));
        *room -= taken.len();
        if !all || taken.len() < bytes.len() {
            output.truncated = true;
            *room = 0;
        }
    }
}

#[derive(Clone, Copy)]
enum Stream {
    Out,
    Err,
}

/// Puts `isotape` on the global object, and takes V8's empty `console` away. A program or a snapshot's source may take it and
/// delete it from there.
pub(crate) fn install(scope: Scope<'_, '_, '_>) -> Option<()> {
    let object = v8::Object::new(scope);
    for (name, function) in operations() {
        let key = v8::String::new(scope, name)?;
        let function = v8::Function::builder_raw(*function)
            .constructor_behavior(v8::ConstructorBehavior::Throw)
            .build(scope)?;
        function.set_name(key);
        object.create_data_property(scope, key.into(), function.into())?;
    }
    let global = scope.get_current_context().global(scope);
    // V8 brings one that takes everything and does nothing. Until there is a real one, a program
    // that uses it has to hear about it.
    let console = v8::String::new(scope, "console")?;
    global.delete(scope, console.into())?;
    let key = v8::String::new(scope, "isotape")?;
    global.define_own_property(
        scope,
        key.into(),
        object.into(),
        v8::PropertyAttribute::DONT_ENUM,
    )?;
    Some(())
}

/// An operation can be put on an object as a getter. When its value is read out of the isolate no
/// code may run, and V8 stops only JavaScript, so each looks for itself.
macro_rules! operation {
    ($body:ident) => {{
        fn operation(
            scope: &mut v8::PinScope<'_, '_>,
            args: v8::FunctionCallbackArguments,
            result: v8::ReturnValue,
        ) {
            if !Walking::is_getter(scope) {
                $body(scope, args, result);
            }
        }
        operation.map_fn_to()
    }};
}

fn operations() -> &'static [(&'static str, v8::FunctionCallback)] {
    static OPERATIONS: OnceLock<[(&str, v8::FunctionCallback); 7]> = OnceLock::new();
    OPERATIONS.get_or_init(|| {
        [
            ("write", operation!(write)),
            ("now", operation!(now)),
            ("timeOrigin", operation!(time_origin)),
            ("fillRandom", operation!(fill_random)),
            ("startTimer", operation!(start_timer)),
            ("clearTimer", operation!(clear_timer)),
            ("sharedBytes", operation!(shared_bytes)),
        ]
    })
}

/// Every native address a snapshot may hold. The same list, in the same order, goes to the
/// isolate that writes a snapshot and to the one that starts from it; it is built from
/// [`operations`], so an operation cannot be missing.
pub(crate) fn external_references() -> Cow<'static, [v8::ExternalReference]> {
    struct References(Box<[v8::ExternalReference]>);
    // SAFETY: the list holds addresses of functions in this program. They are valid on every
    // thread and never written to.
    unsafe impl Send for References {}
    // SAFETY: as above.
    unsafe impl Sync for References {}

    static REFERENCES: OnceLock<References> = OnceLock::new();
    let references = REFERENCES.get_or_init(|| {
        let end = v8::ExternalReference {
            pointer: std::ptr::null_mut(),
        };
        let functions = operations()
            .iter()
            .map(|(_, function)| v8::ExternalReference {
                function: *function,
            });
        References(functions.chain([end]).collect())
    });
    Cow::Borrowed(&references.0)
}

/// The state of the run, or an exception for the program if a snapshot is being built: what
/// an operation did then would end up in every program started from it.
fn with_state<R>(
    scope: Scope<'_, '_, '_>,
    operation: &str,
    body: impl FnOnce(&mut RunState) -> R,
) -> Option<R> {
    if let Some(state) = scope.get_slot::<RefCell<RunState>>() {
        return Some(body(&mut state.borrow_mut()));
    }
    let message = format!(
        "isotape.{operation} works only in a running program, not while a snapshot is built"
    );
    throw(scope, v8::Exception::error, &message);
    None
}

fn throw(
    scope: Scope<'_, '_, '_>,
    kind: for<'s> fn(&v8::PinScope<'s, '_>, v8::Local<v8::String>) -> v8::Local<'s, v8::Value>,
    message: &str,
) {
    // No string means that V8 already has something worse to throw.
    if let Some(message) = v8::String::new(scope, message) {
        let error = kind(scope, message);
        scope.throw_exception(error);
    }
}

/// `write(1 or 2, string or Uint8Array)`
fn write(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _: v8::ReturnValue,
) {
    let stream = match args.get(0).try_cast::<v8::Int32>().map(|fd| fd.value()) {
        Ok(1) => Stream::Out,
        Ok(2) => Stream::Err,
        _ => {
            let message = "isotape.write: the first argument must be 1 (stdout) or 2 (stderr)";
            return throw(scope, v8::Exception::type_error, message);
        }
    };
    let Some(output) = with_state(scope, "write", |state| state.output()) else {
        return;
    };
    let data = args.get(1);
    if let Ok(text) = data.try_cast::<v8::String>() {
        let room = output.room();
        if room == 0 {
            // V8 would copy a string put together from parts just to write nothing.
            return output.append(stream, &[], text.length() == 0);
        }
        // A UTF-16 unit is at most 3 bytes of UTF-8. Output has a limit of its own, which bounds this.
        let most = room.min(text.length().saturating_mul(3));
        let mut buffer = malloc::uncounted(|| vec![0; most]);
        let mut taken = 0;
        let flags = v8::WriteFlags::kReplaceInvalidUtf8;
        let written = text.write_utf8_v2(scope, &mut buffer, flags, Some(&mut taken));
        output.append(stream, &buffer[..written], taken == text.length());
    } else if let Ok(view) = data.try_cast::<v8::Uint8Array>() {
        let mut small = [0; v8::TYPED_ARRAY_MAX_SIZE_IN_HEAP];
        output.append(stream, view.get_contents(&mut small), true);
    } else {
        let message = "isotape.write: the second argument must be a string or a Uint8Array";
        throw(scope, v8::Exception::type_error, message);
    }
}

/// `now()`: milliseconds since the run started, never going back.
fn now(
    scope: &mut v8::PinScope<'_, '_>,
    _: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    if let Some(elapsed) = with_state(scope, "now", |state| state.started.elapsed()) {
        result.set_double(elapsed.as_secs_f64() * 1000.0);
    }
}

/// `timeOrigin()`: when the run started, in milliseconds since 1970.
fn time_origin(
    scope: &mut v8::PinScope<'_, '_>,
    _: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    if let Some(origin) = with_state(scope, "timeOrigin", |state| state.time_origin) {
        result.set_double(origin.as_secs_f64() * 1000.0);
    }
}

/// `fillRandom(Uint8Array)`
fn fill_random(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _: v8::ReturnValue,
) {
    let Some(running) = with_state(scope, "fillRandom", |state| state.running.clone()) else {
        return;
    };
    let Ok(view) = args.get(0).try_cast::<v8::Uint8Array>() else {
        let message = "isotape.fillRandom: the argument must be a Uint8Array";
        return throw(scope, v8::Exception::type_error, message);
    };
    let len = view.byte_length();
    if len == 0 {
        return;
    }
    // SAFETY: `data` moves a small array off V8's heap, so the bytes stay where they are.
    // `len` bytes from there belong to the array, and no JavaScript runs until we return.
    let bytes = unsafe { std::slice::from_raw_parts_mut(view.data().cast::<u8>(), len) };
    // V8 cannot stop the program in here, and in a loop around this call it looks for the stop
    // only after many turns. So we look, often enough for a large array and for such a loop.
    const PIECE: usize = 1024 * 1024;
    for piece in bytes.chunks_mut(PIECE) {
        if running.control.is_stopped() {
            let message = "isotape.fillRandom: the program was stopped";
            return throw(scope, v8::Exception::error, message);
        }
        if let Err(error) = sys::fill_random(piece) {
            let message = format!("isotape.fillRandom: the system has no random bytes: {error}");
            return throw(scope, v8::Exception::error, &message);
        }
    }
}

/// `startTimer(function, milliseconds, repeat)`: an id for `clearTimer`.
fn start_timer(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    let Ok(callback) = args.get(0).try_cast::<v8::Function>() else {
        let message = "isotape.startTimer: the first argument must be a function";
        return throw(scope, v8::Exception::type_error, message);
    };
    // The longest delay browsers and Node take, about 25 days.
    const LONGEST: f64 = i32::MAX as f64;
    let delay = match args.get(1).try_cast::<v8::Number>().map(|ms| ms.value()) {
        Ok(ms) if (0.0..=LONGEST).contains(&ms) => Duration::from_secs_f64(ms / 1000.0),
        _ => {
            let message = "isotape.startTimer: the second argument must be a number of \
                           milliseconds from 0 to 2147483647";
            return throw(scope, v8::Exception::type_error, message);
        }
    };
    let repeat = args.get(2).is_true();
    let callback = v8::Global::new(scope, callback);
    let started = with_state(scope, "startTimer", |state| {
        state
            .timers
            .start(Instant::now(), delay, repeat, callback)
            .map_err(|_| state.max_timers)
    });
    match started {
        None => {}
        Some(Ok(id)) => result.set_uint32(id),
        Some(Err(max)) => {
            let message = format!(
                "isotape.startTimer: {max} timers are waiting already, the most this program \
                 may have"
            );
            throw(scope, v8::Exception::range_error, &message);
        }
    }
}

/// `clearTimer(id)`: does nothing for an id that is not in use.
fn clear_timer(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _: v8::ReturnValue,
) {
    if let Ok(id) = args.get(0).try_cast::<v8::Uint32>() {
        with_state(scope, "clearTimer", |state| state.timers.clear(id.value()));
    }
}

/// `sharedBytes(name)`: a `Uint8Array`, the same one every time, or `undefined`.
fn shared_bytes(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    let Ok(name) = args.get(0).try_cast::<v8::String>() else {
        let message = "isotape.sharedBytes: the argument must be a string";
        return throw(scope, v8::Exception::type_error, message);
    };
    // A name longer than all we have is not copied: it can take gigabytes.
    let longest = with_state(scope, "sharedBytes", |state| {
        state.shared_bytes.keys().map(|name| name.len()).max()
    });
    if longest
        .flatten()
        .is_none_or(|longest| name.length() > longest)
    {
        return;
    }
    let name = name.to_rust_string_lossy(scope);
    // One mapping per name and run: a program could otherwise map the bytes again and again
    // and write to each copy.
    let found = with_state(scope, "sharedBytes", |state| {
        let bytes = state.shared_bytes.get(name.as_str())?.clone();
        Some((bytes, state.mapped.get(name.as_str()).cloned()))
    });
    let bytes = match found.flatten() {
        None => return,
        Some((_, Some(array))) => {
            return result.set(v8::Local::new(scope, array).into());
        }
        Some((bytes, None)) => bytes,
    };
    let store = match bytes.backing_store() {
        Ok(store) => store.make_shared(),
        Err(error) => {
            let message = format!("isotape.sharedBytes: the system cannot map them: {error}");
            return throw(scope, v8::Exception::error, &message);
        }
    };
    let buffer = v8::ArrayBuffer::with_backing_store(scope, &store);
    if let Some(array) = v8::Uint8Array::new(scope, buffer, 0, bytes.len()) {
        let kept = v8::Global::new(scope, array);
        with_state(scope, "sharedBytes", |state| {
            state.mapped.insert(name, kept)
        });
        result.set(array.into());
    }
}

/// Remembers promises rejected without a handler. The promise keeps its reason, so the
/// original error is there when the run looks at it.
pub(crate) unsafe extern "C" fn promise_rejected(message: v8::PromiseRejectMessage) {
    let event = message.get_event();
    // SAFETY: V8 calls this with a live message, on the isolate's thread.
    v8::callback_scope!(unsafe scope, &message);
    let promise = v8::Global::new(scope, message.get_promise());
    let Some(Rejected(list)) = scope.get_slot::<Rejected>() else {
        return;
    };
    let mut list = list.borrow_mut();
    match event {
        v8::PromiseRejectEvent::PromiseRejectWithNoHandler => {
            let position = list.next;
            list.next += 1;
            list.positions.insert(promise, position);
        }
        // Let go of it now: until the last job is done it would keep its reason in memory.
        v8::PromiseRejectEvent::PromiseHandlerAddedAfterReject => {
            list.positions.remove(&promise);
        }
        _ => {}
    }
}

/// Promises rejected without a handler since the last look.
#[derive(Default)]
pub(crate) struct Rejected(RefCell<RejectedList>);

#[derive(Default)]
struct RejectedList {
    /// Where each stands in the order they were rejected in. A program may handle them in any
    /// order, and each must be quick to find.
    positions: HashMap<v8::Global<v8::Promise>, u64>,
    next: u64,
}

impl Rejected {
    /// Oldest first.
    pub(crate) fn take(&self) -> Vec<v8::Global<v8::Promise>> {
        let mut promises: Vec<_> = self.0.take().positions.into_iter().collect();
        promises.sort_unstable_by_key(|(_, position)| *position);
        promises.into_iter().map(|(promise, _)| promise).collect()
    }
}
