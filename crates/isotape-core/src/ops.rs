//! What a program finds beside the language: the globals of "What a program finds" in docs/api.md.
//!
//! All of it is native code. A program can replace our functions in its own globals, but not change
//! what they do; so output, timers and limits do not depend on anything a program can reach.
//!
//! A global is made when a program first asks for it. Until then it costs a run one entry in the
//! global object. All of this can be stored in a snapshot, made or not: none of it holds anything of
//! a run, which is looked up at every call.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Instant;

use v8::MapFnTo;

use crate::codec::Walking;
use crate::run::{RunState, uncaught};
use crate::timers::Callback;
use crate::{encoding, json, output, sys};

type Scope<'s, 'i, 'a> = &'a mut v8::PinScope<'s, 'i>;

/// The names on the global object. The order is that of the numbers in a snapshot.
pub(crate) const GLOBALS: [&str; 11] = [
    "isotape",
    "console",
    "setTimeout",
    "setInterval",
    "clearTimeout",
    "clearInterval",
    "queueMicrotask",
    "performance",
    "crypto",
    "TextEncoder",
    "TextDecoder",
];

/// A function of ours.
struct Native {
    /// The global it belongs to, or is.
    global: &'static str,
    kind: Kind,
    /// Of arguments, for `length`.
    count: i32,
    code: v8::FunctionCallback,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Itself,
    Method(&'static str),
    Getter(&'static str),
    /// Makes instances. The other functions of this global are for them.
    Constructor,
}

/// V8 stops only JavaScript, so each operation looks for itself whether it may run. It must not when
/// it was put on an object as a getter and the value is read out of the isolate, and not in a program
/// that was stopped: V8 looks for the stop only after many turns of a loop, and until then a loop
/// around an operation could use up the room that a program gets to stop in.
macro_rules! operation {
    ($body:path) => {{
        fn operation(
            scope: &mut v8::PinScope<'_, '_>,
            args: v8::FunctionCallbackArguments,
            result: v8::ReturnValue,
        ) {
            if Walking::is_getter(scope) {
                return;
            }
            if is_stopped(scope) {
                return throw(scope, v8::Exception::error, "the program was stopped");
            }
            $body(scope, args, result);
        }
        operation.map_fn_to()
    }};
}

fn natives() -> &'static [Native] {
    static NATIVES: OnceLock<Vec<Native>> = OnceLock::new();
    NATIVES.get_or_init(|| {
        use Kind::{Constructor, Getter, Itself, Method};
        let native = |global, kind, count, code| Native {
            global,
            kind,
            count,
            code,
        };
        vec![
            native("isotape", Method("write"), 2, operation!(output::write)),
            native(
                "isotape",
                Method("onUnhandledRejection"),
                1,
                operation!(on_unhandled_rejection),
            ),
            native(
                "isotape",
                Method("onMissingImport"),
                1,
                operation!(on_missing_import),
            ),
            native("console", Method("log"), 0, operation!(output::log)),
            native("console", Method("info"), 0, operation!(output::log)),
            native("console", Method("debug"), 0, operation!(output::log)),
            native("console", Method("warn"), 0, operation!(output::error)),
            native("console", Method("error"), 0, operation!(output::error)),
            native("setTimeout", Itself, 1, operation!(set_timeout)),
            native("setInterval", Itself, 1, operation!(set_interval)),
            native("clearTimeout", Itself, 1, operation!(clear_timer)),
            native("clearInterval", Itself, 1, operation!(clear_timer)),
            native("queueMicrotask", Itself, 1, operation!(queue_microtask)),
            native("Atomics", Method("waitAsync"), 4, operation!(wait_async)),
            native("performance", Method("now"), 0, operation!(now)),
            native(
                "performance",
                Getter("timeOrigin"),
                0,
                operation!(time_origin),
            ),
            native(
                "crypto",
                Method("getRandomValues"),
                1,
                operation!(random_values),
            ),
            native(
                "TextEncoder",
                Constructor,
                0,
                operation!(encoding::new_encoder),
            ),
            native(
                "TextEncoder",
                Method("encode"),
                0,
                operation!(encoding::encode),
            ),
            native(
                "TextEncoder",
                Method("encodeInto"),
                2,
                operation!(encoding::encode_into),
            ),
            native(
                "TextEncoder",
                Getter("encoding"),
                0,
                operation!(encoding::encoding),
            ),
            native(
                "TextDecoder",
                Constructor,
                0,
                operation!(encoding::new_decoder),
            ),
            native(
                "TextDecoder",
                Method("decode"),
                0,
                operation!(encoding::decode),
            ),
            native(
                "TextDecoder",
                Getter("encoding"),
                0,
                operation!(encoding::encoding),
            ),
            native(
                "TextDecoder",
                Getter("fatal"),
                0,
                operation!(encoding::fatal),
            ),
            native(
                "TextDecoder",
                Getter("ignoreBOM"),
                0,
                operation!(encoding::ignore_bom),
            ),
        ]
    })
}

/// What a stored state counts on: the globals and the functions in their order. It knows both by their
/// numbers.
pub(crate) fn names() -> Vec<&'static str> {
    let functions = natives().iter().flat_map(|native| match native.kind {
        Kind::Method(name) | Kind::Getter(name) => [native.global, name],
        Kind::Itself | Kind::Constructor => [native.global, ""],
    });
    GLOBALS.into_iter().chain(functions).collect()
}

/// Every native address a snapshot may hold. The same list, in the same order, goes to the
/// isolate that writes a snapshot and to the one that starts from it; it is built from
/// [`natives`], so one of those cannot be missing.
pub(crate) fn external_references() -> Cow<'static, [v8::ExternalReference]> {
    struct References(Box<[v8::ExternalReference]>);
    // SAFETY: the list holds addresses of functions in this program. They are valid on every
    // thread and never written to.
    unsafe impl Send for References {}
    // SAFETY: as above.
    unsafe impl Sync for References {}

    static REFERENCES: OnceLock<References> = OnceLock::new();
    let references = REFERENCES.get_or_init(|| {
        let first_use: v8::AccessorNameGetterCallback = first_use.map_fn_to();
        let others = [first_use as *mut _, std::ptr::null_mut()];
        let functions = natives().iter().map(|native| native.code);
        let functions = functions.map(|function| v8::ExternalReference { function });
        let listener = [v8::ExternalReference {
            message: left_a_job,
        }];
        let others = others.map(|pointer| v8::ExternalReference { pointer });
        let json = [json::external_reference()];
        References(
            functions
                .chain(listener)
                .chain(json)
                .chain(others)
                .collect(),
        )
    });
    Cow::Borrowed(&references.0)
}

/// Puts the globals into a new context. A program, or a setup, may delete and replace them.
pub(crate) fn install(scope: Scope<'_, '_, '_>) -> Option<()> {
    let global = scope.get_current_context().global(scope);
    for (number, name) in GLOBALS.iter().enumerate() {
        let name = v8::String::new(scope, name)?;
        let number = v8::Integer::new_from_unsigned(scope, number as u32);
        // Also in the place of V8's own `console`, which takes everything and does nothing.
        global.set_lazy_data_property_with_data(
            scope,
            name.into(),
            first_use,
            number.into(),
            v8::PropertyAttribute::DONT_ENUM,
            v8::SideEffectType::HasSideEffect,
            v8::SideEffectType::HasSideEffect,
        )?;
    }
    close_wait_async(scope)
}

/// V8 takes memory for each waiter, and holds a lock of the whole process meanwhile. It needs that lock to
/// stop any program. If a program were lost for want of that memory, no limit would hold for the others.
/// `Atomics.wait` takes a fixed amount there, and gets it: see `WAITER` in malloc.rs.
/// What has to be there before it can be opened: <https://github.com/rifty-labs/isotape/issues/12>
fn close_wait_async(scope: Scope<'_, '_, '_>) -> Option<()> {
    let native = natives().iter().find(|native| native.global == "Atomics")?;
    let Kind::Method(name) = native.kind else {
        unreachable!("the one above");
    };
    let function = function(scope, native, name)?;
    let [atomics, name] = [native.global, name].map(|name| v8::String::new(scope, name));
    let global = scope.get_current_context().global(scope);
    let atomics = global.get(scope, atomics?.into())?.cast::<v8::Object>();
    let hidden = v8::PropertyAttribute::DONT_ENUM;
    atomics.define_own_property(scope, name?.into(), function.into(), hidden)?;
    Some(())
}

fn wait_async(
    scope: &mut v8::PinScope<'_, '_>,
    _: v8::FunctionCallbackArguments,
    _: v8::ReturnValue,
) {
    let why = "Atomics.waitAsync is not available in isotape yet";
    throw(scope, v8::Exception::error, why);
}

/// V8 calls it once for each global and keeps the value. Runs no JavaScript, so it does its work also
/// while a value is read out: nothing else could give the global its value later.
fn first_use(
    scope: &mut v8::PinScope<'_, '_>,
    _: v8::Local<v8::Name>,
    args: v8::PropertyCallbackArguments,
    mut result: v8::ReturnValue<v8::Value>,
) {
    let number = args.data().cast::<v8::Uint32>().value();
    // `None` is V8 without room on the heap. The program is being stopped then.
    if let Some(value) = make(scope, GLOBALS[number as usize]) {
        result.set(value);
    }
}

fn make<'s>(scope: Scope<'s, '_, '_>, global: &str) -> Option<v8::Local<'s, v8::Value>> {
    let mut natives = natives()
        .iter()
        .filter(|native| native.global == global)
        .peekable();
    match natives.peek()?.kind {
        Kind::Itself => function(scope, natives.next()?, global).map(Into::into),
        Kind::Constructor => class(scope, natives.next()?, natives, global),
        Kind::Method(_) | Kind::Getter(_) => {
            let object = v8::Object::new(scope);
            for native in natives {
                match native.kind {
                    Kind::Method(name) => {
                        let method = function(scope, native, name)?;
                        let name = v8::String::new(scope, name)?;
                        object.create_data_property(scope, name.into(), method.into())?;
                    }
                    Kind::Getter(name) => {
                        let getter = function(scope, native, name)?;
                        let name = v8::String::new(scope, name)?;
                        let undefined = v8::undefined(scope).into();
                        let mut property =
                            v8::PropertyDescriptor::new_from_get_set(getter.into(), undefined);
                        property.set_enumerable(true);
                        property.set_configurable(true);
                        object.define_property(scope, name.into(), &property)?;
                    }
                    Kind::Itself | Kind::Constructor => unreachable!("comes first in its global"),
                }
            }
            Some(object.into())
        }
    }
}

fn function<'s>(
    scope: Scope<'s, '_, '_>,
    native: &Native,
    name: &str,
) -> Option<v8::Local<'s, v8::Function>> {
    let function = v8::Function::builder_raw(native.code)
        .length(native.count)
        .constructor_behavior(v8::ConstructorBehavior::Throw)
        .build(scope)?;
    function.set_name(v8::String::new(scope, name)?);
    Some(function)
}

fn class<'s>(
    scope: Scope<'s, '_, '_>,
    constructor: &Native,
    members: impl Iterator<Item = &'static Native>,
    name: &str,
) -> Option<v8::Local<'s, v8::Value>> {
    let class = v8::FunctionTemplate::builder_raw(constructor.code)
        .length(constructor.count)
        .build(scope);
    let name = v8::String::new(scope, name)?;
    class.set_class_name(name);
    class.instance_template(scope).set_internal_field_count(1);
    // V8 refuses to call a member for anything but an instance.
    let instance = v8::Signature::new(scope, class);
    let prototype = class.prototype_template(scope);
    for native in members {
        let member = v8::FunctionTemplate::builder_raw(native.code)
            .length(native.count)
            .constructor_behavior(v8::ConstructorBehavior::Throw)
            .signature(instance)
            .build(scope);
        match native.kind {
            Kind::Method(name) => {
                let name = v8::String::new(scope, name)?;
                prototype.set(name.into(), member.into());
            }
            Kind::Getter(name) => {
                let name = v8::String::new(scope, name)?;
                let none = v8::PropertyAttribute::NONE;
                prototype.set_accessor_property(name.into(), Some(member), None, none);
            }
            Kind::Itself | Kind::Constructor => unreachable!("comes first in its global"),
        }
    }
    let tag = v8::Symbol::get_to_string_tag(scope);
    let hidden = v8::PropertyAttribute::READ_ONLY | v8::PropertyAttribute::DONT_ENUM;
    prototype.set_with_attr(tag.into(), name.into(), hidden);
    class.get_function(scope).map(Into::into)
}

pub(crate) fn is_stopped(scope: &v8::PinScope<'_, '_>) -> bool {
    scope
        .get_slot::<RefCell<RunState>>()
        .is_some_and(|state| state.borrow().running.control.is_stopped())
}

/// The state of the run, or of the setup. An exception if neither runs code yet.
pub(crate) fn with_state<R>(
    scope: Scope<'_, '_, '_>,
    operation: &str,
    body: impl FnOnce(&mut RunState) -> R,
) -> Option<R> {
    if let Some(state) = scope.get_slot::<RefCell<RunState>>() {
        return Some(body(&mut state.borrow_mut()));
    }
    let message = format!("{operation} works only while a program or a setup runs");
    throw(scope, v8::Exception::error, &message);
    None
}

pub(crate) fn throw(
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

/// The first argument, if it is a function. Else the program hears that it is not.
fn callback<'s>(
    scope: Scope<'_, '_, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    operation: &str,
) -> Option<v8::Local<'s, v8::Function>> {
    let callback = args.get(0).try_cast::<v8::Function>().ok();
    if callback.is_none() {
        let message = format!("{operation}: the first argument must be a function");
        throw(scope, v8::Exception::type_error, &message);
    }
    callback
}

/// Milliseconds since the program started, never going back.
fn now(
    scope: &mut v8::PinScope<'_, '_>,
    _: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    if let Some(now) = with_state(scope, "performance.now", |state| state.clock.now()) {
        result.set_double(now);
    }
}

/// When the program started, in milliseconds since 1970. Asked for every time, since an object
/// `performance` that comes from a snapshot is older than the program.
fn time_origin(
    scope: &mut v8::PinScope<'_, '_>,
    _: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    let origin = with_state(scope, "performance.timeOrigin", |state| {
        state.clock.origin()
    });
    if let Some(origin) = origin {
        result.set_double(origin);
    }
}

/// `crypto.getRandomValues(array)`: fills an array of whole numbers and returns it.
fn random_values(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    let operation = "crypto.getRandomValues";
    let Some(running) = with_state(scope, operation, |state| state.running.clone()) else {
        return;
    };
    let array = args.get(0);
    let fractions =
        array.is_float16_array() || array.is_float32_array() || array.is_float64_array();
    let Some(view) = array
        .try_cast::<v8::TypedArray>()
        .ok()
        .filter(|_| !fractions)
    else {
        let message = "crypto.getRandomValues: the argument must be a typed array of whole numbers";
        return throw(scope, v8::Exception::type_error, message);
    };
    result.set(array);
    let len = view.byte_length();
    if len == 0 {
        return;
    }
    // SAFETY: `data` moves a small array off V8's heap, so the bytes stay where they are.
    // `len` bytes from there belong to the array, and no JavaScript runs until we return.
    let bytes = unsafe { std::slice::from_raw_parts_mut(view.data().cast::<u8>(), len) };
    // V8 cannot stop the program in here, so we look, often enough for a large array.
    const PIECE: usize = 1024 * 1024;
    for piece in bytes.chunks_mut(PIECE) {
        if running.control.is_stopped() {
            let message = "crypto.getRandomValues: the program was stopped";
            return throw(scope, v8::Exception::error, message);
        }
        if let Err(error) = sys::fill_random(piece) {
            let message =
                format!("crypto.getRandomValues: the system has no random bytes: {error}");
            return throw(scope, v8::Exception::error, &message);
        }
    }
}

fn set_timeout(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    result: v8::ReturnValue,
) {
    start_timer(scope, args, result, "setTimeout", false);
}

fn set_interval(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    result: v8::ReturnValue,
) {
    start_timer(scope, args, result, "setInterval", true);
}

/// `setTimeout(callback, milliseconds, ...arguments)`: a number for `clearTimeout`.
fn start_timer(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
    operation: &str,
    repeat: bool,
) {
    let Some(function) = callback(scope, &args, operation) else {
        return;
    };
    // May run code of the program, so no borrow of ours is open.
    let Some(delay) = args.get(1).number_value(scope) else {
        return;
    };
    // As in browsers and Node, what is no time at all is 0. The longest is what they can wait, about 25
    // days; no run takes that long, so nobody sees a timer come too early.
    let delay = if delay.is_nan() { 0.0 } else { delay };
    let delay = delay.clamp(0.0, i32::MAX.into());
    let delay = std::time::Duration::from_secs_f64(delay / 1000.0);
    let more: Vec<_> = (2..args.length()).map(|index| args.get(index)).collect();
    let callback = Callback {
        function: v8::Global::new(scope, function),
        // On the program's heap, where they count.
        arguments: (!more.is_empty()).then(|| {
            let more = v8::Array::new_with_elements(scope, &more);
            v8::Global::new(scope, more)
        }),
    };
    let started = with_state(scope, operation, |state| {
        let due = state.clock.due(Instant::now(), delay);
        state
            .timers
            .start(due, repeat.then_some(delay), callback)
            .map_err(|_| state.max_timers)
    });
    match started {
        None => {}
        Some(Ok(id)) => result.set_uint32(id),
        Some(Err(max)) => {
            let message = format!(
                "{operation}: {max} timers are waiting already, the most a program may have"
            );
            throw(scope, v8::Exception::range_error, &message);
        }
    }
}

/// Does nothing for what is the number of no timer. Takes what browsers take: anything becomes a whole
/// number of 32 bits, and a symbol or a bigint, which cannot become a number, throws.
fn clear_timer(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _: v8::ReturnValue,
) {
    let Some(id) = args.get(0).int32_value(scope) else {
        return;
    };
    with_state(scope, "clearTimeout", |state| state.timers.clear(id as u32));
}

fn queue_microtask(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _: v8::ReturnValue,
) {
    if let Some(job) = callback(scope, &args, "queueMicrotask") {
        scope.enqueue_microtask(job);
    }
}

/// What a program, or the setup before it, wants to be told instead of what happens otherwise.
#[derive(Clone, Copy)]
pub(crate) enum Handler {
    UnhandledRejection,
    MissingImport,
}

impl Handler {
    /// Handlers live on an object of V8 that belongs to the context and that no program can reach. So
    /// they are stored in a snapshot with it.
    fn place<'s>(
        self,
        scope: &v8::PinScope<'s, '_>,
    ) -> Option<(v8::Local<'s, v8::Object>, v8::Local<'s, v8::Private>)> {
        let name = match self {
            Self::UnhandledRejection => "isotape.onUnhandledRejection",
            Self::MissingImport => "isotape.onMissingImport",
        };
        let name = v8::String::new(scope, name)?;
        let object = scope.get_current_context().get_extras_binding_object(scope);
        Some((object, v8::Private::for_api(scope, Some(name))))
    }

    pub(crate) fn get<'s>(
        self,
        scope: &v8::PinScope<'s, '_>,
    ) -> Option<v8::Local<'s, v8::Function>> {
        let (object, key) = self.place(scope)?;
        object.get_private(scope, key)?.try_cast().ok()
    }

    fn set(self, scope: Scope<'_, '_, '_>, args: &v8::FunctionCallbackArguments, operation: &str) {
        if let Some(handler) = callback(scope, args, operation)
            && let Some((object, key)) = self.place(scope)
        {
            object.set_private(scope, key, handler.into());
        }
    }
}

fn on_unhandled_rejection(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _: v8::ReturnValue,
) {
    Handler::UnhandledRejection.set(scope, &args, "isotape.onUnhandledRejection");
}

fn on_missing_import(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _: v8::ReturnValue,
) {
    Handler::MissingImport.set(scope, &args, "isotape.onMissingImport");
}

/// V8 calls it for an exception that nobody can catch any more. We call V8 only where we catch what
/// comes out, so it has left a job: a callback of `queueMicrotask`, or a function of the program's own
/// that V8 calls to settle a promise. V8 would go on with the next job, also if the program was stopped
/// while V8 asked what it threw for its text, which comes first. Without a listener V8 prints the text of
/// such an exception, and a program must not print through V8: see `printed` in `engine.rs`.
pub(crate) unsafe extern "C" fn left_a_job(
    message: v8::Local<v8::Message>,
    thrown: v8::Local<v8::Value>,
) {
    // SAFETY: V8 calls this with a live message, on the isolate's thread.
    v8::callback_scope!(unsafe scope, message);
    // Not `message`: its text is what the program said when V8 asked.
    let thrown = uncaught(scope, thrown);
    if let Some(state) = scope.get_slot::<RefCell<RunState>>() {
        state.borrow().running.control.fail(thrown);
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
