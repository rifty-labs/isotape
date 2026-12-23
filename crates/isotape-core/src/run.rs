//! One program from start to outcome, on the thread of its isolate.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::control::Control;
use crate::guest_error;
use crate::isolate::{self, RunIsolate};
use crate::ops::{self, Rejected, SharedOutput};
use crate::outcome::{GuestError, GuestErrorKind, Limit, Outcome, Report};
use crate::program::Program;
use crate::shared_bytes::SharedBytes;
use crate::timers::Timers;
use crate::uncounted;
use crate::worker::Job;

/// What the native operations work on. Lives in a slot of the isolate.
pub(crate) struct RunState {
    pub(crate) control: Arc<Control>,
    pub(crate) output: SharedOutput,
    pub(crate) started: Instant,
    /// Since 1970.
    pub(crate) time_origin: Duration,
    pub(crate) timers: Timers<v8::Global<v8::Function>>,
    pub(crate) max_timers: usize,
    pub(crate) shared_bytes: HashMap<Arc<str>, SharedBytes>,
    /// Shared bytes the program has asked for already.
    pub(crate) mapped: HashMap<String, v8::Global<v8::Uint8Array>>,
}

impl RunState {
    fn new(
        program: &Program,
        control: Arc<Control>,
        output: SharedOutput,
        started: Instant,
    ) -> Self {
        Self {
            control,
            output,
            started,
            time_origin: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default(),
            timers: Timers::new(program.limits.timers),
            max_timers: program.limits.timers,
            shared_bytes: program.shared_bytes.clone(),
            mapped: HashMap::new(),
        }
    }
}

/// Runs a program in a fresh isolate and sends the report. The isolate is gone by then.
pub(crate) fn run(job: Job) {
    let Job {
        program,
        heap,
        control,
        output,
        reply,
    } = job;
    let outcome = isolate::guarded(&control, &output, &reply, || {
        let mut isolate = RunIsolate::new(&program, control.clone());
        in_isolate(&mut isolate.isolate, &program, &control, output.clone())
    });
    drop(heap);
    let report = Report {
        outcome,
        output: output.take(),
        leaked: false,
    };
    // If nobody waits any more there is nobody to tell.
    let _ = reply.send(report);
}

fn in_isolate(
    isolate: &mut v8::Isolate,
    program: &Program,
    control: &Arc<Control>,
    output: SharedOutput,
) -> Outcome {
    let handle = isolate.thread_safe_handle();
    v8::scope!(let scope, isolate);
    let context = match program.snapshot {
        Some(_) => v8::Context::from_snapshot(scope, 0, Default::default())
            .expect("a snapshot has a context at index 0"),
        None => v8::Context::new(scope, Default::default()),
    };
    let scope = &mut v8::ContextScope::new(scope, context);
    match program.snapshot {
        Some(_) => uncounted::close_rest(scope),
        None => uncounted::close_all(scope).and_then(|()| ops::install(scope)),
    }
    .expect("no program has run in this context yet that could make this fail");

    let started = control.attach(handle);
    scope.set_slot(RefCell::new(RunState::new(
        program,
        control.clone(),
        output,
        started,
    )));
    let settled = evaluate(scope, &program.source, "main.js", control)
        .and_then(|value| read_value(scope, value, program.limits.result_bytes))
        // Reading may have run guest code that left jobs and rejected promises.
        .and_then(|value| run_jobs(scope, control).map(|()| value));
    // Whatever guest code returned, a limit it reached on the way is the outcome.
    match (control.finish(), settled) {
        (Some(limit), _) => Outcome::Limit(limit),
        (None, Ok(value)) => Outcome::Value(value),
        (None, Err(Ended::Error(error))) => Outcome::Error(error),
        (None, Err(Ended::ResultSize)) => Outcome::Limit(Limit::ResultSize),
        (None, Err(Ended::Stopped)) => {
            unreachable!("only a limit stops a program, and it is recorded first")
        }
    }
}

/// Why there is no value.
pub(crate) enum Ended {
    Error(GuestError),
    ResultSize,
    /// A limit stopped the program; `Control` knows which.
    Stopped,
}

/// Runs the source and waits for its result. `name` stands for it in stack traces.
pub(crate) fn evaluate<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    source: &str,
    name: &str,
    control: &Control,
) -> Result<v8::Local<'s, v8::Value>, Ended> {
    let value = {
        v8::tc_scope!(let caught, scope);
        let (Some(source), Some(origin)) = (v8::String::new(caught, source), origin(caught, name))
        else {
            return Err(Ended::Error(too_long()));
        };
        let Some(script) = v8::Script::compile(caught, source, Some(&origin)) else {
            return Err(why(caught, GuestErrorKind::Syntax));
        };
        let Some(value) = script.run(caught) else {
            return Err(why(caught, GuestErrorKind::Thrown));
        };
        value
    };

    let promise = value.try_cast::<v8::Promise>().ok();
    if let Some(promise) = promise {
        // We look at how it ends ourselves.
        promise.mark_as_handled();
    }
    loop {
        run_jobs(scope, control)?;
        let Some(promise) = promise else {
            return Ok(value);
        };
        match promise.state() {
            v8::PromiseState::Fulfilled => return Ok(promise.result(scope)),
            v8::PromiseState::Rejected => {
                return Err(rejection(scope, promise, GuestErrorKind::Thrown));
            }
            v8::PromiseState::Pending => next_timer(scope, control)?,
        }
    }
}

/// The name of a source in stack traces.
pub(crate) fn origin<'s>(scope: &v8::PinScope<'s, '_>, name: &str) -> Option<v8::ScriptOrigin<'s>> {
    let name = v8::String::new(scope, name)?.into();
    Some(v8::ScriptOrigin::new(
        scope, name, 0, 0, false, 0, None, false, false, false, None,
    ))
}

fn state<'a>(scope: &'a v8::PinScope<'_, '_>) -> Option<&'a RefCell<RunState>> {
    scope.get_slot::<RefCell<RunState>>()
}

/// Runs promise jobs until none are left, then looks for rejections nobody handled.
fn run_jobs(scope: &mut v8::PinScope<'_, '_>, control: &Control) -> Result<(), Ended> {
    scope.perform_microtask_checkpoint();
    // V8 swallows a termination here, so ask who stopped it.
    if control.stopped().is_some() {
        return Err(Ended::Stopped);
    }
    let rejected = scope
        .get_slot::<Rejected>()
        .map(Rejected::take)
        .unwrap_or_default();
    v8::scope!(let scope, scope);
    for promise in rejected {
        let promise = v8::Local::new(scope, promise);
        if !promise.has_handler() {
            return Err(rejection(
                scope,
                promise,
                GuestErrorKind::UnhandledRejection,
            ));
        }
    }
    Ok(())
}

/// Sleeps until the next timer is due and calls it.
fn next_timer(scope: &mut v8::PinScope<'_, '_>, control: &Control) -> Result<(), Ended> {
    let due = state(scope).and_then(|state| state.borrow().timers.next_due());
    let Some(due) = due else {
        return Err(Ended::Error(GuestError {
            kind: GuestErrorKind::NeverSettles,
            message: "the program returned a promise, but no timer or promise job is left that \
                      could settle it (Atomics.waitAsync does not work yet)"
                .into(),
            stack: String::new(),
        }));
    };
    control.sleep_until(due);
    if control.stopped().is_some() {
        return Err(Ended::Stopped);
    }
    let callback =
        state(scope).and_then(|state| state.borrow_mut().timers.take_due(Instant::now()));
    if let Some(callback) = callback {
        // Without a scope of its own, what the callback returns would stay until the run ends.
        v8::scope!(let scope, scope);
        v8::tc_scope!(let caught, scope);
        let callback = v8::Local::new(caught, callback);
        let undefined = v8::undefined(caught);
        if callback.call(caught, undefined.into(), &[]).is_none() {
            return Err(why(caught, GuestErrorKind::Thrown));
        }
    }
    Ok(())
}

/// `JSON.stringify` of the result. It runs guest code (`toJSON`, getters), so it belongs to
/// the run and its limits.
fn read_value(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<v8::Value>,
    longest: usize,
) -> Result<Option<String>, Ended> {
    v8::tc_scope!(let caught, scope);
    let Some(text) = v8::json::stringify(caught, value) else {
        return Err(why(caught, GuestErrorKind::Thrown));
    };
    // What V8 gives where JSON has no text. No JSON text is equal to it.
    const NO_TEXT: &str = "undefined";
    if text.length() == NO_TEXT.len() && text.to_rust_string_lossy(caught) == NO_TEXT {
        return Ok(None);
    }
    if text.length() > longest || text.utf8_length(caught) > longest {
        return Err(Ended::ResultSize);
    }
    Ok(Some(text.to_rust_string_lossy(caught)))
}

/// Why a call into V8 returned nothing: an exception, or a termination.
fn why(
    caught: &mut v8::PinnedRef<'_, v8::TryCatch<v8::HandleScope>>,
    kind: GuestErrorKind,
) -> Ended {
    if caught.has_terminated() {
        return Ended::Stopped;
    }
    match caught.message() {
        Some(message) => Ended::Error(guest_error::read(caught, kind, message)),
        None => Ended::Stopped,
    }
}

fn rejection(
    scope: &v8::PinScope<'_, '_>,
    promise: v8::Local<v8::Promise>,
    kind: GuestErrorKind,
) -> Ended {
    let message = v8::Exception::create_message(scope, promise.result(scope));
    Ended::Error(guest_error::read(scope, kind, message))
}

fn too_long() -> GuestError {
    GuestError {
        kind: GuestErrorKind::Syntax,
        message: format!(
            "the source is longer than V8 can take ({} characters)",
            v8::String::MAX_LENGTH
        ),
        stack: String::new(),
    }
}
