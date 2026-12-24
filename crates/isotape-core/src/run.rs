//! One program from start to outcome, on the thread of its isolate.

use std::cell::RefCell;
use std::io;
use std::sync::Arc;
use std::time::Instant;

use isotape_protocol::{DecodeError, EncodeError, Ended, Outcome, Usage, Violation};

use crate::clock::{self, Clock};
use crate::codec::{self, NoRoom};
use crate::control::{Control, Finish, News, Stop};
use crate::isolate::{self, RunIsolate};
use crate::limits::Limits;
use crate::malloc::{self, Account};
use crate::modules::{self, Modules};
use crate::ops::{self, Handler, Rejected};
use crate::outcome::GuestError;
use crate::output::SharedOutput;
use crate::program::{Answer, Program};
use crate::snapshot::Snapshot;
use crate::text::Text;
use crate::timers::{Callback, Timers};
use crate::{Error, counts, engine, guest_error, heap, host, pages, threads, wasm, watchdog};

/// What the native operations work on. Lives in a slot of the isolate.
pub(crate) struct RunState {
    pub(crate) running: Arc<Running>,
    pub(crate) clock: Clock,
    pub(crate) timers: Timers<Callback>,
    pub(crate) max_timers: usize,
}

impl RunState {
    pub(crate) fn new(
        limits: &Limits,
        coarse_clock: bool,
        running: Arc<Running>,
        started: Instant,
    ) -> Self {
        Self {
            running,
            clock: Clock::new(started, coarse_clock),
            timers: Timers::new(limits.timers),
            max_timers: limits.timers,
        }
    }

    pub(crate) fn output(&self) -> SharedOutput {
        self.running.output.clone()
    }
}

/// Where a run says what the service must know. Its methods are called on threads of the core and
/// must not wait for the service. They must not panic either, unless that ends the process: it could
/// end the thread that reports lost programs or the one that watches the time, and no other run
/// would have a limit of time any more.
pub trait Outlet: Send + Sync + 'static {
    /// The program calls a host function. `body` is a complete message `call`, and `call` the id in
    /// it. Give the answer with [`Run::answer`]. What is left in `body` is of no use to anybody,
    /// but its memory is used again.
    fn call(&self, call: u32, body: &mut Vec<u8>);

    /// The program does not stop, or V8 cannot go on with it. Its thread and its memory are lost
    /// until the process ends, so **the process has to end soon**. Until then the other runs go
    /// on, and those that start end as "not begun". Comes before the `ended` of such a program. Can
    /// come more than once, and after `ended` if the thread is lost while the isolate is taken down.
    ///
    /// Four kinds of program do this. One fills the heap or the stack inside a single call of V8's
    /// own code, such as `JSON.parse` of a very long text. One takes more than 512 MiB
    /// [outside the heap](crate::Limits::heap_bytes) in such a call. One asks for an array that is too
    /// long for V8. And one is busy in such calls for longer than [`STOP_GRACE`](crate::STOP_GRACE): a
    /// long one, such as `[].indexOf.call({ length: 2 ** 53 }, 1)`, or a loop of short ones, such as
    /// `while (true) bytes.fill(1)`, since V8 looks for the stop only after many turns of a loop. In
    /// WebAssembly it is `memory.fill` of many megabytes, or `memory.grow` that is refused each time.
    /// Just below the heap limit very short ones can be enough, such as `new Array(3000).fill(1.5)`:
    /// V8 collects garbage so often there. Such a thread may be busy for minutes, and may end.
    ///
    /// The lost thread may hold a lock of V8's for good. So see to it that the process ends before
    /// anything else here, and on a thread that neither uses V8 nor waits for one that does. It may
    /// hold the lock of `malloc` too: do not allocate before that, and have the thread ready.
    fn leaving(&self);

    /// Programs that are gone have left too much in V8 that it never gives back, so the process
    /// has to be replaced. No program is lost: those that run go on for as long as they need, also the one
    /// this comes for, and those that start end as "not begun". Without a deadline, unlike
    /// [`leaving`](Self::leaving), which can still come after it. What there is of this kind: the types that
    /// WebAssembly modules define, the code V8 makes for calls from WebAssembly to JavaScript, and tables
    /// in its working memory, such as those of `Intl` and of the functions that modules import.
    ///
    /// Can come after `ended`: how much is left shows only when the isolate is gone.
    ///
    /// By default this is the same as `leaving`.
    fn worn_out(&self) {
        self.leaving();
    }

    /// The last call. `body` is a complete message `ended`. None of the program runs any more, or it
    /// is [lost](Self::leaving). Its share of the heap may be given to the next run.
    fn ended(&self, body: Vec<u8>);

    /// The input or an answer is not what the protocol says. That is a bug in the service, not of
    /// the program, so there is no outcome for it.
    fn broken(&self, violation: Violation) -> !;
}

/// A run that was started. Dropping it changes nothing.
pub struct Run(pub(crate) Arc<Running>);

impl Run {
    /// Answers the host call `call`, once. Goes nowhere if the run is over.
    pub fn answer(&self, call: u32, answer: Answer) {
        self.0.control.answer(call, answer);
    }

    /// Stops the program. Its outcome is "cancelled", unless it had another one before.
    pub fn cancel(&self) {
        self.0.control.stop(Stop::Cancelled);
    }
}

/// Starts `program` in a fresh isolate, on a thread that runs nothing else meanwhile, and returns.
/// What comes of it goes to `outlet`, maybe before this returns.
///
/// If the heap of the process is still taken by runs that have ended, the new one waits for it.
///
/// An error means that nothing has started and `outlet` will not be called.
pub fn start(program: Program, outlet: impl Outlet) -> Result<Run, Error> {
    let account = Account::of(program.tenant);
    let running = Running::accept(&program.limits, account, false, outlet)?;
    let run = Run(running.clone());
    threads::run(Box::new(move || on_thread(running, program)))
        .map_err(|error| Error::System("a thread", error))?;
    Ok(run)
}

/// What others than the run's own thread know of it.
pub(crate) struct Running {
    pub(crate) control: Control,
    pub(crate) output: SharedOutput,
    pub(crate) claim: heap::Claim,
    pub(crate) outlet: Box<dyn Outlet>,
    is_setup: bool,
}

impl Running {
    pub(crate) fn accept(
        limits: &Limits,
        memory: Account,
        is_setup: bool,
        outlet: impl Outlet,
    ) -> Result<Arc<Self>, Error> {
        limits.check()?;
        engine::start(engine::abort);
        watchdog::start().map_err(|error| Error::System("a thread", error))?;
        Ok(Arc::new(Self {
            control: Control::new(limits.wall_time, limits.cpu_time, memory),
            output: SharedOutput::new(limits.output_bytes),
            claim: heap::Claim::new(limits.heap_bytes)?,
            outlet: Box::new(outlet),
            is_setup,
        }))
    }

    /// Waits for its share of the heap. If the process is about to end, nothing may begin: that is
    /// reported then.
    pub(crate) fn share(&self, limits: &Limits) -> Option<heap::Share> {
        let share = heap::Share::take(limits.heap_bytes);
        if share.is_none() {
            self.end_unstarted(Outcome::NotBegun);
        }
        share
    }

    /// Nothing of it has run, for the reason `outcome`, unless it was stopped before.
    fn end_unstarted(&self, outcome: Outcome<'_>) {
        if let Some(finish) = self.control.finish() {
            let mut body = Vec::with_capacity(SMALL);
            let outcome = match finish.stopped {
                Some(_) => self.no_result(&finish),
                None => outcome,
            };
            self.complete(Ended::other(&mut body, outcome), &finish);
            self.say_end(body);
        }
    }

    /// Reports for a program that did not stop.
    pub(crate) fn give_up(&self) {
        if let Some(finish) = self.control.give_up() {
            self.leave();
            self.end(&finish);
        }
    }

    /// Its thread cannot go on.
    pub(crate) fn lose(&self) {
        // First: whoever has a lock of ours may wait for one of V8's that this thread keeps.
        // Also if the end was reported before: what the thread holds is lost all the same.
        self.leave();
        if let Some(finish) = self.control.give_up() {
            self.end(&finish);
        }
    }

    fn leave(&self) {
        heap::leave(|| self.outlet.leaving());
    }

    /// The program goes on, and nothing begins any more in this process.
    pub(crate) fn wear_out(&self) {
        heap::leave(|| self.outlet.worn_out());
    }

    fn end(&self, finish: &Finish) {
        let mut body = Vec::with_capacity(SMALL);
        let ended = Ended::other(&mut body, self.no_result(finish));
        self.complete(ended, finish);
        self.say_end(body);
    }

    pub(crate) fn complete(&self, ended: Ended<'_>, finish: &Finish) {
        let output = self.output.take();
        let nothing = Usage {
            wall_ms: 0.0,
            cpu_ms: 0.0,
        };
        let (stdout, stderr) = (&output.stdout, &output.stderr);
        let usage = finish.usage.unwrap_or(nothing);
        malloc::uncounted(|| ended.finish(stdout, stderr, output.truncated, usage));
    }

    pub(crate) fn say_end(&self, body: Vec<u8>) {
        // First: whoever hears of the end may start the next run at once.
        self.claim.release();
        // Under a lock that all runs share.
        malloc::uncounted(|| self.outlet.ended(body));
    }

    /// The outcome of a run that did not come to its end, or never got as far as its code.
    pub(crate) fn no_result<'f>(&self, finish: &'f Finish) -> Outcome<'f> {
        if let Some(thrown) = &finish.thrown {
            return Outcome::Error(thrown.as_text());
        }
        match (finish.stopped, finish.usage) {
            (Some(Stop::Cancelled), _) => Outcome::Cancelled,
            // Only the input was there to fill the memory. A setup has none.
            (_, None) if !self.is_setup => Outcome::InputTooLarge,
            (Some(Stop::Limit(limit)), _) => Outcome::Limit(limit.on_the_wire()),
            (None, _) => unreachable!("code that ran to its end has a result"),
        }
    }
}

/// Room for the end of most runs, so that it is written without growing.
pub(crate) const SMALL: usize = 512;

/// The whole life of a run. `program` goes before `running`, and with that the outlet: whoever sees the
/// outlet go knows that nothing of the program is left.
fn on_thread(running: Arc<Running>, mut program: Program) {
    let least = program.snapshot.as_ref().map(Snapshot::least_limits);
    if let Some(least) = least.filter(|least| !least.fit(&program.limits)) {
        // V8 ends the process if there is no room for a state, so that must not be tried.
        return running.end_unstarted(Outcome::LimitsTooSmall {
            heap_mib: least.heap_mib,
            buffers_mib: least.buffers_mib,
        });
    }
    let Some(share) = running.share(&program.limits) else {
        return;
    };
    isolate::guarded(&running, || {
        let mut isolate = RunIsolate::new(&program, running.clone());
        let ended = in_isolate(&mut isolate.isolate, &mut program, &running);
        // Before the isolate goes: that takes a while, and the service need not wait for it.
        if let Some(body) = ended {
            running.say_end(body);
        }
    });
    // Not when the next one starts: maybe none does, and the process would keep it all.
    if malloc::too_much_left() || pages::too_much_code_left() {
        running.wear_out();
    }
    drop(share);
}

/// The message `ended`. `None` if the run was given up meanwhile.
fn in_isolate(
    isolate: &mut v8::Isolate,
    program: &mut Program,
    running: &Arc<Running>,
) -> Option<Vec<u8>> {
    let control = &running.control;
    let handle = isolate.thread_safe_handle();
    v8::scope!(let scope, isolate);
    let context = match program.snapshot {
        Some(_) => malloc::uncounted(|| {
            counts::context_from_a_state(scope).expect("a snapshot has a context at index 0")
        }),
        None => counts::context(scope),
    };
    let scope = &mut v8::ContextScope::new(scope, context);
    wasm::guard(scope, running.clone());
    match program.snapshot {
        Some(_) => wasm::open_in_snapshot(scope),
        None => wasm::open(scope).and_then(|()| ops::install(scope)),
    }
    .expect("no program has run in this context yet that could make this fail");

    if program.coarse_clock {
        // Not part of a snapshot: V8 adds `Temporal` only now.
        let clock = clock::coarse_nanoseconds;
        scope
            .get_current_context()
            .set_temporal_host_system_utc_epoch_nanoseconds_callback(clock);
    }
    scope.set_slot(Modules::new(&program.modules));
    let mut body = Vec::with_capacity(SMALL);
    // Let go of here: it holds all shared bytes there were when it came.
    let input = program.input.take();
    let input = match input {
        Some(input) => input.read(scope, control),
        None => Ok(v8::undefined(scope).into()),
    };
    let input = match input {
        Ok(input) => Some(input),
        Err(DecodeError::Violation(violation)) => running.outlet.broken(violation),
        Err(DecodeError::Sink(NoRoom::UnknownBytes)) => {
            running.outlet.broken(Violation::UnknownObject)
        }
        Err(DecodeError::Sink(NoRoom::Heap | NoRoom::Buffers)) => None,
        Err(DecodeError::Sink(NoRoom::Unmappable(error))) => {
            let finish = control.finish()?;
            let why = GuestError::ours("Error", unmappable("the input", &error));
            let outcome = match finish.stopped {
                Some(_) => running.no_result(&finish),
                None => Outcome::Error(why.as_text()),
            };
            running.complete(Ended::other(&mut body, outcome), &finish);
            return Some(body);
        }
    };
    let arguments = input.and_then(|input| Some((input, host::install(scope, program, running)?)));
    let started = arguments.and_then(|arguments| Some((arguments, control.attach(handle)?)));
    let Some(((input, host), started)) = started else {
        let finish = control.finish()?;
        running.complete(Ended::other(&mut body, running.no_result(&finish)), &finish);
        return Some(body);
    };

    watchdog::add(running, started);
    scope.set_slot(RefCell::new(RunState::new(
        &program.limits,
        program.coarse_clock,
        running.clone(),
        started,
    )));
    let into = &mut body;
    let arguments = [input, host.into()];
    let written = result(scope, program, &arguments, control).and_then(move |value| {
        let most = program.limits.value_bytes;
        codec::walk(scope, control, move |values| {
            let value = values.own(value);
            Ended::ok(into, values, &value, most)
        })
        .map_err(|error| match error {
            EncodeError::TooLarge => End::TooLarge,
            EncodeError::Refused(refusal) => End::error("TypeError", &refusal.to_string()),
        })
    });
    // Whatever guest code returned, a limit it reached on the way is the outcome.
    let finish = control.finish();
    watchdog::forget(running);
    let finish = finish?;
    let ended = match written {
        _ if finish.is_early() => Ended::other(&mut body, running.no_result(&finish)),
        Ok(ended) => ended,
        Err(End::Error(error)) => Ended::other(&mut body, Outcome::Error(error.as_text())),
        Err(End::TooLarge) => {
            Ended::other(&mut body, Outcome::Limit(isotape_protocol::Limit::Value))
        }
        Err(End::Stopped) => {
            unreachable!("whoever stops a program says why first")
        }
    };
    running.complete(ended, &finish);
    Some(body)
}

/// `place` is where the program would have found them.
pub(crate) fn unmappable(place: &str, error: &io::Error) -> String {
    format!(
        "The system could not give the program the shared bytes in {place}: {error}. Too many of them \
         may be in use at once."
    )
}

/// Why there is no value.
pub(crate) enum End {
    Error(GuestError),
    /// The result takes more than the limit for values.
    TooLarge,
    /// The program was told to stop; `Control` knows why.
    Stopped,
}

impl End {
    pub(crate) fn error(name: &str, message: &str) -> Self {
        Self::Error(GuestError::ours(name, message.into()))
    }
}

/// Runs the program until its result is there.
fn result<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    program: &Program,
    arguments: &[v8::Local<'s, v8::Value>],
    control: &Control,
) -> Result<v8::Local<'s, v8::Value>, End> {
    let (module, evaluated) = begin(scope, &program.code, "main.js")?;
    let export = settle(scope, evaluated, control, Some(module))?;
    let result = {
        v8::tc_scope!(let caught, scope);
        match export.try_cast::<v8::Function>() {
            Err(_) => export,
            Ok(function) => {
                let undefined = v8::undefined(caught).into();
                match function.call(caught, undefined, arguments) {
                    Some(result) => result,
                    None => return Err(why(caught)),
                }
            }
        }
    };
    settle(scope, result, control, None)
}

/// Loads the main module and all it imports, and calls it. Also gives what V8 returned, for [`settle`]:
/// a promise if there is an `await` at the top. `name` stands for the module in stack traces.
pub(crate) fn begin<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    code: &Text,
    name: &str,
) -> Result<(v8::Local<'s, v8::Module>, v8::Local<'s, v8::Value>), End> {
    let module = modules::load_main(scope, code, name)?;
    modules::instantiate(scope, module)?;
    v8::tc_scope!(let caught, scope);
    match module.evaluate(caught) {
        Some(evaluated) => Ok((module, evaluated)),
        None => Err(why(caught)),
    }
}

/// What the program exports now.
fn export<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    program: v8::Local<'s, v8::Module>,
) -> Result<v8::Local<'s, v8::Value>, End> {
    v8::tc_scope!(let caught, scope);
    let namespace = program.get_module_namespace().cast::<v8::Object>();
    let key = v8::String::new(caught, "default").expect("short");
    if namespace.has_own_property(caught, key.into()) == Some(false) {
        return Err(End::error(
            "SyntaxError",
            "The program has no default export. Export the function to call, or the result: \
             `export default …`.",
        ));
    }
    namespace.get(caught, key.into()).ok_or_else(|| why(caught))
}

/// Runs the program's jobs, timers and answers until `value`, if it is a promise, is settled, and
/// returns what it is settled with. If `value` says when the module `program` is evaluated, returns what
/// the module exports then.
pub(crate) fn settle<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
    control: &Control,
    program: Option<v8::Local<'s, v8::Module>>,
) -> Result<v8::Local<'s, v8::Value>, End> {
    let promise = value.try_cast::<v8::Promise>().ok();
    if let Some(promise) = promise {
        // We look at how it ends ourselves.
        promise.mark_as_handled();
    }
    let mut exported = None;
    loop {
        run_jobs(scope, control)?;
        if let Some(program) = program
            && exported.is_none()
            && promise.is_some_and(|it| it.state() == v8::PromiseState::Fulfilled)
        {
            // Once, and before a handler of rejections runs: it could change what is exported. A promise
            // there is waited for next, and is not one that nobody handles.
            let export = export(scope, program);
            if let Ok(Ok(promise)) = export.as_ref().map(|it| it.try_cast::<v8::Promise>()) {
                promise.mark_as_handled();
            }
            exported = Some(export);
        }
        // A handler may have left new jobs and new rejections.
        if tell_rejections(scope)? {
            continue;
        }
        let Some(promise) = promise else {
            return Ok(value);
        };
        match promise.state() {
            v8::PromiseState::Fulfilled => {
                return exported.unwrap_or_else(|| Ok(promise.result(scope)));
            }
            v8::PromiseState::Rejected => return Err(rejection(scope, promise)),
            v8::PromiseState::Pending => next_turn(scope, control)?,
        }
    }
}

fn state<'a>(scope: &'a v8::PinScope<'_, '_>) -> Option<&'a RefCell<RunState>> {
    scope.get_slot::<RefCell<RunState>>()
}

/// Runs promise jobs until none are left.
fn run_jobs(scope: &mut v8::PinScope<'_, '_>, control: &Control) -> Result<(), End> {
    // V8 swallows a termination in the jobs, and in a getter `then` before them. So ask who stopped it.
    if !control.is_stopped() {
        scope.perform_microtask_checkpoint();
    }
    match control.is_stopped() {
        true => Err(End::Stopped),
        false => Ok(()),
    }
}

/// Tells the program's handler of rejections nobody handled. Without a handler the first of them is the
/// end. False if there was nothing to tell.
fn tell_rejections(scope: &mut v8::PinScope<'_, '_>) -> Result<bool, End> {
    let rejected = scope
        .get_slot::<Rejected>()
        .map(Rejected::take)
        .unwrap_or_default();
    let mut called = false;
    for promise in rejected {
        v8::scope!(let scope, scope);
        let promise = v8::Local::new(scope, promise);
        if promise.has_handler() {
            continue;
        }
        // Looked up each time: a handler may have set another one.
        let Some(handler) = Handler::UnhandledRejection.get(scope) else {
            return Err(rejection(scope, promise));
        };
        called = true;
        v8::tc_scope!(let caught, scope);
        let arguments = [promise.result(caught), promise.into()];
        let undefined = v8::undefined(caught);
        if handler.call(caught, undefined.into(), &arguments).is_none() {
            return Err(why(caught));
        }
    }
    Ok(called)
}

/// Gives the program one thing it waits for: an answer, or a timer that is due. Sleeps until there
/// is one.
fn next_turn(scope: &mut v8::PinScope<'_, '_>, control: &Control) -> Result<(), End> {
    // Answers that came together are given one after the other. Then one timer has its turn, and then
    // the answers that came meanwhile. So neither can hold up the other for ever.
    if host::give_next(scope)? {
        return Ok(());
    }
    let due = if call_due_timer(scope)? {
        Some(Instant::now())
    } else {
        state(scope).and_then(|state| state.borrow().timers.next_due())
    };
    if due.is_none() && !host::expects_answers(scope) {
        return Err(End::error(
            "Error",
            "The program waits for a promise that nothing can settle: no timer and no host call \
             is pending. (Atomics.waitAsync does not work yet.)",
        ));
    }
    match control.wait(due) {
        News::Stopped => Err(End::Stopped),
        News::Due => Ok(()),
        News::Answers(answers) => {
            host::arrive(scope, answers);
            Ok(())
        }
    }
}

/// False if no timer is due.
fn call_due_timer(scope: &mut v8::PinScope<'_, '_>) -> Result<bool, End> {
    let callback = state(scope).and_then(|state| {
        let RunState { timers, clock, .. } = &mut *state.borrow_mut();
        let now = Instant::now();
        timers.take_due(now, |every| clock.due(now, every))
    });
    let Some(callback) = callback else {
        return Ok(false);
    };
    // Without a scope of its own, what the callback returns would stay until the run ends.
    v8::scope!(let scope, scope);
    v8::tc_scope!(let caught, scope);
    let function = v8::Local::new(caught, callback.function);
    let mut arguments = Vec::new();
    if let Some(list) = callback.arguments {
        let list = v8::Local::new(caught, list);
        for index in 0..list.length() {
            let argument = list.get_index(caught, index);
            arguments.push(argument.expect("a list V8 made has all its elements"));
        }
    }
    let undefined = v8::undefined(caught);
    match function.call(caught, undefined.into(), &arguments) {
        Some(_) => Ok(true),
        None => Err(why(caught)),
    }
}

/// Why a call into V8 returned nothing: an exception, or a termination.
pub(crate) fn why(caught: &mut v8::PinnedRef<'_, v8::TryCatch<v8::HandleScope>>) -> End {
    if caught.has_terminated() {
        return End::Stopped;
    }
    match (caught.exception(), caught.message()) {
        (Some(thrown), Some(message)) => {
            // V8 caught it at the last `throw`. An error itself knows where it was made.
            let message = match thrown.is_native_error() {
                true => v8::Exception::create_message(caught, thrown),
                false => message,
            };
            End::Error(guest_error::read(caught, thrown, message))
        }
        _ => End::Stopped,
    }
}

fn rejection(scope: &v8::PinScope<'_, '_>, promise: v8::Local<v8::Promise>) -> End {
    End::Error(uncaught(scope, promise.result(scope)))
}

/// What the service hears of an exception that nobody caught, when the call it left is over.
pub(crate) fn uncaught(scope: &v8::PinScope<'_, '_>, thrown: v8::Local<v8::Value>) -> GuestError {
    let message = v8::Exception::create_message(scope, thrown);
    guest_error::read(scope, thrown, message)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::hint::black_box;
    use std::sync::mpsc;

    use super::*;
    use crate::allocator::Budget;
    use crate::codec::Maker;
    use crate::shared_bytes::{self, SharedBytes, SharedBytesById};
    use crate::{Limits, sys};

    struct Line(mpsc::Sender<&'static str>);

    impl Outlet for Line {
        fn call(&self, _: u32, _: &mut Vec<u8>) {
            unreachable!("nothing runs");
        }
        fn leaving(&self) {
            // The stack can be full once more after the report. Then this comes again, and the test
            // has gone on.
            _ = self.0.send("leaving");
        }
        fn worn_out(&self) {
            self.0.send("worn out").unwrap();
        }
        fn ended(&self, _: Vec<u8>) {
            self.0.send("ended").unwrap();
        }
        fn broken(&self, _: Violation) -> ! {
            unreachable!("nothing runs");
        }
    }

    fn lose_with(stack_left: usize) {
        if sys::stack_left() < stack_left {
            isolate::lose_this_thread("this is a test");
        }
        lose_with(black_box(stack_left));
        // So that the call is not the last thing here and needs a frame of its own.
        black_box(());
    }

    fn running() -> (Arc<Running>, mpsc::Receiver<&'static str>) {
        let (said, hears) = mpsc::channel();
        let limits = Limits::default();
        let running = Arc::new(Running {
            control: Control::new(limits.wall_time, limits.cpu_time, Account::default()),
            output: SharedOutput::new(0),
            claim: heap::Claim::new(limits.heap_bytes).unwrap(),
            outlet: Box::new(Line(said)),
            is_setup: false,
        });
        (running, hears)
    }

    /// V8 can run out of memory deep inside functions that call themselves. What is left of the
    /// stack must not decide whether the other programs live.
    #[test]
    fn a_thread_can_be_lost_with_hardly_any_stack_left() {
        if !is_alone("run::tests::a_thread_can_be_lost_with_hardly_any_stack_left") {
            return;
        }
        for stack_left in (0..2000).step_by(16).chain((2000..8000).step_by(200)) {
            let hears = on_a_thread(move |_| lose_with(stack_left));
            assert_eq!(hears.recv(), Ok("leaving"), "{stack_left}");
            assert_eq!(hears.recv(), Ok("ended"), "{stack_left}");
        }
    }

    /// `Intl.ListFormat` copies a list so, one small block for each text, and never looks whether it
    /// should stop. With a ceiling for large blocks only, a heap of 64 MiB was enough to take 4 GB.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn small_blocks_have_a_ceiling_too() {
        if !is_alone("run::tests::small_blocks_have_a_ceiling_too") {
            return;
        }
        for size in [100, 4000] {
            let hears = on_a_thread(move |running| {
                let _owner = malloc::Owner::enter(running.control.memory.clone());
                for _ in 0..(700 << 20) / size {
                    take(size);
                }
            });
            // If the loop came to its end, there is nobody left to say anything.
            assert_eq!(hears.recv(), Ok("leaving"), "{size}");
            assert_eq!(hears.recv(), Ok("ended"), "{size}");
        }
    }

    /// Runs `body` in an isolate whose account has 6 MiB left.
    fn with_6_mib_left<R: Send + 'static>(
        body: impl FnOnce(&mut v8::PinScope<'_, '_>, &Control) -> R + Send + 'static,
    ) -> R {
        let (sender, receiver) = mpsc::channel();
        on_a_thread(move |running| {
            let mut isolate = RunIsolate::new(&Program::new(""), running.clone());
            take(250 << 20);
            v8::scope!(let scope, &mut isolate.isolate);
            let context = counts::context(scope);
            let scope = &mut v8::ContextScope::new(scope, context);
            sender.send(body(scope, &running.control)).unwrap();
        });
        receiver.recv().unwrap()
    }

    /// Memory of the program on this thread, until the process ends.
    fn take(bytes: usize) {
        // SAFETY: plain use of `malloc`. Nobody uses the block.
        black_box(unsafe { libc::malloc(bytes) });
    }

    /// The watchdog looks now and then. A run that begins or ends in between must not get past it.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_run_over_its_mark_neither_begins_nor_succeeds() {
        if !is_alone("run::tests::a_run_over_its_mark_neither_begins_nor_succeeds") {
            return;
        }
        let (began, finish) = with_6_mib_left(|scope, control| {
            take(10 << 20);
            let began = control.attach(scope.thread_safe_handle()).is_some();
            (began, control.finish().unwrap())
        });
        // A setup looks only at whether its end was early: it must not store what has not run.
        assert!(!began && finish.is_early());
        let (run, _) = running();
        assert!(matches!(run.no_result(&finish), Outcome::InputTooLarge));
        let (began, finish) = with_6_mib_left(|scope, control| {
            let began = control.attach(scope.thread_safe_handle()).is_some();
            take(10 << 20);
            (began, control.finish().unwrap())
        });
        let outcome = run.no_result(&finish);
        assert!(began && matches!(outcome, Outcome::Limit(isotape_protocol::Limit::Memory)));
    }

    /// A setup has no input, and the service takes no such answer for one.
    #[test]
    fn what_is_lost_before_it_began_had_an_input_too_large_or_was_a_setup() {
        if !is_alone(
            "run::tests::what_is_lost_before_it_began_had_an_input_too_large_or_was_a_setup",
        ) {
            return;
        }
        struct End(mpsc::Sender<Vec<u8>>);
        impl Outlet for End {
            fn call(&self, _: u32, _: &mut Vec<u8>) {}
            fn leaving(&self) {}
            fn ended(&self, body: Vec<u8>) {
                self.0.send(body).unwrap();
            }
            fn broken(&self, _: Violation) -> ! {
                unreachable!()
            }
        }
        // As on the wire: the limit `memory`, and an input that is too large.
        for (is_setup, outcome) in [(true, &[2, 0][..]), (false, &[4])] {
            let (says_end, end) = mpsc::channel();
            let limits = Limits::default();
            Running::accept(&limits, Account::default(), is_setup, End(says_end))
                .unwrap()
                .lose();
            assert!(end.recv().unwrap().starts_with(outcome), "{is_setup}");
        }
    }

    /// The handles of an input count for the program: 8 MB for the first of these, 16 for the second. All
    /// but one go while it is read. Names of modules are ours, 20 MB here.
    #[test]
    fn what_the_service_sends_leaves_the_program_its_working_memory() {
        if !is_alone("run::tests::what_the_service_sends_leaves_the_program_its_working_memory") {
            return;
        }
        // Lists of 10,000 numbers, and objects with one key as often, so that the heap stays small.
        let list = [&[10, 0x90, 0x4e][..], &[4, 2].repeat(10_000)].concat();
        let object = [&[11, 0x90, 0x4e][..], &[2, b'a', 4, 2].repeat(10_000)].concat();
        for part in [list, object] {
            let input = [&[10, 100][..], &part.repeat(100)].concat();
            assert!(with_6_mib_left(move |scope, control| {
                let value = isotape_protocol::EncodedValue::at(&input, 0);
                let shared_bytes = &SharedBytesById::default();
                let mut maker = Maker {
                    scope,
                    control,
                    shared_bytes,
                };
                value.read(&mut maker).is_ok() && !control.memory.is_over()
            }));
        }
        let modules = [("m".repeat(10_000_000).into(), "".into())];
        assert!(with_6_mib_left(move |scope, control| {
            scope.set_slot(Modules::new(&modules));
            !control.memory.is_over()
        }));
    }

    /// What `pages` counts is tested there; here, that somebody looks at it when a program is gone.
    #[test]
    fn code_that_stays_wears_the_process_out() {
        if !is_alone("run::tests::code_that_stays_wears_the_process_out") {
            return;
        }
        let filled = on_a_thread(|_| {
            let _pages = pages::Owner::enter(Budget::new(0));
            pages::reserved_for_code(0x50 << 36, 65 << 20);
        });
        // Until its thread has let go of everything.
        assert_eq!(filled.iter().count(), 0);
        let (said, hears) = mpsc::channel();
        start(Program::new("export default 1"), Line(said)).unwrap();
        assert_eq!(hears.iter().collect::<Vec<_>>(), ["ended", "worn out"]);
    }

    /// The system lends their pages, so they are no working memory of the program, also when it writes to all of
    /// them. A copy it makes stands in one account, that of its `ArrayBuffer`s.
    #[test]
    fn shared_bytes_and_copies_of_them_are_no_working_memory() {
        if !is_alone("run::tests::shared_bytes_and_copies_of_them_are_no_working_memory") {
            return;
        }
        let bytes = SharedBytes::new(&vec![1; 64 << 20]).unwrap();
        assert!(with_6_mib_left(move |scope, control| {
            let array = shared_bytes::view(scope, &bytes).unwrap().unwrap();
            let name = v8::String::new(scope, "shared").unwrap();
            let global = scope.get_current_context().global(scope);
            global.set(scope, name.into(), array.into());
            let source = "shared.fill(2); globalThis.copy = shared.slice(); copy[copy.length - 1]";
            let source = v8::String::new(scope, source).unwrap();
            let name = v8::String::empty(scope).into();
            let origin =
                v8::ScriptOrigin::new(scope, name, 0, 0, false, 0, None, false, false, false, None);
            let script = counts::script(scope, source, &origin).unwrap();
            let last = script.run(scope).unwrap();
            last.uint32_value(scope) == Some(2) && !control.memory.is_over()
        }));
    }

    /// What `valueBytes` lets through fits: every element costs 40 bytes there and one handle here.
    #[test]
    fn a_long_result_takes_one_handle_for_each_element() {
        if !is_alone("run::tests::a_long_result_takes_one_handle_for_each_element") {
            return;
        }
        const LENGTH: i32 = 600_000;
        let mut message = Vec::with_capacity(LENGTH as usize + 100);
        assert!(with_6_mib_left(move |scope, control| {
            // Elements that are `undefined` are looked at once more: they could be holes.
            let list = v8::Array::new(scope, LENGTH);
            let undefined = v8::undefined(scope).into();
            for index in 0..LENGTH as u32 {
                v8::scope!(let scope, scope);
                list.set_index(scope, index, undefined).unwrap();
            }
            let written = codec::walk(scope, control, |values| {
                let value = values.own(list.into());
                isotape_protocol::write_value(&mut message, values, &value, u32::MAX).is_ok()
            });
            written && !control.memory.is_over()
        }));
    }

    /// Whether this is a process for the test `name` alone, a path from the root of the crate. If not, runs it
    /// in one: nothing begins any more in a process that has lost a thread or is worn out, and other tests of
    /// this one want to run programs.
    pub(crate) fn is_alone(name: &str) -> bool {
        const ALONE: &str = "ISOTAPE_TEST_ALONE";
        if std::env::var_os(ALONE).is_some() {
            engine::start(engine::abort);
            return true;
        }
        let ended = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env(ALONE, "1")
            .output()
            .unwrap();
        assert!(ended.status.success(), "{ended:?}");
        let said = String::from_utf8_lossy(&ended.stdout).into_owned();
        assert!(said.contains("1 passed"), "{said}");
        false
    }

    /// Runs `body` where a program would run. What is said of the run can be heard.
    fn on_a_thread(
        body: impl FnOnce(&Arc<Running>) + Send + 'static,
    ) -> mpsc::Receiver<&'static str> {
        let (running, hears) = running();
        threads::run(Box::new(move || {
            isolate::guarded(&running, || body(&running));
        }))
        .unwrap();
        hears
    }

    /// The isolate is taken down after the end was reported, and V8 may fail there too. No program is
    /// known that makes it, so the test does it in its place.
    #[test]
    fn a_thread_lost_after_the_end_says_that_the_process_must_go_and_no_second_end() {
        if !is_alone(
            "run::tests::a_thread_lost_after_the_end_says_that_the_process_must_go_and_no_second_end",
        ) {
            return;
        }
        let (running, hears) = running();
        let ours = running.clone();
        threads::run(Box::new(move || {
            isolate::guarded(&running, || {
                running.control.finish().unwrap();
                running.say_end(Vec::new());
                isolate::lose_this_thread("this is a test");
            });
        }))
        .unwrap();
        assert_eq!(hears.recv(), Ok("ended"));
        assert_eq!(hears.recv(), Ok("leaving"));
        // The thread that reports lets go of the run when it has said everything. The lost one keeps two
        // for ever: its own and that for V8's handlers.
        while Arc::strong_count(&ours) > 3 {
            std::thread::yield_now();
        }
        assert_eq!(hears.try_recv(), Err(mpsc::TryRecvError::Empty));
    }
}
