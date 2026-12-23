//! One program from start to outcome, on the thread of its isolate.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use isotape_protocol::{DecodeError, EncodeError, Ended, Outcome, Usage, Violation};

use crate::codec::{self, Maker, NoRoom};
use crate::control::{Control, Finish, News, Stop};
use crate::isolate::{self, RunIsolate};
use crate::limits::Limits;
use crate::modules::{self, Modules};
use crate::ops::{self, Rejected, SharedOutput};
use crate::outcome::GuestError;
use crate::program::{Answer, Program};
use crate::shared_bytes::SharedBytes;
use crate::snapshot::Snapshot;
use crate::text::Text;
use crate::timers::Timers;
use crate::{Error, engine, guest_error, heap, host, threads, uncounted, watchdog};

/// What the native operations work on. Lives in a slot of the isolate.
pub(crate) struct RunState {
    pub(crate) running: Arc<Running>,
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
    pub(crate) fn new(
        limits: &Limits,
        shared_bytes: HashMap<Arc<str>, SharedBytes>,
        running: Arc<Running>,
        started: Instant,
    ) -> Self {
        Self {
            running,
            started,
            time_origin: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default(),
            timers: Timers::new(limits.timers),
            max_timers: limits.timers,
            shared_bytes,
            mapped: HashMap::new(),
        }
    }

    pub(crate) fn output(&self) -> SharedOutput {
        self.running.output.clone()
    }
}

/// Where a run says what the service must know. Its methods are called on threads of the core and
/// must not wait for the service. They must not panic either: that would end the thread that reports
/// lost programs, and nobody would hear of the next one.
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
    /// Three kinds of program do this. One fills the heap or the stack inside a single call of V8's
    /// own code, such as `JSON.parse` of a very long text. One asks for an array that is too long
    /// for V8. And one is busy in such calls for longer than [`STOP_GRACE`](crate::STOP_GRACE): a
    /// long one, such as `[].indexOf.call({ length: 2 ** 53 }, 1)`, or a loop of short ones, such as
    /// `while (true) bytes.fill(1)`, since V8 looks for the stop only after many turns of a loop.
    /// Just below the heap limit very short ones can be enough, such as `new Array(3000).fill(1.5)`:
    /// V8 collects garbage so often there. Such a thread may be busy for minutes, and may end.
    ///
    /// The lost thread may hold a lock of V8's for good. So see to it that the process ends before
    /// anything else here, and on a thread that neither uses V8 nor waits for one that does. It may
    /// hold the lock of `malloc` too: do not allocate before that, and have the thread ready.
    fn leaving(&self);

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
    let running = Running::accept(&program.limits, outlet)?;
    let run = Run(running.clone());
    threads::run(Box::new(move || on_thread(running, program)))
        .map_err(|error| Error::System("a thread", error))?;
    Ok(run)
}

/// What others than the run's own thread know of it.
pub(crate) struct Running {
    pub(crate) control: Control,
    output: SharedOutput,
    pub(crate) claim: heap::Claim,
    pub(crate) outlet: Box<dyn Outlet>,
}

impl Running {
    pub(crate) fn accept(limits: &Limits, outlet: impl Outlet) -> Result<Arc<Self>, Error> {
        limits.check()?;
        engine::start(engine::abort);
        watchdog::start().map_err(|error| Error::System("a thread", error))?;
        Ok(Arc::new(Self {
            control: Control::new(limits.wall_time, limits.cpu_time),
            output: SharedOutput::new(limits.output_bytes),
            claim: heap::Claim::new(limits.heap_bytes)?,
            outlet: Box::new(outlet),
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
                Some(_) => no_result(&finish),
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

    fn end(&self, finish: &Finish) {
        let mut body = Vec::with_capacity(SMALL);
        let ended = Ended::other(&mut body, no_result(finish));
        self.complete(ended, finish);
        self.say_end(body);
    }

    pub(crate) fn complete(&self, ended: Ended<'_>, finish: &Finish) {
        let output = self.output.take();
        let nothing = Usage {
            wall_ms: 0.0,
            cpu_ms: 0.0,
        };
        ended.finish(
            &output.stdout,
            &output.stderr,
            output.truncated,
            finish.usage.unwrap_or(nothing),
        );
    }

    pub(crate) fn say_end(&self, body: Vec<u8>) {
        // First: whoever hears of the end may start the next run at once.
        self.claim.release();
        self.outlet.ended(body);
    }
}

/// The outcome of a run that was stopped, or never got as far as its program.
pub(crate) fn no_result(finish: &Finish) -> Outcome<'static> {
    match (finish.stopped, finish.usage) {
        (Some(Stop::Cancelled), _) => Outcome::Cancelled,
        // Only the input was there to fill the memory.
        (_, None) => Outcome::InputTooLarge,
        (Some(Stop::Limit(limit)), Some(_)) => Outcome::Limit(limit.on_the_wire()),
        (None, Some(_)) => unreachable!("a program that ran and was not stopped has a result"),
    }
}

/// Room for the end of most runs, so that it is written without growing.
pub(crate) const SMALL: usize = 512;

/// The whole life of a run. `program` goes before `running`, and with that the outlet: whoever sees the
/// outlet go knows that nothing of the program is left.
fn on_thread(running: Arc<Running>, program: Program) {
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
        let ended = in_isolate(&mut isolate.isolate, &program, &running);
        // Before the isolate goes: that takes a while, and the service need not wait for it.
        if let Some(body) = ended {
            running.say_end(body);
        }
    });
    drop(share);
}

/// The message `ended`. `None` if the run was given up meanwhile.
fn in_isolate(
    isolate: &mut v8::Isolate,
    program: &Program,
    running: &Arc<Running>,
) -> Option<Vec<u8>> {
    let control = &running.control;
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

    scope.set_slot(Modules::new(&program.modules));
    let mut body = Vec::with_capacity(SMALL);
    let input = program.input.value().read(&mut Maker { scope, control });
    let input = match input {
        Ok(input) => Some(input),
        Err(DecodeError::Violation(violation)) => running.outlet.broken(violation),
        Err(DecodeError::Sink(NoRoom::UnknownBytes)) => {
            running.outlet.broken(Violation::UnknownObject)
        }
        Err(DecodeError::Sink(NoRoom::Heap | NoRoom::Buffers)) => None,
    };
    let arguments = input.and_then(|input| Some((input, host::install(scope, program, running)?)));
    let started = arguments.and_then(|arguments| Some((arguments, control.attach(handle)?)));
    let Some(((input, host), started)) = started else {
        let finish = control.finish()?;
        running.complete(Ended::other(&mut body, no_result(&finish)), &finish);
        return Some(body);
    };

    watchdog::add(running, started);
    scope.set_slot(RefCell::new(RunState::new(
        &program.limits,
        program.shared_bytes.clone(),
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
    let ended = match (finish.stopped, written) {
        (Some(_), _) => Ended::other(&mut body, no_result(&finish)),
        (None, Ok(ended)) => ended,
        (None, Err(End::Error(error))) => Ended::other(&mut body, Outcome::Error(error.as_text())),
        (None, Err(End::TooLarge)) => {
            Ended::other(&mut body, Outcome::Limit(isotape_protocol::Limit::Value))
        }
        (None, Err(End::Stopped)) => {
            unreachable!("whoever stops a program says why first")
        }
    };
    running.complete(ended, &finish);
    Some(body)
}

/// Why there is no value.
pub(crate) enum End {
    Error(GuestError),
    /// The result takes more than the limit for values.
    TooLarge,
    /// A limit stopped the program; `Control` knows which.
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
    let module = evaluate(scope, &program.code, "main.js", control)?;
    let result = {
        v8::tc_scope!(let caught, scope);
        let namespace = module.get_module_namespace().cast::<v8::Object>();
        let key = v8::String::new(caught, "default").expect("short");
        if namespace.has_own_property(caught, key.into()) == Some(false) {
            return Err(End::error(
                "SyntaxError",
                "The program has no default export. Export the function to call, or the result: \
                 `export default …`.",
            ));
        }
        let Some(export) = namespace.get(caught, key.into()) else {
            return Err(why(caught));
        };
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
    settle(scope, result, control)
}

/// Runs the main module and all it imports, and waits until it is done. `name` stands for it in stack
/// traces.
pub(crate) fn evaluate<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    code: &Text,
    name: &str,
    control: &Control,
) -> Result<v8::Local<'s, v8::Module>, End> {
    let module = modules::load_main(scope, code, name)?;
    modules::instantiate(scope, module)?;
    let evaluated = {
        v8::tc_scope!(let caught, scope);
        match module.evaluate(caught) {
            Some(evaluated) => evaluated,
            None => return Err(why(caught)),
        }
    };
    settle(scope, evaluated, control)?;
    Ok(module)
}

/// Runs the program's jobs, timers and answers until `value`, if it is a promise, is settled.
fn settle<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
    control: &Control,
) -> Result<v8::Local<'s, v8::Value>, End> {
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
            v8::PromiseState::Rejected => return Err(rejection(scope, promise)),
            v8::PromiseState::Pending => next_turn(scope, control)?,
        }
    }
}

fn state<'a>(scope: &'a v8::PinScope<'_, '_>) -> Option<&'a RefCell<RunState>> {
    scope.get_slot::<RefCell<RunState>>()
}

/// Runs promise jobs until none are left, then looks for rejections nobody handled.
fn run_jobs(scope: &mut v8::PinScope<'_, '_>, control: &Control) -> Result<(), End> {
    // V8 swallows a termination in the jobs, and in a getter `then` before them. So ask who stopped it.
    if !control.is_stopped() {
        scope.perform_microtask_checkpoint();
    }
    if control.is_stopped() {
        return Err(End::Stopped);
    }
    let rejected = scope
        .get_slot::<Rejected>()
        .map(Rejected::take)
        .unwrap_or_default();
    v8::scope!(let scope, scope);
    for promise in rejected {
        let promise = v8::Local::new(scope, promise);
        if !promise.has_handler() {
            return Err(rejection(scope, promise));
        }
    }
    Ok(())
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
    let callback =
        state(scope).and_then(|state| state.borrow_mut().timers.take_due(Instant::now()));
    let Some(callback) = callback else {
        return Ok(false);
    };
    // Without a scope of its own, what the callback returns would stay until the run ends.
    v8::scope!(let scope, scope);
    v8::tc_scope!(let caught, scope);
    let callback = v8::Local::new(caught, callback);
    let undefined = v8::undefined(caught);
    match callback.call(caught, undefined.into(), &[]) {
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
    let reason = promise.result(scope);
    let message = v8::Exception::create_message(scope, reason);
    End::Error(guest_error::read(scope, reason, message))
}

#[cfg(test)]
mod tests {
    use std::hint::black_box;
    use std::sync::mpsc;

    use super::*;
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

    /// V8 can run out of memory deep inside functions that call themselves. What is left of the
    /// stack must not decide whether the other programs live.
    #[test]
    fn a_thread_can_be_lost_with_hardly_any_stack_left() {
        const ALONE: &str = "ISOTAPE_TEST_ALONE";
        if std::env::var_os(ALONE).is_none() {
            // In a process of its own: nothing begins any more in one that has lost a thread, and
            // other tests of this file's process want to run programs.
            let name = "run::tests::a_thread_can_be_lost_with_hardly_any_stack_left";
            let mut alone = std::process::Command::new(std::env::current_exe().unwrap());
            let ended = alone
                .args(["--exact", name])
                .env(ALONE, "1")
                .output()
                .unwrap();
            assert!(ended.status.success(), "{ended:?}");
            let said = String::from_utf8_lossy(&ended.stdout).into_owned();
            assert!(said.contains("1 passed"), "{said}");
            return;
        }
        engine::start(engine::abort);
        for stack_left in (0..2000).step_by(16).chain((2000..8000).step_by(200)) {
            let (said, hears) = mpsc::channel();
            let limits = Limits::default();
            let running = Arc::new(Running {
                control: Control::new(limits.wall_time, limits.cpu_time),
                output: SharedOutput::new(0),
                claim: heap::Claim::new(limits.heap_bytes).unwrap(),
                outlet: Box::new(Line(said)),
            });
            threads::run(Box::new(move || {
                isolate::guarded(&running, || lose_with(stack_left));
            }))
            .unwrap();
            assert_eq!(hears.recv(), Ok("leaving"), "{stack_left}");
            assert_eq!(hears.recv(), Ok("ended"), "{stack_left}");
        }
    }
}
