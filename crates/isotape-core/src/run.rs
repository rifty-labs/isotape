//! One program from start to outcome, on the thread of its isolate.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use isotape_protocol::{DecodeError, EncodeError, Ended, Outcome, Violation};

use crate::clock::{self, Clock};
use crate::codec::{self, NoRoom};
use crate::control::{Control, Finish, GivenUp, Grace, Late, News, Stop};
use crate::heap::{self, Held, Refused, Room, Share};
use crate::isolate::{self, RunIsolate};
use crate::kept_text::{Base, KeptText};
use crate::limits::Limits;
use crate::lost::Lost;
use crate::malloc::{self, Account};
use crate::modules::{self, Modules};
use crate::ops::{self, Handler, Rejected};
use crate::outcome::GuestError;
use crate::output::SharedOutput;
use crate::process::{Part, Place};
use crate::program::{Answer, Answered, Program};
use crate::shapes::Shapes;
use crate::snapshot::Snapshot;
use crate::spare::{self, Job, Reserved, Spare};
use crate::timers::{Callback, Timers};
use crate::{
    Error, counts, engine, guest_error, host, json, kept_pages, pages, threads, wasm, watchdog,
};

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
/// must not wait for the service, but for [`Self::reads`]. They must not panic either, unless that ends the process: it could
/// end the thread that reports lost programs or the one that watches the time, and no other run
/// would have a limit of time any more.
pub trait Outlet: Send + Sync + 'static {
    /// The program calls a host function. `body` is a complete message `call`, and `call` the id in
    /// it. Give the answer with [`Run::answer`]. What is left in `body` is of no use to anybody,
    /// but its memory is used again. The message may be held back until [`Self::waits`] or
    /// [`Self::ended`], so that calls made together go out together.
    fn call(&self, call: u32, body: &mut Vec<u8>);

    /// The program can do nothing more until an answer comes or a timer is due. What [`Self::call`]
    /// held back has to go out now: the program may wait for its answer.
    fn waits(&self) {}

    /// Comes after [`Self::waits`], when nothing is there for the program yet and a call has no answer: whether [`Self::reads`] is to come next. That saves the
    /// wake-up from the thread that would read the answers otherwise. If not, the program sleeps until [`Run::answer`] or `until`.
    /// Is called under a lock of the run, so it must not wait. Its memory is counted by nobody.
    fn takes_over(&self, until: Option<Instant>) -> bool {
        let _ = until;
        false
    }

    /// Follows a [`Self::takes_over`] that was true, on the thread of the program. Waits for answers and puts them into `answers`.
    /// Returns once there are some, at `until`, which may be over, after a [`Self::ring`], or earlier. Its memory is counted by
    /// nobody, but its processor time is the program's.
    fn reads(&self, until: Option<Instant>, answers: &mut VecDeque<Answered>) {
        let _ = (until, answers);
    }

    /// There is something else for the program: its [`Self::reads`] has to return soon, or the next one if it was about to. Is called
    /// under a lock of the run: it must neither wait nor take memory.
    fn ring(&self) {}

    /// The program was given an answer that [took](Answered::bytes) `bytes` until now. An answer waits here for as
    /// long as the program computes, and no [limit](crate::Limits) counts it. So whoever answers should
    /// not send much more before this is said.
    fn taken(&self, bytes: u32) {
        let _ = bytes;
    }

    /// The program does not stop, or V8 cannot go on with it. Its thread and its memory are lost
    /// until the process ends, so **the process has to end soon**. Until then the other runs go
    /// on, and those that start end as "not begun". Comes before the `ended` of such a program or
    /// after it, and can come more than once, also for one program, and with another `why` then. The
    /// first is why the process ends.
    ///
    /// Four kinds of program do this. One fills the heap or the stack inside a single call of V8's
    /// own code, such as `JSON.parse` of a very long text. One takes more than 512 MiB
    /// [outside the heap](crate::Limits::heap_bytes) in such a call, or any more once it was told to stop
    /// and all programs together hold 3 GiB; in small pieces 64 MiB later. One asks for an array that is too
    /// long for V8. And one is busy in such calls after it was told to stop, for 0.9 seconds of
    /// processor time without full collections of garbage, or for
    /// [`LOST_AFTER`](crate::LOST_AFTER), or [`STOP_GRACE`](crate::STOP_GRACE) if it runs
    /// [`among_strangers`](Program::among_strangers): a long one, such as
    /// `[].indexOf.call({ length: 2 ** 53 }, 1)`, or a loop of short ones, such as
    /// `while (true) bytes.fill(1)`, since V8 looks for the stop only after many turns of a loop. In
    /// WebAssembly it is `memory.fill` of many megabytes, or `memory.grow` that is refused each time.
    /// Just below the heap limit very short ones can be enough, such as `new Array(3000).fill(1.5)`:
    /// V8 collects garbage so often there. Such a thread may be busy for minutes, and may end.
    ///
    /// It also comes for a run that has not begun, if V8 finds no room for its isolate. That run ends as "not begun", or
    /// as "input too large" if its [`Snapshot`] was being loaded.
    /// With [`Lost::UnknownOwner`] no program is lost. Then it comes instead of [`worn_out`](Self::worn_out), which would have
    /// nobody to name, and the process has to end all the same.
    ///
    /// The lost thread may hold a lock of V8's for good. So see to it that the process ends before
    /// anything else here, and on a thread that neither uses V8 nor waits for one that does. In a
    /// build that does not count what V8 takes from `malloc`, it may hold the lock of that too: do not
    /// allocate before that, and have the thread ready.
    fn leaving(&self, why: Lost);

    /// Programs that are gone have left too much in V8 that it never gives back, so the process
    /// has to be replaced: start nothing more in it. No program is lost: those that run go on for as long as they
    /// need, also the one this comes for. One that was started just before or is started all the same runs too, or
    /// ends as "not begun". Without a deadline, unlike [`leaving`](Self::leaving), which can still come after it.
    /// What there is of this kind: the types that WebAssembly modules define, the code V8 makes for calls from
    /// WebAssembly to JavaScript, and tables in its working memory, such as those of `Intl` and of the functions
    /// that modules import.
    ///
    /// One kind is no leftover of programs: V8's table of the functions of WebAssembly. Then one that runs has found no room there because of
    /// others, and `by` is who has more of it than all others together: what its programs have, what is kept for what they are making, and what
    /// they have opened beyond what they needed. Or V8 has far more of it open than programs need, and only the last of these counts. If nobody has
    /// more than all others, `by` is 0.
    ///
    /// Can come after `ended`: how much is left shows only when the isolate is gone. And more than once, if there
    /// is too much of more than one kind.
    ///
    /// `by`: the [`tenant`](Program::tenant) whose programs have left the most of that kind, all together. Not always
    /// that of the last program: a tenant can see to it that somebody else brings the last bit. If the most is from a time
    /// when no program ran, `leaving` comes instead.
    ///
    /// Also comes because of the [memory of the process](crate::bound_process): among strangers when it is not far to the bound,
    /// and in any case before all programs have to stop. And when half of the 16 GiB of addresses are taken that V8 has for its own
    /// blocks and for buffers of up to 960 KiB: it gives back only those of its own large blocks. Nobody knows then whose doing it is, and `by` is 0.
    fn worn_out(&self, by: u32);

    /// Comes once. `body` is a complete message `ended`. None of the program runs any more, or it did
    /// not stop within [`STOP_GRACE`](crate::STOP_GRACE). Then [`leaving`](Self::leaving) may follow,
    /// and [`call`](Self::call), [`waits`](Self::waits) and [`taken`](Self::taken) from its thread: ignore
    /// these three. Its share of the heap may be given to the next run.
    fn ended(&self, body: Vec<u8>);

    /// The thread is back after the end was said, and the program holds nothing more. Either it had not stopped then and has now. Or
    /// it held 16 MiB or more, and giving that back takes a while. Or it had come to its result, and its thread has made the compiled
    /// forms for the next runs, see [`KeptText`](crate::KeptText): then up to 16 MiB can still be on their way out.
    /// Never for one that was lost, and only if the message `ended` says that the thread goes on. Can come before
    /// [`ended`](Self::ended) is called or has returned.
    fn back(&self) {}

    /// Comes in place of [`ended`](Self::ended) if this is the last message of the run: `back` does not follow.
    ///
    /// `part`: what the run may take of the [memory of the process](crate::bound_process). Until you drop it, its messages count as memory
    /// of this run. Those can be large, and a short one can have a lot of memory too: that of a `Vec` is its capacity. So keep the part
    /// until the last message has left the process and its memory is free. After that drop it soon: the next run has a part of its own.
    ///
    /// If you do not write this method, the part is dropped before the message. The end of a run whose thread is lost while it is at
    /// work comes with `ended`: the process has to end then, and its part goes to nobody.
    ///
    /// ```
    /// use std::sync::mpsc;
    ///
    /// use isotape_core::{Lost, Outlet, Part, Program};
    ///
    /// /// Gives the messages to the thread that writes, and the part with the last one.
    /// struct Line(mpsc::Sender<(Vec<u8>, Option<Part>)>);
    ///
    /// impl Outlet for Line {
    ///     fn ended(&self, body: Vec<u8>) {
    ///         self.0.send((body, None)).unwrap();
    ///     }
    ///     fn ended_with(&self, body: Vec<u8>, part: Part) {
    ///         self.0.send((body, Some(part))).unwrap();
    ///     }
    ///     // Can come before the end. Then the writer has to keep the part until both are out.
    ///     fn back_with(&self, part: Part) {
    ///         self.0.send((Vec::new(), Some(part))).unwrap();
    ///     }
    /// #   fn call(&self, _: u32, _: &mut Vec<u8>) {}
    /// #   fn leaving(&self, _: Lost) {}
    /// #   fn worn_out(&self, _: u32) {}
    /// #   fn broken(&self, _: isotape_protocol::Violation) -> ! { panic!() }
    /// }
    ///
    /// let (writer, messages) = mpsc::channel();
    /// isotape_core::start(Program::new("export default 'x'.repeat(1e6)"), Line(writer))?;
    /// let (body, part) = messages.recv()?;
    /// assert!(body.len() > 1_000_000);
    /// // Here `body` is written to the pipe. After that:
    /// drop(body);
    /// drop(part);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    fn ended_with(&self, body: Vec<u8>, part: Part) {
        drop(part);
        self.ended(body);
    }

    /// Comes in place of [`back`](Self::back). It can come before [`ended`](Self::ended) is called or has returned: then keep `part` until
    /// that message is out too. For the rest see [`ended_with`](Self::ended_with).
    fn back_with(&self, part: Part) {
        drop(part);
        self.back();
    }

    /// The input or an answer is not what the protocol says. That is a bug in the service, not of
    /// the program, so there is no outcome for it.
    fn broken(&self, violation: Violation) -> !;
}

/// A run that was started. Dropping it changes nothing.
pub struct Run(pub(crate) Arc<Running>);

impl Run {
    /// Answers the host call `call`, once. Goes nowhere if the run is over. Its memory is counted by nobody.
    pub fn answer(&self, call: u32, answer: Answer) {
        let bytes = 0;
        self.answer_all([Answered {
            call,
            answer,
            bytes,
        }]);
    }

    /// Answers several host calls, and wakes the program once for all of them.
    ///
    /// Reads `answers` under a lock of the run. So its iterator must not wait for anything, and must not
    /// use this [`Run`], or neither ever goes on. The one thread that watches the limits of all programs in
    /// the process may need that lock too.
    pub fn answer_all(&self, answers: impl IntoIterator<Item = Answered>) {
        self.0.control.answer(answers);
    }

    /// Stops the program. Its outcome is "cancelled", unless it had another one before.
    pub fn cancel(&self) {
        self.0.control.stop(Stop::Cancelled);
        heap::wake();
    }
}

/// Starts `program` in a fresh isolate, on a thread that runs nothing else meanwhile, and returns.
/// What comes of it goes to `outlet`, maybe before this returns.
///
/// If the heap of the process is still taken by runs that had ended before, the new one waits for it, and
/// also as long as the thread of such a run is not back: at most [`LOST_AFTER`](crate::LOST_AFTER) less
/// [`STOP_GRACE`](crate::STOP_GRACE). Then it begins, or ends as "not begun". Its times start after that.
/// Nobody waits for the thread of a program [`among_strangers`](Program::among_strangers).
/// But whoever an ended run belongs to, the new one waits for a compiled form that is being made from it. That has no
/// limit of time, but little to do, see [`KeptText`](crate::KeptText).
///
/// It never waits for a program that goes on. Some hold more than their limits because they waste addresses, see
/// [`Limits::heap_bytes`](crate::Limits::heap_bytes). If they leave too little, or no free piece as large as
/// the limit of the new one (1 GiB if that is less) and 256 KiB more, that one ends as "no room", with nothing of it begun. It is given a moment before that, a quarter of a second, if some of what is taken may be memory
/// that V8 has yet to give back.
///
/// It does not wait for limits either: if those of the programs that run leave too little for its own, that is
/// [`Error::NoHeapLeft`] at once. What the state of a snapshot wastes counts there like a part of the limit.
///
/// An error means that nothing has started and `outlet` will not be called.
pub fn start(program: Program, outlet: impl Outlet) -> Result<Run, Error> {
    let grace = Grace::of(&program);
    start_with(program, outlet, grace)
}

fn start_with(program: Program, outlet: impl Outlet, grace: Grace) -> Result<Run, Error> {
    let account = Account::of(program.tenant).among_strangers(program.among_strangers);
    let running = Running::accept(
        &program.limits,
        held_by(&program),
        account,
        false,
        outlet,
        grace,
    )?;
    let run = Run(running.clone());
    if let Some(job) = spare::give(Job { program, running }) {
        threads::run(Box::new(move || on_threads(job)))
            .map_err(|error| Error::System("a thread", error))?;
    }
    Ok(run)
}

fn held_by(program: &Program) -> Held {
    program
        .snapshot
        .as_ref()
        .map(Snapshot::held)
        .unwrap_or_default()
}

/// Does now what is done once in a process, so that the first run need not: starts V8, the
/// threads that watch over all runs and one for a run, and makes an isolate. There V8 also
/// compiles our own scripts, for all runs: those around `JSON.parse`, `JSON.stringify` and `WebAssembly`. Returns at once.
///
/// For a process that is started before anybody needs it. No code but ours runs in that isolate. It is small and has no share of
/// the heap, so runs that start meanwhile wait for nothing, and make their own.
///
/// After [`keep_a_spare`](crate::keep_a_spare), and before any run, the isolate stays for the first run, if that has the
/// [default](crate::Limits::default) `heap_bytes` and `array_buffer_bytes`, no [`Snapshot`], and not
/// [`KeepReady::Nothing`](isotape_protocol::KeepReady::Nothing). It takes some 1 to 3 MB. If the first run does not take it, it goes when a
/// run is over, unless the last two runs without a [`Snapshot`] were like it. It goes sooner if a run needs the room. In all other
/// cases it is gone when this is done.
///
/// ```
/// isotape_core::warm_up()?;
/// # Ok::<(), isotape_core::Error>(())
/// ```
pub fn warm_up() -> Result<(), Error> {
    start_engine()?;
    if let Some(reserved) = spare::reserve_for_the_first() {
        return on_a_thread_ahead(reserved);
    }
    let make = || {
        let params = v8::CreateParams::default().heap_limits(0, Limits::MIN_HEAP_BYTES);
        let mut isolate = counts::isolate(params);
        {
            v8::scope!(let scope, &mut isolate);
            let context = counts::context(scope);
            let scope = &mut v8::ContextScope::new(scope, context);
            // Without it each run compiles what it needs.
            let _ = json::make_form(scope);
            let _ = wasm::make_form(scope);
        }
        heap::give_up(isolate);
    };
    threads::run(Box::new(move || isolate::for_no_run(make)))
        .map_err(|error| Error::System("a thread", error))
}

/// V8 and the two threads that every run needs. Does nothing if they are there.
pub(crate) fn start_engine() -> Result<(), Error> {
    engine::start(engine::abort);
    watchdog::start()
        .and_then(|()| kept_pages::start())
        .map_err(|error| Error::System("a thread", error))
}

/// Whether the threads that every run needs are there. For tests.
#[doc(hidden)]
pub fn has_its_threads() -> bool {
    watchdog::is_started() && kept_pages::is_started()
}

/// What others than the run's own thread know of it.
pub(crate) struct Running {
    pub(crate) control: Control,
    pub(crate) output: SharedOutput,
    pub(crate) claim: heap::Claim,
    pub(crate) outlet: Arc<dyn Outlet>,
    is_setup: bool,
    place: Place,
    /// With what it brought: its state, its input, its program. As long as it is not, nothing of it has begun. If its thread is
    /// lost then, another process can take the run.
    is_at_work: AtomicBool,
    /// Its end was said, and that its thread goes on. The service keeps its place until it hears that the thread is back.
    is_awaited: AtomicBool,
}

impl Running {
    /// `held`: what its state has.
    pub(crate) fn accept(
        limits: &Limits,
        held: Held,
        memory: Account,
        is_setup: bool,
        outlet: impl Outlet,
        grace: Grace,
    ) -> Result<Arc<Self>, Error> {
        limits.check()?;
        start_engine()?;
        // A setup sends no value.
        let value_bytes = if is_setup { 0 } else { limits.value_bytes };
        Ok(Arc::new(Self {
            control: Control::new(limits.wall_time, limits.cpu_time, memory).with_grace(grace),
            output: SharedOutput::new(limits.output_bytes),
            claim: heap::Claim::new(limits.heap_bytes, held)?,
            outlet: Arc::new(outlet),
            is_setup,
            // After the claim: what is refused is no run.
            place: Place::take(&Limits {
                value_bytes,
                ..limits.clone()
            }),
            is_at_work: AtomicBool::new(false),
            is_awaited: AtomicBool::new(false),
        }))
    }

    /// Its share of the heap. If programs that go on have too much of it, or the process is about to end, nothing may
    /// begin, and nothing need begin that was cancelled: that is reported then.
    pub(crate) fn share(self: &Arc<Self>) -> Option<Rc<Share>> {
        self.share_or(|| ())
    }

    /// The same. `let_go`: see [`Claim::take`](heap::Claim::take).
    fn share_or(self: &Arc<Self>, let_go: impl FnOnce()) -> Option<Rc<Share>> {
        let is_cancelled = || self.control.is_stopped();
        // It may make an isolate, so that V8 gives back memory.
        let take = || self.claim.take(&self.control.memory, is_cancelled, let_go);
        match isolate::guarded(self, take) {
            Ok(share) => return Some(share),
            Err(Refused::NotBegun) => self.end_unstarted(Outcome::NotBegun),
            Err(Refused::NoRoom) => self.end_unstarted(Outcome::NoRoom),
        }
        None
    }

    /// From here on no other process can take it.
    pub(crate) fn begins(&self) {
        self.is_at_work.store(true, Ordering::Relaxed);
    }

    /// `body` loads its state. If that finds no place here, it may find none in another process either.
    fn loads_state<R>(&self, body: impl FnOnce() -> R) -> R {
        self.is_at_work.store(true, Ordering::Relaxed);
        let result = body();
        self.is_at_work.store(false, Ordering::Relaxed);
        result
    }

    /// Nothing of it has run, for the reason `outcome`, unless it was stopped before.
    fn end_unstarted(&self, outcome: Outcome<'_>) {
        if let Ok(finish) = self.control.finish() {
            let mut body = Vec::with_capacity(SMALL);
            let outcome = match finish.stopped {
                Some(_) => self.no_result(&finish),
                None => outcome,
            };
            self.complete_without_value(&mut body, outcome, &finish);
            self.say_end(body);
        }
    }

    /// Says the end for a program that was told to stop, though its thread may come back.
    pub(crate) fn say_overdue(&self) {
        // The hold first: whoever hears of the end may start the next run at once.
        if let Some(finish) = self.control.overdue(heap::Hold::new()) {
            self.end(&finish);
        }
    }

    /// The program has come to its end, on its own thread. `None` if that has been said.
    pub(crate) fn finish(self: &Arc<Self>) -> Option<Finish> {
        let finish = self.control.finish();
        watchdog::forget(self);
        match &finish {
            Err(Late::Back) => self.is_awaited.store(true, Ordering::Relaxed),
            // The process has to end, and what the run has sent can still wait here. So its part stays until then.
            Err(Late::Lost) => std::mem::forget(self.place.hand_on()),
            Ok(_) => {}
        }
        finish.ok()
    }

    /// The program did not stop, and its thread is not waited for any more.
    pub(crate) fn give_up(&self) {
        match self.control.give_up() {
            GivenUp::Finished => {}
            GivenUp::Overdue(_hold) => self.leave(Lost::DidNotStop),
            GivenUp::Now(finish) => {
                self.leave(Lost::DidNotStop);
                self.end(&finish);
            }
        }
    }

    pub(crate) fn tenant(&self) -> u32 {
        self.control.memory.tenant()
    }

    /// Its thread cannot go on.
    pub(crate) fn lose(&self, why: Lost) {
        // First: whoever has a lock of ours may wait for one of V8's that this thread keeps.
        // Also if the end was reported before: what the thread holds is lost all the same.
        self.leave(why);
        if !self.is_at_work.load(Ordering::Relaxed) {
            return self.end_unstarted(Outcome::NotBegun);
        }
        if let GivenUp::Now(finish) = self.control.give_up() {
            self.end(&finish);
        }
    }

    fn leave(&self, why: Lost) {
        let say = || self.outlet.leaving(why);
        match why {
            // Its thread may come back, or there is none.
            Lost::DidNotStop | Lost::UnknownOwner => heap::leave(say),
            Lost::OutOfMemory | Lost::ArrayTooLong | Lost::StackFull => {
                heap::leave_with_a_lost_thread(say)
            }
        }
        // After that: no other program can get its slot any more, also if its thread has just come back.
        self.control.memory.javascript.lose();
    }

    /// The program goes on, and nothing begins any more in this process: V8 has room for what those add that run, and
    /// for no more.
    pub(crate) fn wear_out(&self, by: u32) {
        heap::leave(|| self.outlet.worn_out(by));
    }

    /// The end of a program whose thread is not back.
    fn end(&self, finish: &Finish) {
        let mut body = Vec::with_capacity(SMALL);
        // Uncounted like `complete`.
        malloc::uncounted(|| {
            let ended = Ended::other(&mut body, self.no_result(finish)).staying();
            self.write_end(ended, finish);
        });
        self.say_end_and_stay(body);
    }

    pub(crate) fn complete(&self, ended: Ended<'_>, finish: &Finish) {
        // Uncounted: a program that was told to stop could be lost here, with its end not said.
        malloc::uncounted(|| self.write_end(ended, finish));
    }

    /// Uncounted like `complete`: `body` may have to grow for the text of an error.
    pub(crate) fn complete_without_value(
        &self,
        body: &mut Vec<u8>,
        outcome: Outcome<'_>,
        finish: &Finish,
    ) {
        malloc::uncounted(|| self.write_end(Ended::other(body, outcome), finish));
    }

    fn write_end(&self, mut ended: Ended<'_>, finish: &Finish) {
        if finish.clears_up {
            ended = ended.clearing_up();
            self.is_awaited.store(true, Ordering::Relaxed);
        }
        let output = self.output.take();
        let (stdout, stderr) = (&output.stdout, &output.stderr);
        ended.calls_not_sent(finish.calls_not_sent).finish(
            stdout,
            stderr,
            output.truncated,
            finish.usage,
        );
    }

    pub(crate) fn say_end(&self, body: Vec<u8>) {
        self.say(body, !self.is_awaited.load(Ordering::Relaxed));
    }

    /// The end says that something of the run is still at work here. If that is ever over,
    /// [`say_back_if_awaited`](Self::say_back_if_awaited) has to follow.
    fn say_end_and_stay(&self, body: Vec<u8>) {
        self.say(body, false);
    }

    fn say(&self, body: Vec<u8>, is_last: bool) {
        // The outlet has a lock that all runs share.
        malloc::uncounted(|| {
            // Both before the outlet: whoever hears of the end may start the next run at once. If the addresses are used up, that has
            // to go to another process.
            watchdog::say_news_of_addresses(self);
            self.claim.release();
            let part = if is_last { self.place.hand_on() } else { None };
            match part {
                Some(part) => self.outlet.ended_with(body, part),
                None => self.outlet.ended(body),
            }
        });
    }

    /// Nothing of the program is here any more, or so little that the next run need not wait for it.
    pub(crate) fn say_back_if_awaited(&self) {
        if self.is_awaited.swap(false, Ordering::Relaxed) {
            malloc::uncounted(|| {
                // As at the end. Its thread went on after that, and can have used them up.
                watchdog::say_news_of_addresses(self);
                match self.place.hand_on() {
                    Some(part) => self.outlet.back_with(part),
                    None => self.outlet.back(),
                }
            });
        }
    }

    /// The outcome of a run that did not come to its end, or never got as far as its code.
    pub(crate) fn no_result<'f>(&self, finish: &'f Finish) -> Outcome<'f> {
        if let Some(thrown) = &finish.thrown {
            return Outcome::Error(thrown.as_text());
        }
        match (finish.stopped, finish.has_begun) {
            (Some(Stop::Cancelled), _) => Outcome::Cancelled,
            // Only the input was there to fill the memory. A setup has none.
            (_, false) if !self.is_setup => Outcome::InputTooLarge,
            (Some(Stop::Limit(limit)), _) => Outcome::Limit(limit.on_the_wire()),
            (None, _) => unreachable!("code that ran to its end has a result"),
        }
    }
}

/// Room for the end of most runs, so that it is written without growing.
pub(crate) const SMALL: usize = 512;

/// The run, and those that come for the spare isolates that this thread makes after it.
///
/// `malloc` keeps blocks that a run has freed for the next one on this thread, and with them pages that a program can
/// choose, see [`malloc::empty_cache_after_run`]. They go here in two cases, else see [`threads::run`]:
///
/// - Among strangers, since the next run can be another tenant's. That can take 8 ms if a program has arranged it so, and
///   the next run is not to begin with it. Runs on other threads can still wait in `malloc` meanwhile. [`on_thread`] does it,
///   and here goes the little that the end of the run has left since.
/// - Before this thread makes a spare isolate, since it can wait with that for ever.
///
/// Not after each run, because a small one takes some 5% longer then.
fn on_threads(job: Job) {
    one_after_another(Some((job, None)));
}

/// The same, but it begins with an isolate that no run was before: see [`warm_up`] and [`spare::load_ahead`].
pub(crate) fn on_a_thread_ahead(reserved: Reserved) -> Result<(), Error> {
    threads::run(Box::new(move || {
        let first = (reserved.make()).or_else(|| spare::reserve_next().and_then(Reserved::make));
        one_after_another(first.map(|(job, spare)| (job, Some(spare))));
    }))
    .map_err(|error| Error::System("a thread", error))
}

fn one_after_another(mut next: Option<(Job, Option<Spare>)>) {
    while let Some((job, spare)) = next {
        let among_strangers = job.program.among_strangers;
        let reserved = on_thread(job, spare);
        if among_strangers {
            malloc::empty_cache();
        } else if reserved.is_some() {
            malloc::empty_cache_after_run();
        }
        next = (reserved.and_then(Reserved::make)).map(|(job, spare)| (job, Some(spare)));
    }
}

/// The whole life of a run. `program` goes before `running`, and with that the outlet: whoever sees the
/// outlet go knows that nothing of the program is left. `spare`: an isolate that fits it.
///
/// If a spare isolate is to be made here next, its place is reserved before the outlet goes.
fn on_thread(job: Job, mut spare: Option<Spare>) -> Option<Reserved> {
    let Job {
        running,
        mut program,
    } = job;
    // Goes before these two, and after the isolate.
    let over = spare::RunIsOver;
    let least = program.snapshot.as_ref().map(Snapshot::least_limits);
    if let Some(least) = least.filter(|least| !least.fit(&program.limits)) {
        // V8 ends the process if there is no room for a state, so that must not be tried.
        running.end_unstarted(Outcome::LimitsTooSmall {
            heap_mib: least.heap_mib,
            buffers_mib: least.buffers_mib,
        });
        return None;
    }
    // If it has to wait, or the range is short, the isolate that is here goes first, unless the process is leaving. The run makes one when there is room.
    let share = running.share_or(|| {
        if let Some(spare) = spare.take() {
            counts::spare_dropped();
            heap::give_up(spare.drop_isolate());
        }
    });
    let Some(share) = share else {
        if spare.is_some() {
            counts::spare_dropped();
        }
        // The isolate goes after the outlet, for which others may wait.
        drop(over);
        drop(program);
        drop(running);
        if let Some(spare) = spare {
            heap::give_up(spare.drop_isolate());
        }
        return None;
    };
    let has_isolate = isolate::guarded(&running, || {
        let (mut isolate, start) = match spare {
            Some(spare) => {
                let (context, blank) = spare.give_to(&share);
                let isolate =
                    RunIsolate::from_blank(blank, &program, running.clone(), share.clone());
                (isolate, Start::Open(context))
            }
            None => {
                let is_cancelled = || running.control.is_stopped();
                // V8 gives up at once if it finds no place for a large object of the state. If there is one, V8 may still
                // be about to close what the isolate made ahead had in it. That is little, and leaves enough on one side of it.
                // A thread can be lost while it waits, and mostly that isolate goes for just that reason: see `heap::For`.
                if let Some(state) = &program.snapshot
                    && !heap::has_a_place(state.held().addresses)
                {
                    // Nobody has told it to go if the largest object still has a place.
                    if heap::can_have_a_place(state.held().addresses) {
                        spare::let_go();
                    }
                    if !heap::wait_until_the_spare_is_gone(heap::For::ARunToBegin)
                        || heap::is_leaving()
                    {
                        heap::wait_until_it_is_said(is_cancelled);
                        running.end_unstarted(Outcome::NotBegun);
                        return false;
                    }
                }
                let Some(room) = Room::make(&share, is_cancelled) else {
                    running.end_unstarted(Outcome::NotBegun);
                    return false;
                };
                let make = || RunIsolate::new(&program, running.clone(), share.clone());
                let isolate = match program.snapshot {
                    None => make(),
                    Some(_) => running.loads_state(make),
                };
                (isolate, Start::Made(room))
            }
        };
        let ended = in_isolate(&mut isolate.isolate, &mut program, &running, start);
        // Before the isolate goes: that takes a while, and the service need not wait for it.
        if let Some(body) = ended {
            running.say_end(body);
        }
        true
    });
    if !has_isolate {
        return None;
    }
    // Others may wait for that room, and what follows can take a while.
    share.has_no_isolate_any_more();
    // While this has its share, so that never more programs add to what is left than have room: see `wasm::MAX_IMPORTS`.
    if malloc::nothing_may_begin() && !heap::is_leaving() {
        heap::leave(|| say_if_worn_out(&running, true));
    } else {
        say_if_worn_out(&running, false);
    }
    let snapshot = program.snapshot.take();
    if program.among_strangers {
        drop(program);
        // Before the share goes. Else the next run would have room and begin on a new thread while this one waits for its turn,
        // and so would the one after it.
        malloc::empty_cache_after_run();
    }
    drop(share);
    running.say_back_if_awaited();
    // Not on the thread of a program that had to be stopped, whatever for.
    if !running.control.has_ended_by_itself() {
        return None;
    }
    spare::reserve(snapshot.as_ref())
}

/// Tells the service if programs that are gone have left too much. If `nothing_begins`, it has been told when this returns,
/// also if some of that has been given back meanwhile: else each run it sends here would be handed back.
fn say_if_worn_out(running: &Running, nothing_begins: bool) {
    /// Whoever comes second goes on only when the service has been told: a run may be handed back right after that.
    static SAYS: Mutex<()> = Mutex::new(());
    if !nothing_begins && !malloc::is_too_much_left() && !pages::is_too_much_code_left() {
        return;
    }
    let says = SAYS.lock().unwrap_or_else(PoisonError::into_inner);
    // Not when the next one starts: maybe none does, and the process would keep it all. Those that wait for this share
    // begin all the same, unlike after `wear_out`: they were accepted, and there is room for what they leave, up to a point. Else a
    // tenant could have the run of another handed back by one process after the other. If there is nobody to name, none begins.
    let by = if malloc::too_much_left(nothing_begins) {
        Some(malloc::who_left_the_most().map(Some))
    } else if pages::too_much_code_left() {
        Some(pages::who_left_the_most_code())
    } else {
        None
    };
    if let Some(by) = by {
        // If nothing is found, it has been given back meanwhile.
        match by.unwrap_or(Some(running.tenant())) {
            Some(by) => running.outlet.worn_out(by),
            // The service ends a process that names a tenant it was never sent, and any number could be one.
            None => running.leave(Lost::UnknownOwner),
        }
        drop(says);
        spare::keep_none();
    }
}

/// How far the isolate of a run is when it gets it.
enum Start {
    /// It has no context yet. There is room for one.
    Made(Room),
    /// This is its context, and [`open`] has been called.
    Open(v8::Global<v8::Context>),
}

/// Our part of a context that did not come out of a snapshot.
pub(crate) fn open(scope: &mut v8::PinScope<'_, '_>) -> Option<()> {
    wasm::open(scope)?;
    json::install(scope)?;
    ops::install(scope)
}

/// The message `ended`, still to be sent. `None` if that was done: here, or meanwhile because the thread was
/// late.
fn in_isolate(
    isolate: &mut v8::Isolate,
    program: &mut Program,
    running: &Arc<Running>,
    start: Start,
) -> Option<Vec<u8>> {
    let control = &running.control;
    let handle = isolate.thread_safe_handle();
    v8::scope!(let scope, isolate);
    let is_open = matches!(start, Start::Open(_));
    let context = match (&start, &program.snapshot) {
        (Start::Open(context), _) => v8::Local::new(scope, context),
        (Start::Made(_), Some(_)) => running.loads_state(|| {
            malloc::uncounted(|| counts::context_from_a_state(scope))
                .expect("a snapshot has a context at index 0")
        }),
        (Start::Made(_), None) => counts::context(scope),
    };
    drop(start);
    isolate::begin(scope);
    let scope = &mut v8::ContextScope::new(scope, context);
    wasm::guard(scope, running.clone());
    match program.snapshot {
        _ if is_open => Some(()),
        Some(_) => wasm::open_in_snapshot(scope),
        None => open(scope),
    }
    .expect("no program has run in this context yet that could make this fail");

    if program.among_strangers {
        // Not part of a snapshot: V8 adds `Temporal` only now.
        let clock = clock::coarse_nanoseconds;
        scope
            .get_current_context()
            .set_temporal_host_system_utc_epoch_nanoseconds_callback(clock);
    }
    let base = Base::of(program.tenant, program.snapshot.as_ref());
    scope.set_slot(Modules::new(&program.modules, Some(base)));
    scope.set_slot(Rc::new(Shapes::default()));
    let mut body = Vec::with_capacity(SMALL);
    running.begins();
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
            let finish = finish_early(control, scope)?;
            // Uncounted: see `complete`.
            let why =
                malloc::uncounted(|| GuestError::ours("Error", unmappable("the input", &error)));
            let outcome = match finish.stopped {
                Some(_) => running.no_result(&finish),
                None => Outcome::Error(why.as_text()),
            };
            running.complete_without_value(&mut body, outcome, &finish);
            return Some(body);
        }
    };
    let arguments = input.and_then(|input| Some((input, host::install(scope, program, running)?)));
    let started = arguments.and_then(|arguments| Some((arguments, control.attach(handle)?)));
    let Some(((input, host), started)) = started else {
        let finish = finish_early(control, scope)?;
        running.complete_without_value(&mut body, running.no_result(&finish), &finish);
        return Some(body);
    };

    isolate::starts(scope);
    watchdog::add(running, started);
    scope.set_slot(RefCell::new(RunState::new(
        &program.limits,
        program.among_strangers,
        running.clone(),
        started,
    )));
    let into = &mut body;
    let arguments = [input, host.into()];
    let most = program.limits.value_bytes;
    let value = result(scope, program, &arguments, control);
    let inside = &mut *scope;
    let written = value.and_then(move |value| {
        codec::walk(inside, control, move |values| {
            let value = values.own(value);
            Ended::ok(into, values, &value, most)
        })
        .map_err(|error| match error {
            EncodeError::TooLarge => End::TooLarge,
            EncodeError::Refused(refusal) => End::error("TypeError", &refusal.to_string()),
        })
    });
    // Whatever guest code returned, a limit it reached on the way is the outcome.
    let mut finish = running.finish()?;
    finish.clears_up = isolate::watched(scope).is_large();
    // Nothing of the program runs any more, so the number stays what it is.
    finish.calls_not_sent = host::not_sent(scope);
    match written {
        _ if finish.is_early() => {
            running.complete_without_value(&mut body, running.no_result(&finish), &finish);
        }
        Ok(ended) => {
            let forms = modules::forms_to_make(scope, program.tenant);
            let ended = match &forms {
                Some(_) => ended.making_forms(),
                None => ended,
            };
            running.complete(ended, &finish);
            if let Some(forms) = forms {
                let code = &control.memory.javascript;
                // That takes a while.
                code.stays();
                running.is_awaited.store(true, Ordering::Relaxed);
                running.say_end(body);
                forms.make(scope);
                code.goes();
                if !finish.clears_up {
                    running.say_back_if_awaited();
                }
            } else {
                running.say_end(body);
                modules::texts_came(scope);
            }
            return None;
        }
        Err(End::Error(error)) => {
            running.complete_without_value(&mut body, Outcome::Error(error.as_text()), &finish);
        }
        Err(End::TooLarge) => {
            let outcome = Outcome::Limit(isotape_protocol::Limit::Value);
            running.complete_without_value(&mut body, outcome, &finish);
        }
        Err(End::Stopped) => {
            let error = nobody_stopped_it();
            running.complete_without_value(&mut body, Outcome::Error(error.as_text()), &finish);
        }
    }
    Some(body)
}

/// The end of a run whose program has not begun. Its input may be large all the same.
fn finish_early(control: &Control, isolate: &v8::Isolate) -> Option<Finish> {
    let mut finish = control.finish().ok()?;
    finish.clears_up = isolate::watched(isolate).is_large();
    Some(finish)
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
    /// The program was told to stop; `Control` knows why, or has the exception that left a job.
    ///
    /// V8 says it only then. It stops a program by itself only for its debugger, and we start none. When it gives nothing
    /// back and there is no exception, it was stopping before. If that is ever wrong: [`nobody_stopped_it`].
    Stopped,
}

/// The error of a run that V8 ended as if it had been told to. That is a fault of ours, or a new one of V8. It costs this
/// run and no other. Only the run says so: whoever started this process may end it if it writes much to its error output.
pub(crate) fn nobody_stopped_it() -> GuestError {
    let what = "V8 stopped the program, but nobody had asked for it. This is a bug in isotape, please report it.";
    GuestError::ours("Error", what.into())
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
    code: &KeptText,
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
    let called = call_due_timer(scope)?;
    let due = if called {
        Some(Instant::now())
    } else {
        state(scope).and_then(|state| state.borrow().timers.next_due())
    };
    if due.is_none() && !host::expects_answers(scope) {
        return Err(End::error(
            "Error",
            "The program waits for a promise that nothing can settle: no timer and no host call \
             is pending.",
        ));
    }
    let running = state(scope).map(|state| state.borrow().running.clone());
    if let Some(running) = &running {
        // Under a lock that others wait for.
        malloc::uncounted(|| running.outlet.waits());
    }
    // Only what small collections have left counts there. What the program has made since then may be garbage that the next
    // one takes, and a full one for that would come at each wait.
    control.garbage.tell();
    // Else there is nothing to read.
    let outlet =
        (running.as_ref().filter(|_| host::expects_answers(scope))).map(|running| &running.outlet);
    loop {
        // Each time: it may have collected its garbage meanwhile.
        if !called {
            heap::sleeps(scope);
        }
        match control.wait_on(due, outlet) {
            News::Stopped => return Err(End::Stopped),
            News::Due => return Ok(()),
            News::Collect => isolate::collect_if_asked(scope),
            News::Answers(answers) => {
                host::arrive(scope, answers);
                return Ok(());
            }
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
        arguments.reserve_exact(list.length() as usize);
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
    match caught.exception() {
        Some(thrown) => {
            let last = caught.message();
            End::Error(guest_error::read(caught, thrown, last))
        }
        None => End::Stopped,
    }
}

fn rejection(scope: &v8::PinScope<'_, '_>, promise: v8::Local<v8::Promise>) -> End {
    End::Error(uncaught(scope, promise.result(scope)))
}

/// What the service hears of an exception that nobody caught, when the call it left is over.
pub(crate) fn uncaught(scope: &v8::PinScope<'_, '_>, thrown: v8::Local<v8::Value>) -> GuestError {
    guest_error::read(scope, thrown, None)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::hash::DefaultHasher;
    use std::hint::black_box;
    use std::sync::{Mutex, mpsc};
    use std::time::Duration;

    use super::*;
    use crate::allocator::Budget;
    #[cfg(feature = "ptrcomp")]
    use crate::code::tests::{ONCE_IT_WAITS, WAITS, at_each_look, goes_soon};
    use crate::codec::Maker;
    #[cfg(feature = "ptrcomp")]
    use crate::control::tests::BEFORE_IT_FORGETS;
    use crate::shared_bytes::{self, SharedBytes, SharedBytesById};
    use crate::sys::ThreadClock;
    #[cfg(feature = "ptrcomp")]
    use crate::wasm_places::MAX_IMPORTS_AT_ONCE;
    use crate::{Limits, code, process, sys, wasm_size};

    struct Line(mpsc::Sender<&'static str>);

    impl Outlet for Line {
        fn call(&self, _: u32, _: &mut Vec<u8>) {
            unreachable!("nothing runs");
        }
        fn leaving(&self, _: Lost) {
            // The stack can be full once more after the report. Then this comes again, and the test
            // has gone on.
            _ = self.0.send("leaving");
        }
        fn worn_out(&self, by: u32) {
            let said = if by == 7 { "worn out by 7" } else { "worn out" };
            self.0.send(said).unwrap();
        }
        fn ended(&self, body: Vec<u8>) {
            let said = if body.first() == Some(&NOT_BEGUN) {
                "not begun"
            } else {
                "ended"
            };
            self.0.send(said).unwrap();
        }
        fn broken(&self, _: Violation) -> ! {
            unreachable!("nothing runs");
        }
    }

    fn lose_with(stack_left: usize) {
        if sys::stack_left() < stack_left {
            isolate::lose_this_thread(Lost::OutOfMemory);
        }
        lose_with(black_box(stack_left));
        // So that the call is not the last thing here and needs a frame of its own.
        black_box(());
    }

    pub(crate) fn running(tenant: u32) -> (Arc<Running>, mpsc::Receiver<&'static str>) {
        running_within(&Limits::default(), tenant)
    }

    fn running_within(
        limits: &Limits,
        tenant: u32,
    ) -> (Arc<Running>, mpsc::Receiver<&'static str>) {
        let (said, hears) = mpsc::channel();
        (running_with(limits, tenant, Line(said)), hears)
    }

    pub(crate) fn running_with(limits: &Limits, tenant: u32, outlet: impl Outlet) -> Arc<Running> {
        Arc::new(Running {
            control: Control::new(limits.wall_time, limits.cpu_time, Account::of(tenant)),
            output: SharedOutput::new(0),
            claim: heap::Claim::new(limits.heap_bytes, Held::default()).unwrap(),
            outlet: Arc::new(outlet),
            is_setup: false,
            place: Place::take(limits),
            is_at_work: AtomicBool::new(true),
            is_awaited: AtomicBool::new(false),
        })
    }

    /// A run that got this isolate and was cancelled before it could begin.
    #[cfg(feature = "ptrcomp")]
    pub(crate) fn cancelled_with(spare: Spare) {
        let (running, _hears) = running(0);
        running.control.stop(Stop::Cancelled);
        let program = Program::new("");
        assert!(on_thread(Job { program, running }, Some(spare)).is_none());
        assert_eq!(counts::counts().spares_dropped, 1);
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

    /// V8 can fail one of its own checks as deep. Whoever says so allocates and takes locks for it. Without a look
    /// ahead the stack ended in the middle of that, the locks stayed, and nobody could say anything any more.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn the_last_words_need_no_more_stack_than_there_is() {
        says_why_or_is_lost(
            "run::tests::the_last_words_need_no_more_stack_than_there_is",
            || engine::broken("", 0, "a check failed"),
        );
    }

    /// The same for what V8 prints and does not hand to us.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn nor_do_words_v8_prints() {
        says_why_or_is_lost("run::tests::nor_do_words_v8_prints", || {
            engine::printed(b"# Fatal error in a test, with a byte that is no text: \xff");
        });
    }

    #[cfg(feature = "ptrcomp")]
    fn says_why_or_is_lost(name: &str, fail: fn()) {
        thread_local! {
            static OURS: RefCell<Option<Arc<Running>>> = const { RefCell::new(None) };
        }
        fn say_so(_: &str) -> ! {
            OURS.with_borrow(|running| running.as_ref().unwrap().outlet.worn_out(0));
            loop {
                std::thread::park();
            }
        }
        fn fail_with(stack_left: usize, fail: fn()) {
            if sys::stack_left() < stack_left {
                return fail();
            }
            fail_with(black_box(stack_left), fail);
            black_box(());
        }
        if !is_alone_with(name, say_so, || ()) {
            return;
        }
        // The first that is heard keeps its locks: a process says this once. Below 6000 in small steps, because only
        // few places on the way are bad ones to end at.
        for stack_left in (0..6000).step_by(16).chain((6000..100_000).step_by(400)) {
            let hears = on_a_thread(move |running| {
                OURS.set(Some(running.clone()));
                fail_with(stack_left, fail);
            });
            match hears.recv().unwrap() {
                "leaving" => assert_eq!(hears.recv(), Ok("ended"), "{stack_left}"),
                said => {
                    assert_eq!(said, "worn out", "{stack_left}");
                    assert!(stack_left > 400, "none had too little");
                    return;
                }
            }
        }
        panic!("nobody heard why");
    }

    /// Making an isolate is no act of the program. A large state takes more for it than a program may hold.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_program_does_not_pay_for_its_isolate() {
        if !is_alone("run::tests::a_program_does_not_pay_for_its_isolate") {
            return;
        }
        let hears = on_a_thread(|running| {
            let share = running.share().unwrap();
            let isolate =
                malloc::holding(&running.control.memory, (512 << 20) - (128 << 10), || {
                    RunIsolate::new(&Program::new(""), running.clone(), share)
                });
            drop(isolate);
            running.outlet.worn_out(0);
        });
        assert_eq!(hears.recv(), Ok("worn out"));
    }

    /// Its end has been said by then, and V8 also allocates while it takes an isolate down.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_program_is_not_lost_while_its_isolate_goes() {
        if !is_alone("run::tests::a_program_is_not_lost_while_its_isolate_goes") {
            return;
        }
        let hears = on_a_thread(|running| {
            let share = running.share().unwrap();
            let isolate = RunIsolate::new(&Program::new(""), running.clone(), share);
            running.control.stop(Stop::Cancelled);
            // For its own bound and for that of all.
            malloc::while_others_hold(malloc::MOST_WORKING_MEMORY[1] + (65 << 20), || {
                malloc::holding(&running.control.memory, 577 << 20, || drop(isolate));
            });
            running.outlet.worn_out(0);
        });
        assert_eq!(hears.recv(), Ok("worn out"));
    }

    /// Nothing takes such an isolate down before the process ends.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn an_isolate_that_is_left_as_it_is_counts_for_nobody() {
        if !is_alone("run::tests::an_isolate_that_is_left_as_it_is_counts_for_nobody") {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        on_a_thread(move |running| {
            let before = malloc::held_by_all();
            let held = || malloc::held_by_all().saturating_sub(before) >> 20;
            let share = running.share().unwrap();
            let isolate = RunIsolate::for_setup(&Limits::default(), running.clone(), share);
            take(10 << 20);
            let with_it = held();
            isolate.abandon();
            let without_it = held();
            take(10 << 20);
            sender.send([with_it, without_it, held()]).unwrap();
        });
        let [with_it, without_it, and_later] = receiver.recv().unwrap();
        assert!(with_it >= 10, "{with_it}");
        assert_eq!([without_it, and_later], [0, 0]);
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
    pub(crate) fn with_6_mib_left<R: Send + 'static>(
        body: impl FnOnce(&mut v8::PinScope<'_, '_>, &Control) -> R + Send + 'static,
    ) -> R {
        in_a_run(|| take(250 << 20), body)
    }

    /// In the context of a run that has no program yet. `before` comes when it has its isolate.
    pub(crate) fn in_a_run<R: Send + 'static>(
        before: impl FnOnce() + Send + 'static,
        body: impl FnOnce(&mut v8::PinScope<'_, '_>, &Control) -> R + Send + 'static,
    ) -> R {
        let (sender, receiver) = mpsc::channel();
        on_a_thread(move |running| {
            let program = Program::new("");
            let share = running.share().unwrap();
            let mut isolate = RunIsolate::new(&program, running.clone(), share);
            before();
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
        let (run, _) = running(0);
        assert!(matches!(run.no_result(&finish), Outcome::InputTooLarge));
        let (began, finish) = with_6_mib_left(|scope, control| {
            let began = control.attach(scope.thread_safe_handle()).is_some();
            take(10 << 20);
            (began, control.finish().unwrap())
        });
        let outcome = run.no_result(&finish);
        assert!(began && matches!(outcome, Outcome::Limit(isotape_protocol::Limit::Memory)));
    }

    /// The others wait for a thread that may come back, as for any other.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_program_that_did_not_stop_is_no_lost_thread() {
        if !is_alone("run::tests::a_program_that_did_not_stop_is_no_lost_thread") {
            return;
        }
        let (running, _hears) = running(0);
        for (why, is_lost) in [
            (Lost::DidNotStop, false),
            (Lost::UnknownOwner, false),
            (Lost::StackFull, true),
        ] {
            running.leave(why);
            assert_eq!(heap::tests::has_lost_a_thread(), is_lost, "{why:?}");
        }
    }

    /// A setup has no input, and the service takes no such answer for one.
    #[test]
    fn what_is_lost_before_its_program_begins_says_how_far_it_was() {
        if !is_alone("run::tests::what_is_lost_before_its_program_begins_says_how_far_it_was") {
            return;
        }
        struct End(mpsc::Sender<Vec<u8>>);
        impl Outlet for End {
            fn call(&self, _: u32, _: &mut Vec<u8>) {}
            fn leaving(&self, _: Lost) {}
            fn worn_out(&self, _: u32) {}
            fn ended(&self, body: Vec<u8>) {
                self.0.send(body).unwrap();
            }
            fn broken(&self, _: Violation) -> ! {
                unreachable!()
            }
        }
        // As on the wire: the limit `memory`, an input that is too large, and not begun.
        for (is_setup, is_at_work, outcome) in [
            (true, true, &[2, 0][..]),
            (false, true, &[4]),
            (false, false, &[8]),
        ] {
            let (says_end, end) = mpsc::channel();
            let limits = Limits::default();
            let running = Running::accept(
                &limits,
                Held::default(),
                Account::default(),
                is_setup,
                End(says_end),
                Grace::USUAL,
            )
            .unwrap();
            if is_at_work {
                running.begins();
            }
            running.lose(Lost::OutOfMemory);
            assert!(end.recv().unwrap().starts_with(outcome), "{outcome:?}");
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
                    in_place: None,
                    file: None,
                    shapes: None,
                    in_long_list: false,
                };
                value.read(&mut maker).is_ok() && !control.memory.is_over()
            }));
        }
        let modules = [("m".repeat(10_000_000).into(), "".into())];
        assert!(with_6_mib_left(move |scope, control| {
            scope.set_slot(Modules::new(&modules, None));
            !control.memory.is_over()
        }));
    }

    /// Templates for objects are V8's and lie on the program's heap. The names of their properties we keep ourselves.
    #[test]
    fn the_names_kept_for_templates_count_for_the_program() {
        if !is_alone("run::tests::the_names_kept_for_templates_count_for_the_program") {
            return;
        }
        let is_over = |sets: usize| {
            with_6_mib_left(move |scope, control| {
                let context = scope.get_current_context();
                let sets: Vec<Shapes> = (0..sets).map(|_| Shapes::default()).collect();
                for shapes in &sets {
                    // More than often enough, for fewer names than there are places.
                    for call in 0..40 * 40 {
                        let name = format!("n{:01023}", call % 40);
                        let names = [isotape_protocol::Str::OneByte(name.as_bytes())];
                        v8::scope!(let scope, scope);
                        let mut values = [Some(v8::null(scope).into())];
                        shapes.object(scope, context, &names, &mut values);
                    }
                }
                control.memory.is_over()
            })
        };
        assert_eq!([is_over(1), is_over(250)], [false, true]);
    }

    /// What `pages` counts is tested there; here, that somebody looks at it when a program is gone, with what this
    /// one has left: maybe no other comes. The one who left the most is named, and not who brought the last bit.
    #[test]
    fn code_that_stays_wears_the_process_out() {
        if !is_alone("run::tests::code_that_stays_wears_the_process_out") {
            return;
        }
        let filled = on_a_thread(|_| {
            let _account = malloc::Owner::enter(Arc::new(malloc::Account::of(7)));
            let _pages = pages::Owner::enter(Budget::new(0));
            pages::reserved_for_code(0x50 << 36, pages::MOST_CODE_LEFT);
        });
        // Until its thread has let go of everything.
        assert_eq!(filled.iter().count(), 0);
        let all_said = |code: &str| {
            let (said, hears) = mpsc::channel();
            start(Program::new(code), Line(said)).unwrap();
            hears.iter().collect::<Vec<_>>()
        };
        // As much as may be left, and this one leaves nothing.
        assert_eq!(all_said("export default 1"), ["ended"]);
        let leaves_some = pages::tests::calls(1500);
        assert_eq!(all_said(&leaves_some), ["ended", "worn out by 7"]);
    }

    /// Until a process is worn out, and what it has accepted then still begins. But not when ended programs have left so much more that the
    /// table for imports could get too large with what those add that run. It is worn out by then, or is with it.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn nothing_begins_any_more_when_programs_have_left_far_too_much() {
        if !is_alone("run::tests::nothing_begins_any_more_when_programs_have_left_far_too_much") {
            return;
        }
        let all_said = || {
            let (said, hears) = mpsc::channel();
            start(Program::new("export default 1"), Line(said)).unwrap();
            let said = hears.iter().collect::<Vec<_>>();
            (said, heap::is_leaving())
        };
        malloc::pretend_left(290 << 20);
        assert_eq!(all_said(), (vec!["ended", "worn out"], false));
        assert_eq!(all_said(), (vec!["ended"], false));
        malloc::pretend_left(40 << 20);
        // It says no second time that it is worn out.
        assert_eq!(all_said(), (vec!["ended"], true));
        assert_eq!(all_said(), (vec!["not begun"], true));
    }

    /// One program can leave so much that both come at once. The service hears of it, else it would go on to send runs here.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_process_in_which_nothing_begins_any_more_says_that_it_is_worn_out() {
        if !is_alone(
            "run::tests::a_process_in_which_nothing_begins_any_more_says_that_it_is_worn_out",
        ) {
            return;
        }
        malloc::pretend_left(330 << 20);
        let (said, hears) = mpsc::channel();
        start(Program::new("export default 1"), Line(said)).unwrap();
        assert_eq!(hears.iter().collect::<Vec<_>>(), ["ended", "worn out"]);
        assert!(heap::is_leaving());
    }

    /// Else the next one could begin in its place before anybody knows that nothing may. And whoever ends beside it gets the same answer,
    /// so it does not give up its share before that either.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn who_leaves_too_much_keeps_its_share_until_nothing_begins() {
        struct Looks(mpsc::Sender<(bool, usize, bool)>);
        impl Outlet for Looks {
            fn call(&self, _: u32, _: &mut Vec<u8>) {}
            fn leaving(&self, _: Lost) {}
            fn worn_out(&self, _: u32) {
                let looks = (
                    heap::is_leaving(),
                    heap::how_many_run(),
                    malloc::nothing_may_begin(),
                );
                self.0.send(looks).unwrap();
            }
            fn ended(&self, _: Vec<u8>) {}
            fn broken(&self, violation: Violation) -> ! {
                panic!("{violation}")
            }
        }
        if !is_alone("run::tests::who_leaves_too_much_keeps_its_share_until_nothing_begins") {
            return;
        }
        malloc::pretend_left(330 << 20);
        let (looks, seen) = mpsc::channel();
        start(Program::new(""), Looks(looks)).unwrap();
        assert_eq!(seen.iter().collect::<Vec<_>>(), [(true, 1, true)]);
    }

    /// The service takes a run that has not begun only from a process that has said why. One program can bring the first mark, and before that is
    /// said another one the second.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn nobody_hears_that_nothing_begins_before_the_process_is_said_to_be_worn_out() {
        static IS_SAID: AtomicBool = AtomicBool::new(false);
        /// Says that the process is worn out only when another run has brought the second mark.
        struct SaysItLate(mpsc::Sender<std::thread::JoinHandle<bool>>);
        impl Outlet for SaysItLate {
            fn call(&self, _: u32, _: &mut Vec<u8>) {}
            fn leaving(&self, _: Lost) {}
            fn worn_out(&self, _: u32) {
                malloc::pretend_left(40 << 20);
                let (said, _) = mpsc::channel();
                start(Program::new(""), Quiet(said)).unwrap();
                while !heap::is_leaving() {
                    std::thread::yield_now();
                }
                let waits = &heap::tests::WAIT_TO_BE_SAID;
                let before = waits.load(Ordering::Relaxed);
                let hears = std::thread::spawn(|| {
                    heap::wait_until_it_is_said(|| false);
                    IS_SAID.load(Ordering::SeqCst)
                });
                while waits.load(Ordering::Relaxed) == before && !hears.is_finished() {
                    std::thread::yield_now();
                }
                self.0.send(hears).unwrap();
                IS_SAID.store(true, Ordering::SeqCst);
            }
            fn ended(&self, _: Vec<u8>) {}
            fn broken(&self, violation: Violation) -> ! {
                panic!("{violation}")
            }
        }
        struct Quiet(mpsc::Sender<()>);
        impl Outlet for Quiet {
            fn call(&self, _: u32, _: &mut Vec<u8>) {}
            fn leaving(&self, _: Lost) {}
            fn worn_out(&self, _: u32) {}
            fn ended(&self, _: Vec<u8>) {
                _ = self.0.send(());
            }
            fn broken(&self, violation: Violation) -> ! {
                panic!("{violation}")
            }
        }
        if !is_alone(
            "run::tests::nobody_hears_that_nothing_begins_before_the_process_is_said_to_be_worn_out",
        ) {
            return;
        }
        malloc::pretend_left(290 << 20);
        let (hands_over, hears) = mpsc::channel();
        start(Program::new(""), SaysItLate(hands_over)).unwrap();
        assert!(hears.recv().unwrap().join().unwrap(), "it was not said yet");
    }

    /// A program that goes on can give back what an ended one has left, just when the end of another has found too much.
    #[test]
    fn the_service_hears_that_nothing_begins_also_if_much_is_given_back_meanwhile() {
        if !is_alone(
            "run::tests::the_service_hears_that_nothing_begins_also_if_much_is_given_back_meanwhile",
        ) {
            return;
        }
        let (running, hears) = running(7);
        say_if_worn_out(&running, false);
        assert_eq!(hears.try_iter().count(), 0);
        say_if_worn_out(&running, true);
        say_if_worn_out(&running, true);
        // Nobody has left anything, so the one is named that has just ended.
        assert_eq!(hears.try_iter().collect::<Vec<_>>(), ["worn out by 7"]);
        // It has heard of it, so not again when the next one leaves too much.
        malloc::pretend_left(290 << 20);
        say_if_worn_out(&running, false);
        assert_eq!(hears.try_iter().count(), 0);
    }

    /// The bound on all notes of a process counts on it. Notes that are there already add nothing, so an honest module that is run again and
    /// again wears nothing out.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_note_for_an_import_stays() {
        if !is_alone("run::tests::a_note_for_an_import_stays") {
            return;
        }
        /// From 40 instances, each with as many imports as one can have.
        const NOTES: usize = 60_000;
        /// Hands on how the run has ended.
        struct Outcomes(mpsc::Sender<u8>);
        impl Outlet for Outcomes {
            fn call(&self, _: u32, _: &mut Vec<u8>) {}
            fn leaving(&self, _: Lost) {}
            fn worn_out(&self, _: u32) {}
            fn ended(&self, body: Vec<u8>) {
                self.0.send(body[0]).unwrap();
            }
            fn broken(&self, violation: Violation) -> ! {
                panic!("{violation}")
            }
        }
        const OK: u8 = 0;
        let leaves = |functions: usize| {
            let before = malloc::left();
            let (ends, ended) = mpsc::channel();
            let code = format!(
                "{MODULES}
                 const module = new WebAssembly.Module(withImports(1500, 1500, 8));
                 const names = Array.from({{ length: 40 }}, (_, i) => 'a' + i);
                 const all = names.map((_, i) => new Function(...names.slice(i), ''));
                 let count = 0;
                 const next = () => all[Math.floor(count++ / 1500) % {functions}];
                 const from = {{ '': {{ get 0() {{ return next(); }}, get ''() {{ return next(); }} }} }};
                 for (const _ of names) new WebAssembly.Instance(module, from);
                 export default true;"
            );
            start(Program::new(&*code), Outcomes(ends)).unwrap();
            assert_eq!(ended.iter().collect::<Vec<_>>(), [OK]);
            malloc::left().saturating_sub(before)
        };
        let of_the_module = leaves(1);
        // The table has two places of 8 bytes for each note at the most, and that is no part of what stays of one.
        let notes = leaves(40).saturating_sub(16 * NOTES);
        assert!(
            notes > malloc::NOTE * (NOTES - 1500),
            "{} for each, {of_the_module}",
            notes / NOTES
        );
        let again = leaves(40);
        assert!(again < notes / 10, "{again} after {notes}");
    }

    /// How far ended programs had filled V8's list of imports when nothing began any more. The list may grow once more after the
    /// last program that began, by the most that [`MAX_IMPORTS`](crate::wasm::MAX_IMPORTS) allows each that runs with it. `wasm.rs` holds at compile
    /// time that this and [`malloc::MOST_NOTES_LEFT`] before fit into [`malloc::NOTES_THAT_FIT`]: 8,388,608 notes, so 128 MiB.
    #[cfg(feature = "ptrcomp")]
    struct List {
        /// Notes that ended programs had left when the last program began that did, counted one by one.
        before_the_last: usize,
        /// All that they had left at the end.
        notes: usize,
        /// What ended programs had left at the end, as the sample has seen it.
        left: usize,
    }

    /// From 40 instances, each with as many imports as one can have, and with functions of numbers of parameters that no program
    /// before has had.
    #[cfg(feature = "ptrcomp")]
    const FRESH: usize = 60_000;

    /// Runs one program after another, each leaving [`FRESH`] notes that are new to the process, until one does not begin. After
    /// each, `seen` gets all notes left by then and what the sample has seen of all that ended programs have left, and says what the
    /// sample should have seen instead.
    #[cfg(feature = "ptrcomp")]
    fn fill_the_list_of_imports(seen: impl Fn(usize, usize) -> usize) -> List {
        struct Outcomes(mpsc::Sender<u8>);
        impl Outlet for Outcomes {
            fn call(&self, _: u32, _: &mut Vec<u8>) {}
            fn leaving(&self, _: Lost) {}
            fn worn_out(&self, _: u32) {}
            fn ended(&self, body: Vec<u8>) {
                self.0.send(body[0]).unwrap();
            }
            fn broken(&self, violation: Violation) -> ! {
                panic!("{violation}")
            }
        }
        // Far more than it takes to fill all the room there is, if each note left one byte.
        let most_runs = malloc::NOTES_THAT_FIT / FRESH + 1;
        let mut notes: usize = 0;
        for runs in 0..most_runs {
            let left_before = malloc::left();
            let first = runs * 40;
            let code = format!(
                "{MODULES}
                 const module = new WebAssembly.Module(withImports(1500, 1500, 8));
                 const names = Array.from({{ length: {first} + 40 }}, (_, i) => 'a' + i);
                 // From {first} + 40 parameters down to {first} + 1.
                 const all = Array.from({{ length: 40 }}, (_, i) => new Function(...names.slice(i), ''));
                 let count = 0;
                 const next = () => all[Math.floor(count++ / 1500)];
                 const from = {{ '': {{ get 0() {{ return next(); }}, get ''() {{ return next(); }} }} }};
                 for (const _ of all) new WebAssembly.Instance(module, from);
                 export default true;"
            );
            let (ends, ended) = mpsc::channel();
            start(Program::new(&*code), Outcomes(ends)).unwrap();
            match ended.iter().collect::<Vec<_>>()[..] {
                [OK] => {}
                [NOT_BEGUN] => {
                    return List {
                        before_the_last: notes.saturating_sub(FRESH),
                        notes,
                        left: left_before,
                    };
                }
                ref other => panic!("run {runs} ended with {other:?}"),
            }
            notes += FRESH;
            let left = malloc::left();
            let sees = seen(notes, left);
            malloc::pretend_gone(left.saturating_sub(sees));
            malloc::pretend_left(sees.saturating_sub(left));
        }
        panic!("{notes} notes, and programs still begin");
    }

    /// The sample of `malloc` sees some 120 bytes for each note with its places in the table, and the floor is [`malloc::NOTE`]. So
    /// nothing begins any more well before ended programs have left as many as they may: `docs/neighbours.md` says before 70 percent,
    /// for programs such as these.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn the_list_of_imports_stays_in_its_room_with_what_the_sample_sees() {
        if !is_alone("run::tests::the_list_of_imports_stays_in_its_room_with_what_the_sample_sees")
        {
            return;
        }
        let list = fill_the_list_of_imports(|_, left| left);
        report(&list);
        assert!(
            list.notes < malloc::MOST_NOTES_LEFT / 10 * 7,
            "{} notes when nothing began any more",
            list.notes
        );
    }

    /// The bound stands on the sample, not on a count of notes, and the sample can see less than there is. Here it sees 79 bytes for
    /// each note, one less than [`malloc::NOTE`], and the list goes past its room: `docs/neighbours.md` says so, see
    /// <https://github.com/rifty-labs/isotape/issues/549>. Only what the sample has seen is set, V8 and the notes are real. When the
    /// notes are counted, this fails, and the warning has to go.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn the_list_of_imports_goes_past_its_room_when_the_sample_sees_less() {
        if !is_alone("run::tests::the_list_of_imports_goes_past_its_room_when_the_sample_sees_less")
        {
            return;
        }
        let list = fill_the_list_of_imports(|notes, _| (malloc::NOTE - 1) * notes);
        report(&list);
        assert!(
            list.before_the_last > malloc::MOST_NOTES_LEFT,
            "{} notes before the last program that began, {} bytes left as sampled at the end",
            list.before_the_last,
            list.left
        );
    }

    #[cfg(feature = "ptrcomp")]
    fn report(list: &List) {
        let List {
            before_the_last,
            notes,
            left,
        } = list;
        eprintln!(
            "{before_the_last} notes before the last program that began, of {} at most; {notes} at the end, {} bytes for each as sampled",
            malloc::MOST_NOTES_LEFT,
            left / notes.max(&1)
        );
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

    /// Pages cost the program nothing, but each array that shows them does, like any other array.
    #[test]
    fn what_v8_keeps_for_each_view_of_shared_bytes_counts() {
        if !is_alone("run::tests::what_v8_keeps_for_each_view_of_shared_bytes_counts") {
            return;
        }
        // Empty ones, because the system gives no process that many descriptors and mappings.
        let all: Vec<_> = (0..40_000)
            .map(|_| SharedBytes::new(&[]).unwrap())
            .collect();
        let (before, after) = with_6_mib_left(move |scope, control| {
            let before = control.memory.is_over();
            for bytes in &all {
                v8::scope!(let scope, scope);
                shared_bytes::view(scope, bytes).unwrap().unwrap();
            }
            (before, control.memory.is_over())
        });
        assert!(!before && after);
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
    /// in one: nothing begins any more in a process that has lost a thread or used up V8's types, and other
    /// tests of this one want to run programs.
    pub(crate) fn is_alone(name: &str) -> bool {
        is_alone_with(name, engine::abort, || ())
    }

    /// The same with another end of the process than to abort.
    pub(crate) fn is_alone_and_dies_by(name: &str, die: fn(&str) -> !) -> bool {
        is_alone_with(name, die, || ())
    }

    /// The same, with a flag of V8 that ours do not have.
    pub(crate) fn is_alone_with_flag(name: &str, flag: &str) -> bool {
        is_alone_with(name, engine::abort, || {
            v8::V8::set_flags_from_string(flag);
        })
    }

    /// The same with another end of the process than to abort, and with what comes before V8 starts.
    pub(crate) fn is_alone_with(name: &str, die: fn(&str) -> !, first: impl FnOnce()) -> bool {
        const ALONE: &str = "ISOTAPE_TEST_ALONE";
        if std::env::var_os(ALONE).is_some() {
            first();
            engine::start(die);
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

    /// Where V8 reads near address 0 the thread is lost, and where it follows a pointer to nowhere the process ends.
    /// The system reports both with the address 0 on x86.
    #[test]
    fn a_wild_pointer_is_no_null_pointer() {
        const WILD: &str = "ISOTAPE_TEST_WILD";
        let name = "run::tests::a_wild_pointer_is_no_null_pointer";
        let Some(address) = std::env::var_os(WILD) else {
            for (address, is_lost) in [("16", true), ("4702111234474983744", false)] {
                let ended = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", name])
                    .env(WILD, address)
                    .output()
                    .unwrap();
                // A test that fails ends with a code.
                let is_killed =
                    std::os::unix::process::ExitStatusExt::signal(&ended.status).is_some();
                assert_eq!(
                    (ended.status.success(), is_killed),
                    (is_lost, !is_lost),
                    "{address}: {ended:?}"
                );
            }
            return;
        };
        engine::start(engine::abort);
        let address = address.to_str().unwrap().parse().unwrap();
        let hears = on_a_thread(move |_| {
            sys::lost_at_zero(|| {
                let nothing: *const u64 = std::ptr::without_provenance(address);
                // SAFETY: nothing is there, so by the rules of Rust this must not be. A volatile read is one load of the
                // processor, and what the system does about that is the point. Nothing goes on after it on this thread.
                std::hint::black_box(unsafe { nothing.read_volatile() });
            });
        });
        assert_eq!(hears.recv(), Ok("leaving"));
        assert_eq!(hears.recv(), Ok("ended"));
    }

    /// Runs `body` where a program would run. What is said of the run can be heard.
    pub(crate) fn on_a_thread(
        body: impl FnOnce(&Arc<Running>) + Send + 'static,
    ) -> mpsc::Receiver<&'static str> {
        let (running, hears) = running(0);
        threads::run(Box::new(move || {
            isolate::guarded(&running, || body(&running));
        }))
        .unwrap();
        hears
    }

    /// A thread that is lost while its garbage is collected opens nothing any more, so the next one has its turn.
    #[cfg(feature = "ptrcomp")]
    fn the_next_one_has_its_turn_after(is_lost: fn(&Arc<Running>)) {
        let hears = on_a_thread(move |running| {
            let _turn = heap::InPlace::begin(false).unwrap();
            is_lost(running);
        });
        assert_eq!(hears.recv(), Ok("leaving"));
        let (says, has_its_turn) = mpsc::channel();
        std::thread::spawn(move || says.send(heap::InPlace::begin(false).is_some()));
        // Only so that a wait without end is seen.
        let has_its_turn = has_its_turn.recv_timeout(std::time::Duration::from_secs(60));
        assert_eq!(has_its_turn, Ok(true));
    }

    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_turn_ends_with_a_thread_that_v8_cannot_go_on_with() {
        if is_alone("run::tests::a_turn_ends_with_a_thread_that_v8_cannot_go_on_with") {
            the_next_one_has_its_turn_after(|_| isolate::lose_this_thread(Lost::OutOfMemory));
        }
    }

    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_turn_ends_with_a_thread_that_is_lost_in_malloc() {
        if is_alone("run::tests::a_turn_ends_with_a_thread_that_is_lost_in_malloc") {
            the_next_one_has_its_turn_after(|running| {
                let mut isolate = counts::isolate(v8::CreateParams::default());
                malloc::without_room(&running.control.memory, || {
                    isolate.low_memory_notification();
                });
            });
        }
    }

    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_turn_ends_with_a_thread_whose_stack_is_full() {
        fn deeper(frames: usize) -> usize {
            if frames == usize::MAX {
                return 0;
            }
            black_box(deeper(black_box(frames + 1))) + 1
        }
        if is_alone("run::tests::a_turn_ends_with_a_thread_whose_stack_is_full") {
            the_next_one_has_its_turn_after(|_| _ = deeper(0));
        }
    }

    /// Its memory comes back when the isolate is gone, and until then nobody else has to go for it.
    #[test]
    fn a_program_that_has_ended_is_on_its_way_out() {
        let hears = on_a_thread(|running| {
            let was_leaving = running.control.memory.is_leaving();
            running.finish();
            if !was_leaving && running.control.memory.is_leaving() {
                running.outlet.worn_out(0);
            }
        });
        assert_eq!(hears.recv(), Ok("worn out"));
        // Nor for one whose thread is lost.
        let (running, _hears) = running(0);
        assert!(!running.control.memory.is_leaving());
        running.control.give_up();
        assert!(running.control.memory.is_leaving());
    }

    /// The thread that reports lets go of the run when it has said everything. The lost one keeps two for
    /// ever: its own and that for V8's handlers.
    fn wait_for_the_report(ours: &Arc<Running>) {
        while Arc::strong_count(ours) > 3 {
            std::thread::yield_now();
        }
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
        let (running, hears) = running(0);
        let ours = running.clone();
        threads::run(Box::new(move || {
            isolate::guarded(&running, || {
                running.control.finish().unwrap();
                running.say_end(Vec::new());
                isolate::lose_this_thread(Lost::OutOfMemory);
            });
        }))
        .unwrap();
        assert_eq!(hears.recv(), Ok("ended"));
        assert_eq!(hears.recv(), Ok("leaving"));
        wait_for_the_report(&ours);
        assert_eq!(hears.try_recv(), Err(mpsc::TryRecvError::Empty));
    }

    /// It has nothing to read. In the worker each of its timers would keep the thread that reads from its sleep.
    #[test]
    fn a_program_that_expects_no_answer_is_not_to_read() {
        struct Asked(mpsc::Sender<&'static str>);
        impl Outlet for Asked {
            fn call(&self, _: u32, _: &mut Vec<u8>) {
                self.0.send("call").unwrap();
            }
            fn takes_over(&self, _: Option<Instant>) -> bool {
                self.0.send("asked").unwrap();
                false
            }
            fn leaving(&self, why: Lost) {
                panic!("{why:?}");
            }
            fn worn_out(&self, _: u32) {}
            fn ended(&self, _: Vec<u8>) {
                self.0.send("ended").unwrap();
            }
            fn broken(&self, violation: Violation) -> ! {
                panic!("{violation}")
            }
        }
        for (calls, first) in [("", &["ended"][..]), ("f();", &["call", "asked"])] {
            let (says, hears) = mpsc::channel();
            let code = format!(
                "export default (_, {{ f }}) => {{ {calls} return new Promise((done) => setTimeout(done, 1)); }}"
            );
            start(Program::new(code).host_function("f"), Asked(says)).unwrap();
            let said: Vec<_> = hears.iter().take(first.len()).collect();
            assert_eq!(said, first);
            // Until it is gone.
            hears.iter().for_each(drop);
        }
    }

    /// We know of no way for that to happen, so the test does it. The process lives, and a setup is not taken for done.
    #[test]
    fn a_run_that_v8_stops_by_itself_ends_with_an_error_of_ours() {
        struct Ends(mpsc::Sender<Vec<u8>>);
        impl Outlet for Ends {
            fn call(&self, _: u32, _: &mut Vec<u8>) {
                unreachable!("no host functions");
            }
            fn leaving(&self, why: Lost) {
                panic!("{why:?}");
            }
            fn worn_out(&self, _: u32) {
                panic!("nothing was left behind");
            }
            fn ended(&self, body: Vec<u8>) {
                self.0.send(body).unwrap();
            }
            fn broken(&self, violation: Violation) -> ! {
                panic!("{violation}")
            }
        }
        if !is_alone("run::tests::a_run_that_v8_stops_by_itself_ends_with_an_error_of_ours") {
            return;
        }
        const ENDLESS: &str = "while (true) {}";
        let (says, hears) = mpsc::channel();
        let outlet = || Ends(says.clone());
        let program = || start(Program::new(ENDLESS), outlet()).unwrap();
        let setup = || crate::prepare(crate::Setup::new(ENDLESS), outlet()).unwrap();
        for run in [program(), setup()] {
            let body = loop {
                match hears.try_recv() {
                    Ok(body) => break body,
                    Err(_) => run.0.control.terminate_unseen(),
                }
            };
            // The number of an error in docs/protocol.md.
            assert_eq!(body[0], 1, "{body:?}");
            let text = String::from_utf8_lossy(&body);
            assert!(text.contains("nobody had asked for it"), "{text}");
        }
    }

    /// So long that no test gets there.
    const HOURS: Duration = Duration::from_secs(10_000);

    #[derive(Debug, PartialEq)]
    enum Said {
        Called(&'static str, u32),
        Leaving(&'static str),
        /// The number of its outcome in docs/protocol.md.
        Ended(&'static str, u8),
        /// The same, and its thread is not back.
        Stays(&'static str, u8),
        Back(&'static str),
    }

    /// Does `when_called` on the thread of the program: V8 cannot stop it there.
    struct Named<F> {
        name: &'static str,
        said: mpsc::Sender<Said>,
        when_called: F,
        wall_ms: mpsc::Sender<f64>,
    }

    impl<F: Fn() + Send + Sync + 'static> Outlet for Named<F> {
        fn call(&self, call: u32, _: &mut Vec<u8>) {
            self.said.send(Said::Called(self.name, call)).unwrap();
            (self.when_called)();
        }
        fn leaving(&self, why: Lost) {
            assert_eq!(why, Lost::DidNotStop);
            self.said.send(Said::Leaving(self.name)).unwrap();
        }
        fn worn_out(&self, _: u32) {
            panic!("nothing was left behind");
        }
        fn ended(&self, body: Vec<u8>) {
            let wall_ms = *body[body.len() - 16..].first_chunk().unwrap();
            _ = self.wall_ms.send(f64::from_le_bytes(wall_ms));
            // Before the three times.
            let said = match body[body.len() - 25] >> 1 {
                0 => Said::Ended,
                _ => Said::Stays,
            };
            self.said.send(said(self.name, body[0])).unwrap();
        }
        fn back(&self) {
            self.said.send(Said::Back(self.name)).unwrap();
        }
        fn broken(&self, violation: Violation) -> ! {
            panic!("{violation}")
        }
    }

    const OK: u8 = 0;
    const LIMIT: u8 = 2;
    const CANCELLED: u8 = 3;
    const NOT_BEGUN: u8 = 8;

    /// A process with runs in it, and all it says.
    struct Process(mpsc::Sender<Said>, mpsc::Receiver<Said>);

    impl Process {
        fn new() -> Self {
            let (said, hears) = mpsc::channel();
            Self(said, hears)
        }

        fn start(
            &self,
            name: &'static str,
            program: Program,
            grace: Grace,
            when_called: impl Fn() + Send + Sync + 'static,
        ) -> (Run, mpsc::Receiver<f64>) {
            let (wall_ms, hears_wall_ms) = mpsc::channel();
            let outlet = Named {
                name,
                said: self.0.clone(),
                when_called,
                wall_ms,
            };
            let run = start_with(program, outlet, grace).unwrap();
            (run, hears_wall_ms)
        }

        /// A program that needs nothing.
        fn start_small(&self, name: &'static str) -> (Run, mpsc::Receiver<f64>) {
            self.start(name, Program::new("export default 1"), Grace::USUAL, || {})
        }

        #[track_caller]
        fn says(&self, expected: Said) {
            assert_eq!(self.1.recv().unwrap(), expected);
        }

        /// These, in any order.
        #[track_caller]
        fn says_all(&self, mut expected: Vec<Said>) {
            while !expected.is_empty() {
                let said = self.1.recv().unwrap();
                let at = expected.iter().position(|it| *it == said);
                expected.remove(at.unwrap_or_else(|| panic!("{said:?}, not one of {expected:?}")));
            }
        }

        /// For as long as a small program would need.
        #[track_caller]
        fn says_nothing(&self) {
            for _ in 0..200_000 {
                std::thread::yield_now();
            }
            assert_eq!(self.1.try_recv(), Err(mpsc::TryRecvError::Empty));
        }
    }

    fn calls_host() -> Program {
        Program::new("export default (_, host) => host.go().catch(() => 1)").host_function("go")
    }

    /// The outlet runs on the thread of the program and holds locks that all runs share. If its memory counted,
    /// the program could be lost there and nobody could go on.
    #[test]
    fn memory_of_the_outlet_is_not_the_programs() {
        struct Takes(mpsc::Sender<Said>);
        impl Outlet for Takes {
            fn call(&self, call: u32, _: &mut Vec<u8>) {
                take(600 << 20);
                self.0.send(Said::Called("takes", call)).unwrap();
            }
            fn waits(&self) {
                take(600 << 20);
            }
            fn leaving(&self, _: Lost) {
                self.0.send(Said::Leaving("takes")).unwrap();
            }
            fn worn_out(&self, _: u32) {}
            fn ended(&self, body: Vec<u8>) {
                take(600 << 20);
                self.0.send(Said::Ended("takes", body[0])).unwrap();
            }
            fn broken(&self, violation: Violation) -> ! {
                panic!("{violation}")
            }
        }
        if !is_alone("run::tests::memory_of_the_outlet_is_not_the_programs") {
            return;
        }
        let process = Process::new();
        let run = start(calls_host(), Takes(process.0.clone())).unwrap();
        process.says(Said::Called("takes", 1));
        run.answer(1, Answer::Failed);
        process.says(Said::Ended("takes", OK));
    }

    /// The runs that have a part in the bound of the process are those that the service counts: it sends another one when it
    /// hears the end, or, if the end says that something stays, when it hears that the thread is back.
    struct CountsPlaces(mpsc::Sender<(&'static str, usize)>);

    impl CountsPlaces {
        fn say(&self, what: &'static str) {
            self.0.send((what, process::places().0)).unwrap();
        }
    }

    impl Outlet for CountsPlaces {
        fn call(&self, _: u32, _: &mut Vec<u8>) {
            self.say("call");
        }
        fn leaving(&self, _: Lost) {
            self.say("leaving");
        }
        fn worn_out(&self, _: u32) {}
        fn ended(&self, _: Vec<u8>) {
            self.say("ended");
        }
        fn back(&self) {
            self.say("back");
        }
        fn broken(&self, violation: Violation) -> ! {
            panic!("{violation}")
        }
    }

    #[test]
    fn a_run_that_has_ended_has_no_part_in_the_bound() {
        if !is_alone("run::tests::a_run_that_has_ended_has_no_part_in_the_bound") {
            return;
        }
        let (says, hears) = mpsc::channel();
        let program =
            Program::new("export default (_, host) => void host.call()").host_function("call");
        let _run = start(program, CountsPlaces(says)).unwrap();
        assert_eq!(
            hears.iter().take(2).collect::<Vec<_>>(),
            [("call", 1), ("ended", 0)]
        );
        // One that is refused never had one.
        let (says, _hears) = mpsc::channel();
        let program = Program::new("").limits(Limits {
            heap_bytes: 1,
            ..Limits::default()
        });
        assert!(start(program, CountsPlaces(says)).is_err());
        assert_eq!(process::places(), (0, 0));
    }

    /// What is said of a run, how many runs have a place then, and how many isolates are there whose program has ended.
    /// Does `when_called` on the thread of the program: V8 cannot stop it there.
    struct CountsIsolates<F>(mpsc::Sender<(&'static str, usize, isize)>, F);

    impl<F> CountsIsolates<F> {
        fn say(&self, what: &'static str) {
            let counted = (what, process::places().0, process::leaving());
            self.0.send(counted).unwrap();
        }
    }

    impl<F: Fn() + Send + Sync + 'static> Outlet for CountsIsolates<F> {
        fn call(&self, _: u32, _: &mut Vec<u8>) {
            self.say("call");
            (self.1)();
        }
        fn leaving(&self, _: Lost) {
            self.say("leaving");
        }
        fn worn_out(&self, _: u32) {}
        fn ended(&self, _: Vec<u8>) {
            self.say("ended");
        }
        fn back(&self) {
            self.say("back");
        }
        fn broken(&self, violation: Violation) -> ! {
            panic!("{violation}")
        }
    }

    /// Whoever has a place may have a program in memory. If the next one came while a large one is still there, a tenant could have
    /// twice as many as it has places.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_large_program_keeps_its_place_until_its_isolate_is_gone() {
        if !is_alone("run::tests::a_large_program_keeps_its_place_until_its_isolate_is_gone") {
            return;
        }
        let said = |code: &str| {
            let (says, hears) = mpsc::channel();
            let limits = Limits {
                value_bytes: 1000,
                ..Limits::default()
            };
            let program = Program::new(code).limits(limits);
            drop(start(program, CountsIsolates(says, || ())).unwrap());
            hears.iter().collect::<Vec<_>>()
        };
        // Its place is free at once: no message more, and the next one need not wait.
        assert_eq!(said("export default 1"), [("ended", 0, 1)]);
        let many = "const all = Array.from({ length: 100_000 }, () => new Uint8Array(100));";
        let one = "const all = new Uint8Array(20 << 20);";
        let on_the_heap = "const all = new Array(4_000_000).fill(1.5);";
        let ends = [
            "export default all.length",
            "throw all.length",
            "export default 'x'.repeat(2000)",
        ];
        // Each takes 10 MiB from `malloc`.
        let working_memory = "const words = new Intl.Segmenter('en');
            const all = [1, 2].map(() => words.segment('a b '.repeat(1 << 20)));";
        // V8 collects no garbage for it, so nobody has asked how much there is: some 30 MiB.
        let machine_code = "const all = [], words = Array.from({ length: 400 }, (_, i) => `k${i}(?:[a-z]{1,4}|[0-9]{1,4})`).join('|');
            for (let i = 0; i < 60; i++) { all.push(new RegExp(`${words}|u${i}`)); all[i].test('nope'); }";
        for keeps in [many, one, on_the_heap, working_memory, machine_code] {
            for end in ends {
                let code = format!("{keeps} globalThis.all = all; {end}");
                assert_eq!(said(&code), [("ended", 1, 1), ("back", 0, 0)], "{code}");
            }
        }
        // Its form is made after the second run. That is no reason to say so before the memory is free.
        let kept =
            KeptText::from("globalThis.all = new Uint8Array(20 << 20); export default () => 1");
        let made = counts().forms_made;
        for forms in [0, 1, 1] {
            let (says, hears) = mpsc::channel();
            drop(start(Program::new(kept.clone()), CountsIsolates(says, || ())).unwrap());
            let said = hears.iter().collect::<Vec<_>>();
            assert_eq!(said, [("ended", 1, 1), ("back", 0, 0)]);
            assert_eq!(counts().forms_made, made + forms);
        }
    }

    /// Whoever hears `back` sends the next run of the tenant. It must find its share of the heap free. And if programs have left so much
    /// that nothing more should come here, that has to be known by then.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_large_program_is_back_after_its_share_and_after_the_process_is_worn_out() {
        /// What is said, and how much of the heap the runs have then.
        struct SharesOfTheHeap(mpsc::Sender<(&'static str, bool)>);
        impl SharesOfTheHeap {
            fn say(&self, what: &'static str) {
                self.0.send((what, heap::heap_sums().0 > 0)).unwrap();
            }
        }
        impl Outlet for SharesOfTheHeap {
            fn call(&self, _: u32, _: &mut Vec<u8>) {}
            fn leaving(&self, _: Lost) {
                self.say("leaving");
            }
            fn worn_out(&self, _: u32) {
                self.say("worn out");
            }
            fn ended(&self, _: Vec<u8>) {
                self.say("ended");
            }
            fn back(&self) {
                self.say("back");
            }
            fn broken(&self, violation: Violation) -> ! {
                panic!("{violation}")
            }
        }
        if !is_alone(
            "run::tests::a_large_program_is_back_after_its_share_and_after_the_process_is_worn_out",
        ) {
            return;
        }
        malloc::pretend_left(290 << 20);
        let (says, hears) = mpsc::channel();
        let program = Program::new("globalThis.all = new Uint8Array(20 << 20); export default 1");
        drop(start(program, SharesOfTheHeap(says)).unwrap());
        assert_eq!(
            hears.iter().collect::<Vec<_>>(),
            [("ended", true), ("worn out", true), ("back", false)]
        );
    }

    /// Its end is said while it is still at work. Then the size does not matter: `back` comes in any case.
    #[test]
    fn a_late_program_keeps_its_place_until_its_isolate_is_gone() {
        if !is_alone("run::tests::a_late_program_keeps_its_place_until_its_isolate_is_gone") {
            return;
        }
        let (says, hears) = mpsc::channel();
        let (come_back, waits) = mpsc::channel::<()>();
        let waits = Mutex::new(waits);
        let outlet = CountsIsolates(says, move || waits.lock().unwrap().recv().unwrap());
        let grace = Grace {
            end: Duration::ZERO,
            work: HOURS,
            wall: HOURS,
        };
        let run = start_with(calls_host(), outlet, grace).unwrap();
        assert_eq!(hears.recv(), Ok(("call", 1, 0)));
        run.cancel();
        // Else it would keep the outlet.
        drop(run);
        assert_eq!(hears.recv(), Ok(("ended", 1, 0)));
        come_back.send(()).unwrap();
        assert_eq!(hears.iter().collect::<Vec<_>>(), [("back", 0, 0)]);
    }

    /// The outlet may keep the part for as long as the last message is on its way. That is the end only if the thread does not go on.
    #[test]
    fn a_run_has_its_part_until_its_last_message_is_out() {
        if !is_alone("run::tests::a_run_has_its_part_until_its_last_message_is_out") {
            return;
        }
        type Said = (&'static str, Option<Part>);
        struct KeepsPart(mpsc::Sender<Said>);
        impl Outlet for KeepsPart {
            fn call(&self, _: u32, _: &mut Vec<u8>) {}
            fn leaving(&self, _: Lost) {}
            fn worn_out(&self, _: u32) {}
            fn ended(&self, _: Vec<u8>) {
                self.0.send(("ended", None)).unwrap();
            }
            fn ended_with(&self, _: Vec<u8>, part: Part) {
                self.0.send(("ended with", Some(part))).unwrap();
            }
            fn back_with(&self, part: Part) {
                self.0.send(("back with", Some(part))).unwrap();
            }
            fn broken(&self, violation: Violation) -> ! {
                panic!("{violation}")
            }
        }
        for goes_on in [false, true] {
            let (says, hears) = mpsc::channel();
            let run = running_with(&Limits::default(), 1, KeepsPart(says));
            if goes_on {
                run.control.stop(Stop::Cancelled);
                run.say_overdue();
                assert!(run.finish().is_none());
                run.say_back_if_awaited();
            } else {
                run.say_end(Vec::new());
            }
            drop(run);
            let said: Vec<Said> = hears.iter().collect();
            let order: Vec<_> = said.iter().map(|(what, _)| *what).collect();
            let expected: &[_] = if goes_on {
                &["ended", "back with"]
            } else {
                &["ended with"]
            };
            assert_eq!(order, expected);
            assert_eq!(process::places().0, 1, "also if the run itself is gone");
            // The addresses are shared among those that are at work, and this one takes none any more.
            assert_eq!(process::runs(), 0);
            drop(said);
            assert_eq!(process::places(), (0, 0));
        }
    }

    /// It has a limit of its own, however long it is.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_message_is_no_working_memory_of_its_program() {
        struct Held(mpsc::Sender<usize>);
        impl Outlet for Held {
            fn call(&self, _: u32, message: &mut Vec<u8>) {
                let running = isolate::running_here().unwrap();
                // As if it had to wait.
                std::mem::forget(std::mem::take(message));
                self.0.send(running.control.memory.held()).unwrap();
            }
            fn leaving(&self, _: Lost) {}
            fn worn_out(&self, _: u32) {}
            fn ended(&self, _: Vec<u8>) {}
            fn broken(&self, violation: Violation) -> ! {
                panic!("{violation}")
            }
        }
        if !is_alone("run::tests::a_message_is_no_working_memory_of_its_program") {
            return;
        }
        let code = "export default (_, host) => {
            const bytes = [100, ...Array(20).fill(900 * 1024)].map((length) => new Uint8Array(length));
            for (const one of bytes) void host.call(one);
          }";
        let program = Program::new(code).host_function("call").limits(Limits {
            value_bytes: 32 << 20,
            ..Limits::default()
        });
        let (says, hears) = mpsc::channel();
        drop(start(program, Held(says)).unwrap());
        let held: Vec<_> = hears.iter().collect();
        assert_eq!(held.len(), 21);
        assert!(held[20] < held[0] + 900 * 1024, "{held:?}");
    }

    #[test]
    fn a_run_that_does_not_stop_keeps_its_part_of_the_bound() {
        if !is_alone("run::tests::a_run_that_does_not_stop_keeps_its_part_of_the_bound") {
            return;
        }
        let accept = || {
            let (says, hears) = mpsc::channel();
            let (outlet, held) = (CountsPlaces(says), Held::default());
            let (limits, account) = (Limits::default(), Account::of(1));
            let running = Running::accept(&limits, held, account, false, outlet, Grace::USUAL);
            (running.unwrap(), hears)
        };
        let (late, hears) = accept();
        late.control.stop(Stop::Cancelled);
        late.say_overdue();
        assert_eq!(hears.recv(), Ok(("ended", 1)));
        assert!(late.finish().is_none());
        // Its isolate is still there.
        assert_eq!(process::places().0, 1);
        late.say_back_if_awaited();
        assert_eq!(hears.recv(), Ok(("back", 0)));
        // This one never comes back.
        let (lost, hears) = accept();
        lost.control.stop(Stop::Cancelled);
        lost.give_up();
        assert_eq!(hears.recv(), Ok(("leaving", 1)));
        assert_eq!(hears.recv(), Ok(("ended", 1)));
        assert!(lost.finish().is_none());
        // Its thread came to its end after all. What it has sent can still wait, and the process has to end in any case.
        drop(lost);
        assert_eq!(process::places().0, 1);
    }

    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_run_whose_form_is_being_made_keeps_its_part_of_the_bound() {
        if !is_alone("run::tests::a_run_whose_form_is_being_made_keeps_its_part_of_the_bound") {
            return;
        }
        let code = KeptText::from("export default () => 1");
        let run = || {
            let (says, hears) = mpsc::channel();
            drop(start(Program::new(code.clone()), CountsPlaces(says)).unwrap());
            hears.iter().collect::<Vec<_>>()
        };
        assert_eq!(run(), [("ended", 0)]);
        assert_eq!(run(), [("ended", 1), ("back", 0)]);
        assert_eq!(run(), [("ended", 0)]);
    }

    /// Also while the state is loaded once to prove it: that is a run beside it.
    #[test]
    fn a_setup_has_its_part_of_the_bound() {
        if !is_alone("run::tests::a_setup_has_its_part_of_the_bound") {
            return;
        }
        let (says, hears) = mpsc::channel();
        let setup = crate::Setup::new("globalThis.x = 1");
        let limits = Limits::default();
        let _run = crate::prepare(setup, CountsPlaces(says)).unwrap();
        // It sends no value.
        let part = limits.heap_bytes + limits.array_buffer_bytes + 2 * limits.output_bytes;
        assert_eq!(process::places(), (1, part));
        assert_eq!(hears.recv(), Ok(("ended", 0)));
    }

    /// A thread that is lost while it makes a form costs the process, and its neighbours with it.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn no_form_is_made_if_the_process_could_be_lost_for_it() {
        struct Holds(usize, mpsc::Sender<Said>);
        impl Outlet for Holds {
            fn call(&self, _: u32, _: &mut Vec<u8>) {
                let running = isolate::running_here().unwrap();
                malloc::hold(&running.control.memory, self.0);
            }
            fn leaving(&self, _: Lost) {
                self.1.send(Said::Leaving("it")).unwrap();
            }
            fn worn_out(&self, _: u32) {}
            fn ended(&self, body: Vec<u8>) {
                self.1.send(Said::Ended("it", body[0])).unwrap();
            }
            fn back(&self) {
                self.1.send(Said::Back("it")).unwrap();
            }
            fn broken(&self, violation: Violation) -> ! {
                panic!("{violation}")
            }
        }
        if !is_alone("run::tests::no_form_is_made_if_the_process_could_be_lost_for_it") {
            return;
        }
        let run = |code: &KeptText, bytes: usize| {
            let (says, said) = mpsc::channel();
            let program = Program::new(code.clone()).host_function("go");
            drop(start(program, Holds(bytes, says)).unwrap());
            said
        };
        const MIB: usize = 1 << 20;
        // The next bytes are too many for the program itself, for all programs together, or for both: then the thread
        // would be lost.
        for (own, all) in [(255 * MIB, 0), (0, 2040 * MIB), (255 * MIB, 3200 * MIB)] {
            let functions = "()=>{},".repeat(40_000);
            let code = format!(
                "const all = [{functions}]; export default (_, {{ go }}) => {{ go(); return {own} }}"
            );
            let code = KeptText::from(code.as_str());
            let made = counts().forms_made;
            assert_eq!(
                run(&code, 0).iter().collect::<Vec<_>>(),
                [Said::Ended("it", OK)]
            );
            malloc::while_others_hold(all, || {
                let said = run(&code, own);
                assert_eq!(said.recv(), Ok(Said::Ended("it", OK)));
                // A program that holds so much itself keeps its place until that is gone.
                let back = (own > 0).then_some(Said::Back("it"));
                assert_eq!(said.recv().ok(), back);
            });
            assert_eq!(counts().forms_made, made);
            // Nothing begins in a process in which programs have left too much, and these bytes were never there.
            malloc::pretend_gone(own);
            // It is not given up.
            let said: Vec<_> = run(&code, 0).iter().collect();
            assert_eq!(said, [Said::Ended("it", OK), Said::Back("it")]);
            assert_eq!(counts().forms_made, made + 1);
        }
    }

    /// While a thread makes one form after another, programs go on beside it and can take more.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn before_each_form_it_is_asked_whether_there_is_room() {
        struct Ends(mpsc::Sender<()>);
        impl Outlet for Ends {
            fn call(&self, _: u32, _: &mut Vec<u8>) {}
            fn leaving(&self, _: Lost) {
                panic!("a thread is lost");
            }
            fn worn_out(&self, _: u32) {}
            fn ended(&self, body: Vec<u8>) {
                assert_eq!(body[0], OK);
                self.0.send(()).unwrap();
            }
            fn broken(&self, violation: Violation) -> ! {
                panic!("{violation}")
            }
        }
        if !is_alone("run::tests::before_each_form_it_is_asked_whether_there_is_room") {
            return;
        }
        const OTHERS: isize = 2040 << 20;
        let module = KeptText::from("export default 1");
        let code = KeptText::from("import one from 'one'; export default () => one");
        let forms_made = || {
            let (ends, ended) = mpsc::channel();
            let program = Program::new(code.clone()).module("one", module.clone());
            let before = counts().forms_made;
            drop(start(program, Ends(ends)).unwrap());
            // Until all of it is gone.
            assert_eq!(ended.iter().count(), 1);
            counts().forms_made - before
        };
        assert_eq!(forms_made(), 0);
        *modules::AFTER_A_FORM.lock().unwrap() = Some(|| malloc::let_others_hold(OTHERS));
        assert_eq!(forms_made(), 1);
        malloc::let_others_hold(-OTHERS);
        // The next run makes the other one.
        assert_eq!(forms_made(), 1);
    }

    /// Whoever hears of the end of a run may start the next one at once, also in this process. That one
    /// must not pay for a thread that is not back yet: not with its time, and not with its life.
    #[test]
    fn a_run_waits_for_a_thread_that_is_overdue() {
        if !is_alone("run::tests::a_run_waits_for_a_thread_that_is_overdue") {
            return;
        }
        let process = Process::new();
        let (come_back, waits) = mpsc::channel();
        let waits = Mutex::new(waits);
        let at_once = Grace {
            end: Duration::ZERO,
            work: HOURS,
            wall: HOURS,
        };
        let (late, _) = process.start("late", calls_host(), at_once, move || {
            waits.lock().unwrap().recv().unwrap()
        });
        process.says(Said::Called("late", 1));
        late.cancel();
        process.says(Said::Stays("late", CANCELLED));

        let began = Instant::now();
        let (_, wall_ms) = process.start_small("next");
        let started = Instant::now();
        process.says_nothing();
        // One that waits need not wait for its end.
        let (cancelled, _) = process.start_small("cancelled");
        cancelled.cancel();
        process.says(Said::Ended("cancelled", CANCELLED));
        process.says_nothing();
        let waited = started.elapsed();
        come_back.send(()).unwrap();

        process.says_all(vec![Said::Back("late"), Said::Ended("next", OK)]);
        let ran = began.elapsed() - waited;
        let wall_ms = wall_ms.recv().unwrap();
        assert!(wall_ms <= ran.as_secs_f64() * 1000.0, "{wall_ms} {ran:?}");
        process.start_small("last");
        process.says(Said::Ended("last", OK));
    }

    /// Then the service does not start one more here.
    #[test]
    fn a_program_that_is_known_to_be_lost_says_so_before_its_end() {
        if !is_alone("run::tests::a_program_that_is_known_to_be_lost_says_so_before_its_end") {
            return;
        }
        let process = Process::new();
        let grace = Grace {
            end: Duration::ZERO,
            work: Duration::ZERO,
            wall: HOURS,
        };
        let (lost, _) = process.start("lost", calls_host(), grace, || {
            loop {
                std::thread::park();
            }
        });
        process.says(Said::Called("lost", 1));
        lost.cancel();
        process.says(Said::Leaving("lost"));
        process.says(Said::Stays("lost", CANCELLED));
        process.start_small("next");
        process.says(Said::Ended("next", NOT_BEGUN));
    }

    #[test]
    fn a_run_that_waited_for_a_thread_that_is_lost_does_not_begin() {
        if !is_alone("run::tests::a_run_that_waited_for_a_thread_that_is_lost_does_not_begin") {
            return;
        }
        let process = Process::new();
        let (work, waits) = mpsc::channel();
        let waits = Mutex::new(waits);
        let grace = Grace {
            end: Duration::ZERO,
            work: Duration::from_millis(20),
            wall: HOURS,
        };
        let (lost, _) = process.start("lost", calls_host(), grace, move || {
            waits.lock().unwrap().recv().unwrap();
            loop {
                std::hint::spin_loop();
            }
        });
        process.says(Said::Called("lost", 1));
        lost.cancel();
        process.says(Said::Stays("lost", CANCELLED));
        process.start_small("next");
        process.says_nothing();
        work.send(()).unwrap();
        process.says(Said::Leaving("lost"));
        process.says(Said::Ended("next", NOT_BEGUN));
        process.says_nothing();
    }

    /// The thread can come back between the decision that it is lost and the word that the process leaves.
    #[test]
    fn a_thread_that_comes_back_too_late_lets_no_run_begin() {
        if !is_alone("run::tests::a_thread_that_comes_back_too_late_lets_no_run_begin") {
            return;
        }
        let process = Process::new();
        let (late, hears) = running(0);
        late.control.stop(Stop::Cancelled);
        late.say_overdue();
        assert_eq!(hears.recv(), Ok("ended"));
        process.start_small("next");
        let given_up = late.control.give_up();
        assert!(late.finish().is_none());
        process.says_nothing();
        late.leave(Lost::DidNotStop);
        drop(given_up);
        process.says(Said::Ended("next", NOT_BEGUN));
    }

    /// What it holds counts on after its end was said, and so does the ceiling.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_thread_that_takes_too_much_after_its_end_is_lost() {
        if !is_alone("run::tests::a_thread_that_takes_too_much_after_its_end_is_lost") {
            return;
        }
        let process = Process::new();
        let (go_on, waits) = mpsc::channel();
        let (hand_over, ours) = mpsc::channel();
        let hears = on_a_thread(move |running| {
            hand_over.send(running.clone()).unwrap();
            let _owner = malloc::Owner::enter(running.control.memory.clone());
            take(400 << 20);
            running.control.stop(Stop::Cancelled);
            running.say_overdue();
            waits.recv().unwrap();
            take(200 << 20);
        });
        assert_eq!(hears.recv(), Ok("ended"));
        assert!(malloc::held_by_all() >= 400 << 20);
        process.start_small("next");
        process.says_nothing();
        go_on.send(()).unwrap();
        assert_eq!(hears.recv(), Ok("leaving"));
        process.says(Said::Ended("next", NOT_BEGUN));
        wait_for_the_report(&ours.recv().unwrap());
        assert_eq!(hears.try_recv(), Err(mpsc::TryRecvError::Empty));
    }

    /// The worst a program can do to the others: it does not work, so only the time that passes tells that
    /// it is late. Among strangers its thread is lost then, at once. Else a tenant could do this again and
    /// again, and each time all others would wait.
    #[test]
    fn nobody_waits_for_the_thread_of_a_stranger() {
        if !is_alone("run::tests::nobody_waits_for_the_thread_of_a_stranger") {
            return;
        }
        let process = Process::new();
        let outlet = Named {
            name: "hostile",
            said: process.0.clone(),
            when_called: || {
                loop {
                    std::thread::park();
                }
            },
            wall_ms: mpsc::channel().0,
        };
        let hostile = start(calls_host().among_strangers(), outlet).unwrap();
        process.says(Said::Called("hostile", 1));
        hostile.cancel();
        // In this order the service hears that it needs a new process before it could send one more here.
        process.says(Said::Leaving("hostile"));
        process.says(Said::Stays("hostile", CANCELLED));
        process.start_small("neighbour");
        process.says(Said::Ended("neighbour", NOT_BEGUN));
    }

    /// Else there would be room for the next run, on one more thread, and nothing would bound how many wait so. But its machine code
    /// is gone, and others may need the room.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_thread_that_waits_to_give_back_its_blocks_has_its_share_of_the_heap() {
        if !is_alone(
            "run::tests::a_thread_that_waits_to_give_back_its_blocks_has_its_share_of_the_heap",
        ) {
            return;
        }
        let process = Process::new();
        let mut have_a_share = 0;
        let mut code_is_open = usize::MAX;
        malloc::keep_the_turn(|| {
            // V8 makes machine code for an expression when it is used once more.
            let uses =
                "const it = /a+b/; for (let i = 0; i < 9; i++) it.test('aab'); export default 1";
            let program = Program::new(uses).among_strangers();
            process.start("stranger", program, Grace::USUAL, || {});
            process.says(Said::Ended("stranger", OK));
            let began = Instant::now();
            // Only so that the test ends if it never asks.
            while malloc::ASKED_FOR_A_TURN.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                assert!(began.elapsed() < Duration::from_secs(20));
                std::thread::yield_now();
            }
            have_a_share = heap::how_many_run();
            code_is_open = code::open();
        });
        assert_eq!((have_a_share, code_is_open), (1, 0));
    }

    /// V8 collects garbage a few times more after the stop, and nothing can interrupt it. With 1 GiB
    /// that takes seconds. Here the end is said at once, and there is no bound but that for work, so that
    /// neither a small heap nor a slow machine changes what happens.
    #[test]
    fn a_program_whose_heap_is_full_is_overdue_and_not_lost() {
        if !is_alone("run::tests::a_program_whose_heap_is_full_is_overdue_and_not_lost") {
            return;
        }
        let process = Process::new();
        let limits = |heap_bytes| Limits {
            heap_bytes,
            wall_time: HOURS,
            cpu_time: HOURS,
            ..Limits::default()
        };
        let grace = Grace {
            end: Duration::ZERO,
            wall: HOURS,
            ..Grace::USUAL
        };
        let beside = calls_host().limits(limits(16 << 20));
        let (beside, _) = process.start("beside", beside, grace, || {});
        process.says(Said::Called("beside", 1));
        // Many small things. The copy of one that grows may be more than V8 has room for at the end, and
        // then the program is lost.
        let fills = Program::new("let all; while (true) all = [all]");
        process.start("fills", fills.limits(limits(256 << 20)), grace, || {});
        // Whoever is first says its end: the watchdog, or the program's own thread, on a machine that is very busy.
        let mut then = vec![Said::Ended("next", OK)];
        match process.1.recv().unwrap() {
            Said::Ended("fills", LIMIT) => {}
            Said::Stays("fills", LIMIT) => then.push(Said::Back("fills")),
            // It came back while the watchdog was about to say so.
            Said::Back("fills") => process.says(Said::Stays("fills", LIMIT)),
            other => panic!("{other:?}"),
        }
        process.start_small("next");
        process.says_all(then);
        beside.answer(1, Answer::Failed);
        process.says(Said::Ended("beside", OK));
    }

    /// An ordinary mistake in a program: it ends that program and leaves the process to the next one. V8 needs the
    /// old table and one of twice the size at the same time, which is far more than the limit.
    ///
    /// Here no time makes a thread lost, so a slow machine changes nothing, and only the thread itself says the end. If V8
    /// does not stop such a program, it goes on growing: it is lost for that, or has far more open at its end. With a
    /// larger heap a `Map` would not: its next table is the largest that V8 makes.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn what_grows_without_end_stops_before_it_grows_again() {
        use std::io::Write as _;

        const HEAP: usize = 64 << 20;
        /// Says the outcome, and what is open in the range while the program, whose code this is, still has all of it.
        struct Opens(mpsc::Sender<([u8; 2], usize)>, &'static str);
        impl Outlet for Opens {
            fn call(&self, _: u32, _: &mut Vec<u8>) {}
            fn leaving(&self, why: Lost) {
                // Nothing begins any more in this process, and nobody may hear a panic on this thread. What `eprintln!`
                // says in a test is kept until its end, which does not come.
                _ = writeln!(std::io::stderr(), "lost, {why:?}: {}", self.1);
                std::process::exit(1);
            }
            fn worn_out(&self, _: u32) {
                panic!("nothing was left behind");
            }
            fn ended(&self, body: Vec<u8>) {
                let outcome = *body.first_chunk().unwrap();
                self.0.send((outcome, heap::heap_range().1)).unwrap();
            }
            fn broken(&self, violation: Violation) -> ! {
                panic!("{violation}")
            }
        }
        if !is_alone("run::tests::what_grows_without_end_stops_before_it_grows_again") {
            return;
        }
        let grace = Grace {
            end: HOURS,
            work: HOURS,
            wall: HOURS,
        };
        let limits = Limits {
            wall_time: HOURS,
            cpu_time: HOURS,
            ..Limits::default()
        };
        for code in [
            "const all = {}; for (let i = 0;; i++) all[i * 1_000_003 % 4_294_967_291] = i",
            "const all = new Map(); for (let i = 0;; i++) all.set(i, i)",
            "const all = []; for (let i = 0;; i++) all.push(i)",
            "const all = []; for (;;) all.push([])",
            // Calls beyond the 64 in flight wait on the heap.
            "for (;;) host.go(1)",
        ] {
            let before = heap::heap_range().1;
            let (says, hears) = mpsc::channel();
            let program = Program::new(format!("export default (_, host) => {{ {code} }}"));
            let program = program.host_function("go").limits(Limits {
                heap_bytes: HEAP,
                ..limits
            });
            let run = start_with(program, Opens(says, code), grace).unwrap();
            let (outcome, open) = hears.recv().unwrap();
            assert_eq!(
                outcome,
                [LIMIT, isotape_protocol::Limit::Memory as u8],
                "{code}"
            );
            // What fits into the limit, and one more table of twice that size: 192 MiB. At the end of the object and of the
            // `Map` most is open, 171 MiB, with what V8 keeps of the program before. If nothing stops them, it is 339 for the
            // `Map` and 945 for the array of numbers, and the other three are lost for their memory.
            let opened = open.saturating_sub(before);
            assert!(opened <= 3 * HEAP, "{} MiB: {code}", opened >> 20);
            // Until its isolate is gone.
            drop(run);
            assert!(hears.recv().is_err());
            let process = Process::new();
            let next = Program::new("export default 1").limits(limits.clone());
            process.start("next", next, grace, || {});
            process.says(Said::Ended("next", OK));
        }
    }

    /// V8 keeps the places where programs wait in a list under one lock, and needs that lock to stop any
    /// program. The list has room for 16. With one more it takes memory for all of them, and then for each,
    /// until the process ends. If this fails after an update of V8, look at `WAITER` in malloc.rs and at
    /// `is_in_atomics_wait`.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_program_that_waits_is_not_lost_with_the_lock_that_stops_the_others() {
        use std::sync::atomic::{AtomicBool, Ordering};

        if !is_alone(
            "run::tests::a_program_that_waits_is_not_lost_with_the_lock_that_stops_the_others",
        ) {
            return;
        }
        let process = Process::new();
        let start = |name, code: &str, wall_time| {
            let code = format!("export default (_, host) => {{ host.go(); {code} }}");
            let program = Program::new(code).host_function("go").limits(Limits {
                heap_bytes: 16 << 20,
                wall_time,
                cpu_time: HOURS,
                ..Limits::default()
            });
            process.start(name, program, Grace::USUAL, || {});
            process.says(Said::Called(name, 1));
        };
        // The one below is the 17th.
        for _ in 0..16 {
            let wait = "Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0)";
            start("waits", wait, HOURS);
        }
        start("beside", "while (true);", Duration::from_secs(2));

        let (hand_over, ours) = mpsc::channel();
        let hears = on_a_thread(move |running| {
            let share = running.share().unwrap();
            let mut isolate = RunIsolate::new(&Program::new(""), running.clone(), share);
            let handle = isolate.isolate.thread_safe_handle();
            v8::scope!(let scope, &mut isolate.isolate);
            let context = counts::context(scope);
            let scope = &mut v8::ContextScope::new(scope, context);
            // Only functions of V8's own, which take no memory but for the list. The first is called with no
            // JavaScript around it: then V8 has the least to go by when it is asked for its state.
            let waits_once = function(
                scope,
                "Atomics.wait.bind(null, new Int32Array(new SharedArrayBuffer(4)), 0, 0, 5)",
            );
            // `memory.atomic.wait32` for 5 ms. Its first call compiles it.
            let waits_in_wasm = function(
                scope,
                "const waits = new WebAssembly.Instance(new WebAssembly.Module(new Uint8Array([
                     0, 97, 115, 109, 1, 0, 0, 0, 1, 5, 1, 96, 0, 1, 127, 2, 7, 1, 0, 0, 2, 3, 1, 1, 3, 2, 1, 0,
                     7, 5, 1, 1, 119, 0, 0, 10, 17, 1, 15, 0, 65, 0, 65, 0, 66, 192, 150, 177, 2, 254, 1, 2, 0, 11,
                 ])), { '': { '': new WebAssembly.Memory({ initial: 1, maximum: 1, shared: true }) } }).exports.w;
                 waits();
                 waits",
            );
            let waits = function(
                scope,
                "const place = new Int32Array(new SharedArrayBuffer(4)), many = Array(1e6).fill(0);
                 many.every.bind(many, many.every.bind(many, Atomics.wait.bind(null, place, 0, 0, 0)))",
            );
            let undefined = v8::undefined(scope).into();
            running.control.attach(handle).unwrap();
            hand_over.send(running.clone()).unwrap();
            let memory = &running.control.memory;
            malloc::without_room(memory, || {
                assert!(waits_once.call(scope, undefined, &[]).is_some());
                assert!(waits_in_wasm.call(scope, undefined, &[]).is_some());
                assert!(
                    waits.call(scope, undefined, &[]).is_none(),
                    "it was stopped"
                );
                // The wait is over, and so is what it was let have.
                take(16);
            });
        });
        static IS_STOPPED: AtomicBool = AtomicBool::new(false);
        let is_lost = std::thread::spawn(move || {
            assert_eq!(hears.recv(), Ok("leaving"));
            if !IS_STOPPED.load(Ordering::Relaxed) {
                // Otherwise this test would wait for ever.
                eprintln!("The program was lost while it waited.");
                std::process::exit(1);
            }
        });
        process.says(Said::Ended("beside", LIMIT));
        IS_STOPPED.store(true, Ordering::Relaxed);
        ours.recv().unwrap().control.stop(Stop::Cancelled);
        is_lost.join().unwrap();
    }

    /// Before a small block past the bound is refused, V8 is asked for its state. It must stand that at any
    /// place, also where it was called with no JavaScript around it.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_program_is_lost_at_a_small_block_with_no_javascript_around_it() {
        if !is_alone("run::tests::a_program_is_lost_at_a_small_block_with_no_javascript_around_it")
        {
            return;
        }
        let hears = on_a_thread(|running| {
            let share = running.share().unwrap();
            let mut isolate = RunIsolate::new(&Program::new(""), running.clone(), share);
            v8::scope!(let scope, &mut isolate.isolate);
            let context = counts::context(scope);
            let scope = &mut v8::ContextScope::new(scope, context);
            // The first it asks for is a copy of the name, a few bytes.
            let takes_a_small_block = function(scope, "Intl.getCanonicalLocales.bind(null, 'en')");
            let undefined = v8::undefined(scope).into();
            malloc::without_room(&running.control.memory, || {
                takes_a_small_block.call(scope, undefined, &[])
            });
        });
        assert_eq!(hears.recv(), Ok("leaving"));
    }

    /// And not only at one of the small blocks that come with the page: V8 can hold a lock of the whole process there.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_program_is_lost_at_a_page_for_c_plus_plus_halves() {
        if !is_alone("run::tests::a_program_is_lost_at_a_page_for_c_plus_plus_halves") {
            return;
        }
        let hears = on_a_thread(|running| {
            let share = running.share().unwrap();
            let mut isolate = RunIsolate::new(&Program::new(""), running.clone(), share);
            v8::scope!(let scope, &mut isolate.isolate);
            let context = counts::context(scope);
            let scope = &mut v8::ContextScope::new(scope, context);
            // More than fit one page, and far too few to come to the bound with their small blocks.
            let makes_some = function(
                scope,
                "const some = Array(10_000).fill(0);
                 () => { for (let i = 0; i < some.length; i++) some[i] = new Temporal.PlainTime(); }",
            );
            let undefined = v8::undefined(scope).into();
            // V8 takes large blocks to compile it, and later to do so better.
            for _ in 0..10 {
                assert!(makes_some.call(scope, undefined, &[]).is_some());
            }
            malloc::without_room_for_large(&running.control.memory, || {
                makes_some.call(scope, undefined, &[])
            });
            // Otherwise this test would wait for ever.
            eprintln!("The program was not lost.");
            std::process::exit(1);
        });
        assert_eq!(hears.recv(), Ok("leaving"));
    }

    /// What `code` comes to.
    #[cfg(feature = "ptrcomp")]
    fn function<'s>(scope: &mut v8::PinScope<'s, '_>, code: &str) -> v8::Local<'s, v8::Function> {
        let code = v8::String::new(scope, code).unwrap();
        let name = v8::String::empty(scope).into();
        let origin =
            v8::ScriptOrigin::new(scope, name, 0, 0, false, 0, None, false, false, false, None);
        let script = counts::script(scope, code, &origin).unwrap();
        script.run(scope).unwrap().cast()
    }

    pub(crate) fn evaluate(scope: &mut v8::PinScope<'_, '_>, code: &str) {
        assert!(comes_to_its_end(scope, code));
    }

    fn comes_to_its_end(scope: &mut v8::PinScope<'_, '_>, code: &str) -> bool {
        let code = v8::String::new(scope, code).unwrap();
        let name = v8::String::empty(scope).into();
        let origin =
            v8::ScriptOrigin::new(scope, name, 0, 0, false, 0, None, false, false, false, None);
        let script = counts::script(scope, code, &origin).unwrap();
        script.run(scope).is_some()
    }

    /// V8 gives a program pages it has kept of others without a question to us, so its heap can be much larger than what we
    /// have counted since its last collection.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_large_heap_in_pages_of_others_is_not_asked_to_collect() {
        // So that V8 makes no full collection of its own accord, after which everything would be counted, and closes no page
        // that it keeps, however slow the machine is.
        let flags = "--initial-old-space-size=512 --memory-pool-timeout=100000 --expose-gc";
        if !is_alone_with(
            "run::tests::a_large_heap_in_pages_of_others_is_not_asked_to_collect",
            engine::abort,
            || v8::V8::set_flags_from_string(flags),
        ) {
            return;
        }
        let limits = Limits {
            heap_bytes: 1024 << 20,
            ..Limits::default()
        };
        // The MiB that were counted, those it has, and how often it has collected because it was asked.
        let grown = |maps: usize| {
            let (running, _hears) = running_within(&limits, 0);
            let program = Program::new("").limits(limits.clone());
            let share = running.share().unwrap();
            let mut isolate = RunIsolate::new(&program, running.clone(), share.clone());
            let isolate = &mut isolate.isolate;
            v8::scope!(let scope, isolate);
            let context = counts::context(scope);
            let scope = &mut v8::ContextScope::new(scope, context);
            isolate::begin(scope);
            isolate::starts(scope);
            // The small objects make V8 move the maps to the old ones. From then on their tables are made there too, and
            // that takes no collection. The buffer is worth one.
            let start = format!(
                "const buffer = new ArrayBuffer(1e8);
                const maps = Array.from({{ length: {maps} }}, () => new Map([[0, 0]]));
                let last; for (let i = 0; i < 5e6; i++) last = [i]"
            );
            evaluate(scope, &start);
            // The next lines make few new objects. They fit into the room for those now, however much of it was in use: with a
            // small collection in between, the pages up to then would be counted.
            scope.request_garbage_collection_for_testing(v8::GarbageCollectionType::Minor);
            evaluate(
                scope,
                "for (const map of maps) for (let i = 1; i < 4100; i++) map.set(i, i)",
            );
            let control = &running.control;
            control.attach(scope.thread_safe_handle()).unwrap();
            let (counted, has) = (share.counted() >> 20, share.held(scope).bytes >> 20);
            let before = counts::counts().collected_when_asked;
            assert!(control.ask_to_collect(Instant::now()));
            isolate::collect_if_asked(scope);
            // It is asked again though that may have been slow: here only its size counts.
            control.garbage.take_longest();
            // Nor for its machine code.
            ask_for_code(&running);
            isolate::collect_if_asked(scope);
            assert!(!control.memory.javascript.is_asked());
            let asked = counts::counts().collected_when_asked - before;
            (counted, has, asked)
        };
        // It leaves its pages to those after it.
        grown(1500);
        let (counted, has, asked) = grown(1000);
        assert!(counted < 100 && has > 150, "{counted} MiB counted of {has}");
        assert_eq!(asked, 0);
        assert_eq!(grown(300).2, 2);
    }

    /// How often a program collects in `body` because it was asked.
    #[cfg(feature = "ptrcomp")]
    fn collects_in(body: impl FnOnce(&mut v8::PinScope<'_, '_>, &Arc<Running>)) -> u32 {
        let (running, _hears) = running(0);
        let mut before = 0;
        in_an_isolate(&running, |scope| {
            before = counts::counts().collected_when_asked;
            body(scope, &running);
            before = counts::counts().collected_when_asked - before;
        });
        before
    }

    /// An isolate in which code can run, for a run that has begun.
    #[cfg(feature = "ptrcomp")]
    fn in_an_isolate(running: &Arc<Running>, body: impl FnOnce(&mut v8::PinScope<'_, '_>)) {
        in_an_isolate_of(&Program::new(""), running, body);
    }

    #[cfg(feature = "ptrcomp")]
    fn in_an_isolate_of(
        program: &Program,
        running: &Arc<Running>,
        body: impl FnOnce(&mut v8::PinScope<'_, '_>),
    ) {
        let share = running.share().unwrap();
        let mut isolate = RunIsolate::new(program, running.clone(), share);
        v8::scope!(let scope, &mut isolate.isolate);
        let context = counts::context(scope);
        let scope = &mut v8::ContextScope::new(scope, context);
        isolate::begin(scope);
        isolate::starts(scope);
        wasm::guard(scope, running.clone());
        running.control.attach(scope.thread_safe_handle()).unwrap();
        body(scope);
    }

    /// V8 can come to its limit while it loads the state, and there is no program yet that it could interrupt after that.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_program_begins_without_the_turn_and_with_its_limit() {
        if !is_alone("run::tests::a_program_begins_without_the_turn_and_with_its_limit") {
            return;
        }
        let (running, _hears) = running(1);
        let share = running.share().unwrap();
        let program = Program::new("");
        let mut isolate = RunIsolate::new(&program, running.clone(), share.clone());
        v8::scope!(let scope, &mut isolate.isolate);
        let context = counts::context(scope);
        let scope = &mut v8::ContextScope::new(scope, context);
        share.gets_room_to_stop(0, false);
        share.lift(64 << 20, 64 << 20);
        assert!(crate::to_stop::is_taken() && share.is_lifted());
        isolate::begin(scope);
        assert!(!crate::to_stop::is_taken() && !share.is_lifted());
    }

    #[cfg(feature = "ptrcomp")]
    thread_local! {
        static OF_THIS_THREAD: RefCell<Option<Arc<Running>>> = const { RefCell::new(None) };
    }

    /// As [`in_an_isolate`], with WebAssembly and what the tests about it use. `stop()`: all together have too much, and this
    /// program has to go. `mark()`: it has to go, and there is room. `hasRoom()`: whether it could still have a large block then.
    /// `V8sModule`: the constructor without ours in front of it.
    #[cfg(feature = "ptrcomp")]
    pub(crate) fn with_webassembly(body: impl FnOnce(&mut v8::PinScope<'_, '_>, &Account)) {
        let (running, _hears) = running(1);
        with_webassembly_in(&running, body);
    }

    #[cfg(feature = "ptrcomp")]
    pub(crate) fn with_webassembly_in(
        running: &Arc<Running>,
        body: impl FnOnce(&mut v8::PinScope<'_, '_>, &Account),
    ) {
        fn mark(
            _: &mut v8::PinScope<'_, '_>,
            _: v8::FunctionCallbackArguments,
            _: v8::ReturnValue,
        ) {
            OF_THIS_THREAD.with_borrow(|running| running.as_ref().unwrap().control.memory.mark());
        }
        fn stop(
            _: &mut v8::PinScope<'_, '_>,
            _: v8::FunctionCallbackArguments,
            _: v8::ReturnValue,
        ) {
            OF_THIS_THREAD.with_borrow(|running| {
                running.as_ref().unwrap().control.memory.stop_for_all();
                malloc::pretend_left(malloc::MOST_WORKING_MEMORY[1]);
            });
        }
        fn has_room(
            _: &mut v8::PinScope<'_, '_>,
            _: v8::FunctionCallbackArguments,
            mut result: v8::ReturnValue,
        ) {
            OF_THIS_THREAD.with_borrow(|running| {
                let memory = &running.as_ref().unwrap().control.memory;
                result.set_bool(memory.has_room(1 << 20));
            });
        }
        OF_THIS_THREAD.set(Some(running.clone()));
        in_an_isolate(running, |scope| {
            evaluate(scope, "const V8sModule = WebAssembly.Module; 0");
            open(scope).unwrap();
            let global = scope.get_current_context().global(scope);
            let functions = [
                ("mark", v8::Function::new(scope, mark).unwrap()),
                ("stop", v8::Function::new(scope, stop).unwrap()),
                ("hasRoom", v8::Function::new(scope, has_room).unwrap()),
            ];
            for (name, function) in functions {
                let name = v8::String::new(scope, name).unwrap();
                global.set(scope, name.into(), function.into()).unwrap();
            }
            evaluate(scope, MODULES);
            body(scope, &running.control.memory);
        });
        // Whoever listens hears that the run is gone only when nobody has it any more.
        OF_THIS_THREAD.set(None);
    }

    /// `withImports(types, count, parameters)`: the bytes of a module that imports `count` functions of so many different
    /// types, the last of its parameters references to functions. The first has the name 0, and all others none.
    #[cfg(feature = "ptrcomp")]
    const MODULES: &str = "
        const number = n => {
            const bytes = [];
            do { const low = n % 128; n = Math.floor(n / 128); bytes.push(n ? low | 128 : low); } while (n);
            return bytes;
        };
        const withImports = (types, count, parameters) => {
            const all = number(types), imports = number(count);
            for (let i = 0; i < types; i++) {
                all.push(0x60, ...number(parameters));
                for (let k = 0; k < parameters; k++) all.push(k < 8 ? 0x7f - (i >> 2 * k & 3) : 0x70);
                all.push(0);
            }
            for (let i = 0; i < count; i++) imports.push(0, ...i ? [0] : [1, 0x30], 0, ...number(i % types));
            return Uint8Array.from([0, 97, 115, 109, 1, 0, 0, 0, 1, ...number(all.length), ...all,
                2, ...number(imports.length), ...imports]);
        };
        const isRefused = make => {
            try { make(); } catch (error) { return error instanceof RangeError; }
            return false;
        };
        const check = (what, is) => { if (!is) throw new Error(what); };
        0";

    /// V8 cannot stop such a call, and may hold a lock of the whole process in it.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_program_that_has_to_stop_begins_no_more_webassembly() {
        if !is_alone("run::tests::a_program_that_has_to_stop_begins_no_more_webassembly") {
            return;
        }
        with_webassembly(|scope, _| {
            evaluate(
                scope,
                "const bytes = withImports(1, 1, 8), module = new WebAssembly.Module(bytes);
                 const all = [
                     () => new WebAssembly.Module(bytes),
                     () => new WebAssembly.Instance(module, { '': [() => {}] }),
                     () => new WebAssembly.Tag({ parameters: [] }),
                 ];
                 all.forEach(make => make()); 0",
            );
            evaluate(
                scope,
                "// V8 asks for what a tag is before it adds the type.
                 const parameters = ['i32', { toString() { mark(); return 'i32'; } }];
                 check('a tag', isRefused(() => new WebAssembly.Tag({ parameters })));
                 all.forEach((make, i) => check(i, isRefused(make)));
                 // What the program does for its options comes before V8 begins, so that it cannot begin another meanwhile.
                 let isAsked = false;
                 const options = { get builtins() { isAsked = true; } };
                 check('with options', isRefused(() => new WebAssembly.Module(bytes, options)));
                 check('asked first', isAsked); 0",
            );
        });
    }

    /// While V8 makes a module, that is what the module needs and 64 MiB more, and no more than the program can have elsewhere. For an instance
    /// nobody can say it, so it is as much more as the most expensive one we know needs.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_call_into_webassembly_gets_no_more_than_it_needs() {
        if !is_alone("run::tests::a_call_into_webassembly_gets_no_more_than_it_needs") {
            return;
        }
        /// With `new`, as those of V8: of other calls V8 does not say what is called.
        fn begins(
            _: &mut v8::PinScope<'_, '_>,
            _: v8::FunctionCallbackArguments,
            _: v8::ReturnValue,
        ) {
            OF_THIS_THREAD.with_borrow(|running| {
                let memory = &running.as_ref().unwrap().control.memory;
                let has_room = |mib: usize| memory.has_room(mib << 20);
                if !memory.is_over() {
                    // V8 makes something for the first call that the program could not have later.
                    return;
                }
                assert!(!has_room(1));
                memory.lets_begin_a_module(100 << 20);
                assert!(has_room(164) && !has_room(165));
                memory.lets_begin_a_module(700 << 20);
                assert!(has_room(560) && !has_room(577));
                memory.lets_begin_an_instance();
                // It has little itself.
                assert!(has_room(880) && !has_room(897));
            });
        }
        with_webassembly(|scope, _| {
            let begins = v8::Function::new(scope, begins).unwrap();
            let global = scope.get_current_context().global(scope);
            let name = v8::String::new(scope, "begins").unwrap();
            global.set(scope, name.into(), begins.into()).unwrap();
            evaluate(
                scope,
                "new begins(); check('at first', hasRoom()); stop(); new begins(); check('after', !hasRoom()); 0",
            );
        });
    }

    /// The bytes of a module that imports `count` functions of as many different types. Each takes `parameters` and gives `results`, which
    /// are so many values and their bytes, and what makes it different are eight numbers in front of one of them.
    #[cfg(feature = "ptrcomp")]
    fn with_types(count: usize, parameters: (usize, &[u8]), results: (usize, &[u8])) -> Vec<u8> {
        fn number(into: &mut Vec<u8>, mut n: usize) {
            while n > 127 {
                into.push(n as u8 | 128);
                n >>= 7;
            }
            into.push(n as u8);
        }
        let (mut types, mut imports) = (Vec::new(), Vec::new());
        number(&mut types, count);
        number(&mut imports, count);
        for i in 0..count {
            types.push(0x60);
            for ((values, bytes), is_different) in
                [(parameters, parameters.0 > 0), (results, parameters.0 == 0)]
            {
                let different = if is_different { 8 } else { 0 };
                number(&mut types, different + values);
                types.extend((0..different).map(|k| 0x7f - (i >> (2 * k) & 3) as u8));
                types.extend(bytes);
            }
            imports.extend([0, 0, 0]);
            number(&mut imports, i);
        }
        let mut module = b"\0asm\x01\0\0\0".to_vec();
        for (section, bytes) in [(1, types), (2, imports)] {
            module.push(section);
            number(&mut module, bytes.len());
            module.extend(bytes);
        }
        module
    }

    /// V8 asks the program for the imports in the middle of an instance. In its own code, and in all else that it calls from there, the
    /// program has no more room than elsewhere.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn only_v8_gets_the_room_for_an_instance() {
        if !is_alone("run::tests::only_v8_gets_the_room_for_an_instance") {
            return;
        }
        /// Whether a program that holds so many MiB can have a small block here.
        fn room_at(
            scope: &mut v8::PinScope<'_, '_>,
            arguments: v8::FunctionCallbackArguments,
            mut result: v8::ReturnValue,
        ) {
            let mib = arguments.get(0).uint32_value(scope).unwrap() as usize;
            OF_THIS_THREAD.with_borrow(|running| {
                let memory = &running.as_ref().unwrap().control.memory;
                let has_room = malloc::holding(memory, mib << 20, || memory.has_room(1));
                // What `new` gives back is an object, so the answer is in the argument too.
                if let Ok(answers) = arguments.get(1).try_cast::<v8::Array>() {
                    let answer = v8::Boolean::new(scope, has_room).into();
                    answers.set_index(scope, 0, answer);
                }
                result.set_bool(has_room);
            });
        }
        with_webassembly(|scope, memory| {
            let room_at = v8::Function::new(scope, room_at).unwrap();
            let global = scope.get_current_context().global(scope);
            let name = v8::String::new(scope, "roomAt").unwrap();
            global.set(scope, name.into(), room_at.into()).unwrap();
            evaluate(
                scope,
                "const module = new WebAssembly.Module(withImports(1, 1, 8));
                 const none = () => {}, answers = [];
                 let isAsked = false;
                 const ask = where => {
                     isAsked = true;
                     check(where, roomAt(500) && !roomAt(577));
                     for (const [mib, is] of [[500, true], [577, false]]) {
                         new roomAt(mib, answers);
                         check(where + ', another function', answers[0] === is);
                         [mib].forEach(mib => check(where + ', from V8', roomAt(mib) === is));
                     }
                 };
                 ask('before');
                 new WebAssembly.Instance(module, { '': { get 0() { ask('for an import'); return none; } } });
                 check('it was asked', isAsked);
                 new WebAssembly.Instance(module, { '': { get 0() {
                     new WebAssembly.Instance(module, { '': { 0: none } });
                     ask('after one inside');
                     return none;
                 } } });
                 ask('after'); 0",
            );
            assert!(!memory.is_over());
        });
    }

    /// Such a call can go on to its own bound, whatever all have together. If this fails after an update of V8, a program can be lost in such
    /// a call after all.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn the_most_expensive_instance_we_know_fits() {
        /// What the gate gives a module, and what it counts at least for one import: 64, and 80 for each of its bytes, which are 4 or
        /// more. See `wasm_size`.
        const GATE_AND_IMPORT: (usize, usize) = (256 << 20, 64 + 4 * 80);
        /// How many values a function has, and how many different types are measured at once. Of small ones it takes more to see what one
        /// needs. All together have to fit into what one program can define.
        const LENGTHS: [(usize, usize); 4] = [(1, 40), (10, 40), (100, 8), (992, 1)];
        /// i32, i64, f32, f64, v128, and references: to functions, to anything of JavaScript, to anything of WebAssembly, to small numbers, and
        /// to the first type of the module.
        const KINDS: [&[u8]; 14] = [
            &[0x7f],
            &[0x7e],
            &[0x7d],
            &[0x7c],
            &[0x7b],
            &[0x70],
            &[0x6f],
            &[0x6e],
            &[0x6c],
            &[0x63, 0],
            &[0x6d],
            &[0x6b],
            &[0x64, 0x70],
            &[0x64, 0x6d],
        ];
        /// The last four are to what can be compared, to structures, and two that are never null. With more of them V8 takes so much for a moment, while
        /// it compiles one, that the program would have to stop.
        const MOST_OF_THE_LAST: usize = 400;
        /// What can come on top: a table of the whole process that has to grow just then, and V8's copy of the imports.
        const ON_TOP: usize = malloc::ROOM_FOR_NOTES + (6 << 20);
        /// With these in it V8 makes only something small, whatever else is there.
        const VECTOR: &[u8] = &[0x7b];
        if !is_alone("run::tests::the_most_expensive_instance_we_know_fits") {
            return;
        }
        with_webassembly(|scope, _| {
            evaluate(
                scope,
                "class None {}
                 const small = new WebAssembly.Module(withImports(1500, 1500, 8));
                 const names = Array.from({ length: 30 }, (_, i) => 'a' + i);
                 const all = names.map((_, i) => new Function(...names.slice(i), ''));
                 let count = 0;
                 const next = () => all[Math.floor(count++ / 1500)];
                 for (let i = 0; i < 45000; i++) next();
                 count = 0;
                 const one = { '': { get 0() { return next(); }, get ''() { return next(); } } };
                 let large = new WebAssembly.Module(withImports(1, 1, 9));
                 const make = () => new WebAssembly.Instance(large, { '': { 0: None, '': None } });
                 make(); 0",
            );
            let takes = |scope: &mut v8::PinScope<'_, '_>, code: &str| {
                // Else what is left of the shape before can go while this one is measured, and hides what it takes.
                scope.low_memory_notification();
                let before = malloc::held_by_all();
                evaluate(scope, code);
                malloc::held_by_all().saturating_sub(before)
            };
            let (gate, import) = GATE_AND_IMPORT;
            // V8 keeps an entry for each type and number of parameters that an import really has.
            let entry = takes(
                scope,
                "for (const _ of names) new WebAssembly.Instance(small, one); 0",
            ) / 45_000;
            // For a function that is not a usual one it also compiles a piece of machine code for each type.
            let mut most = (0, String::new());
            for (length, types) in LENGTHS {
                let less = length.min(MOST_OF_THE_LAST);
                let of_all = |first: usize| {
                    let of_all = KINDS.into_iter().filter(|kind| *kind != VECTOR).cycle();
                    let values = of_all.skip(first).take(less).collect::<Vec<_>>();
                    (less, values.concat())
                };
                let (none, compared) = ((0, Vec::new()), (less, [0x6d].repeat(less)));
                let mut shapes = vec![
                    (of_all(0), none.clone()),
                    (none.clone(), of_all(0)),
                    (of_all(0), of_all(1)),
                    ((length, [0x70].repeat(length)), compared.clone()),
                    ((length, [0x7d].repeat(length)), compared),
                ];
                for (i, kind) in KINDS.into_iter().enumerate() {
                    let length = if i < KINDS.len() - 4 { length } else { less };
                    shapes.push(((length, kind.repeat(length)), none.clone()));
                    shapes.push((none.clone(), (length, kind.repeat(length))));
                }
                for (parameters, results) in shapes {
                    let module = with_types(
                        types,
                        (parameters.0, &parameters.1),
                        (results.0, &results.1),
                    );
                    let size = wasm_size::of(&module, &mut DefaultHasher::new());
                    let bytes = v8::ArrayBuffer::new_backing_store_from_vec(module).make_shared();
                    let bytes = v8::ArrayBuffer::with_backing_store(scope, &bytes);
                    let global = scope.get_current_context().global(scope);
                    let name = v8::String::new(scope, "bytes").unwrap();
                    global.set(scope, name.into(), bytes.into()).unwrap();
                    evaluate(scope, "large = new WebAssembly.Module(bytes); 0");
                    let all_types = takes(scope, "make(); 0");
                    // As many types as the program may have, and as many imports of one instance as the gate lets it have beside them.
                    let times = wasm::MAX_TYPES / (size.types / types);
                    let of_types = all_types / types * times;
                    let imports = gate.saturating_sub(size.kept / types * times) / import;
                    let imports = imports.min(MAX_IMPORTS_AT_ONCE);
                    let of_a_program = of_types + imports * entry;
                    if of_a_program > most.0 {
                        most = (of_a_program, format!("{parameters:x?} -> {results:x?}"));
                    }
                }
            }
            let (most, shape) = most;
            // Else V8 does something else here, and this says nothing.
            assert!(entry > 50 && most > 40 << 20, "{entry}, {most}");
            assert!(
                most + ON_TOP < malloc::MOST_OF_AN_INSTANCE,
                "{} MiB, {entry} for an import, {shape}",
                most >> 20
            );
        });
    }

    /// To see whether a module fits, garbage is collected first. The program can be told to stop meanwhile.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_module_does_not_begin_after_a_collection_in_which_the_program_was_told_to_stop() {
        if !is_alone(
            "run::tests::a_module_does_not_begin_after_a_collection_in_which_the_program_was_told_to_stop",
        ) {
            return;
        }
        const HELD: usize = 252 << 20;
        unsafe extern "C" fn stops(
            _: v8::UnsafeRawIsolatePtr,
            _: v8::GCType,
            _: v8::GCCallbackFlags,
            _: *mut std::ffi::c_void,
        ) {
            OF_THIS_THREAD.with_borrow(|running| {
                let memory = &running.as_ref().unwrap().control.memory;
                // Only once: V8 collects more than once here.
                if !memory.is_over() {
                    malloc::let_go(memory, HELD);
                    memory.mark();
                }
            });
        }
        with_webassembly(|scope, memory| {
            evaluate(scope, "const large = withImports(9000, 9000, 8); 0");
            malloc::hold(memory, HELD);
            assert!(!memory.is_over());
            let all = v8::GCType::kGCTypeMarkSweepCompact;
            scope.add_gc_epilogue_callback(stops, std::ptr::null_mut(), all);
            evaluate(
                scope,
                "let why; try { new WebAssembly.Module(large) } catch (error) { why = String(error) }
                 check(why, /has to stop/.test(why)); 0",
            );
        });
    }

    /// V8 can hold a lock of the whole process while it opens room for machine code, also outside of the constructors.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn nobody_is_lost_while_v8_opens_room_for_code() {
        if !is_alone("run::tests::nobody_is_lost_while_v8_opens_room_for_code") {
            return;
        }
        with_webassembly(|_, memory| {
            let before = malloc::held_by_all();
            memory.stop_for_all();
            malloc::pretend_left(malloc::MOST_WORKING_MEMORY[1]);
            assert!(!memory.has_room(1 << 20));
            malloc::code_taken(1 << 20);
            // It counts all the same.
            assert!(malloc::held_by_all() >= before + (1 << 20));
        });
    }

    /// Inside of it V8 may hold a lock that all programs need, so there it is not lost for what all have together.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_call_into_webassembly_that_has_begun_comes_to_its_end() {
        if !is_alone("run::tests::a_call_into_webassembly_that_has_begun_comes_to_its_end") {
            return;
        }
        for code in [
            // V8 asks the program for each import.
            "new WebAssembly.Instance(module, { '': { get 0() { stopOnce(); return none; }, '': none } })",
            // For that it can make others, whole or not.
            "new WebAssembly.Instance(module, { '': { get 0() {
                 if (isStopped) return none;
                 new WebAssembly.Module(withImports(1, 1, 8));
                 new WebAssembly.Instance(module, { '': { 0: none, '': none } });
                 try { WebAssembly.Instance(module, {}); } catch {}
                 stopOnce();
                 return none;
             }, '': none } })",
            // Ours asks for the options of a module before V8 begins, so there nobody could stop it just in the middle.
            "new V8sModule(large, { get builtins() { stopOnce(); } })",
        ] {
            std::thread::spawn(move || {
                with_webassembly(|scope, memory| {
                    // One script: to compile the next one the program needs large blocks too, which it cannot have then.
                    let code = format!(
                        "const module = new WebAssembly.Module(withImports(800, 800, 8));
                         const large = withImports(9000, 1, 7);
                         const none = () => {{}};
                         let isStopped = false, hadRoom = false;
                         const stopOnce = () => {{
                             if (isStopped) return;
                             isStopped = true;
                             stop();
                             hadRoom = hasRoom();
                         }};
                         check('at first', hasRoom());
                         // Two that fail first: nothing of them may stay.
                         try {{ WebAssembly.Module(large); }} catch {{}}
                         try {{
                             new WebAssembly.Instance(module, {{ '': {{ get 0() {{ throw 0; }} }} }});
                         }} catch {{}}
                         {code};
                         const hasRoomAfter = hasRoom();
                         check('it was stopped', isStopped);
                         check('in a function of its own', !hadRoom);
                         check('after', !hasRoomAfter);
                         0"
                    );
                    evaluate(scope, &code);
                    assert!(memory.is_over());
                });
            })
            .join()
            .unwrap();
        }
    }

    /// One that began inside of another can leave the program with more than it may have elsewhere. The one around it goes on with that only if the
    /// program need not stop, on each way that leads back into it.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn no_instance_goes_on_with_what_one_inside_has_left() {
        if !is_alone("run::tests::no_instance_goes_on_with_what_one_inside_has_left") {
            return;
        }
        for (way, code) in [
            // Where V8 comes to code of the program.
            (
                "a function",
                "outer({ '': { get 0() { inner(); return none; }, '': none } })",
            ),
            (
                "a namespace",
                "outer({ get ''() { inner(); return { 0: none, '': none }; } })",
            ),
            (
                "a Proxy",
                "outer({ '': new Proxy({}, { get() { inner(); return none; } }) })",
            ),
            (
                "a Proxy around all",
                "outer(new Proxy({}, { get() { inner(); return all; } }))",
            ),
            (
                "the start",
                "new WebAssembly.Instance(starts, { '': { 0: inner } })",
            ),
            (
                "a prototype",
                "Reflect.construct(WebAssembly.Instance, [two, { '': all }], withPrototype(inner))",
            ),
            // What it can call there.
            (
                "one that throws",
                "from(() => { throws(() => inner((() => { throw 0; }))); })",
            ),
            (
                "one that is refused",
                "from(() => { stop(); throws(inner); })",
            ),
            (
                "one refused later",
                "from(() => throws(() => Reflect.construct(WebAssembly.Instance, [one, { '': all }], withPrototype(stop))))",
            ),
            (
                "a class",
                "from(() => new (class extends WebAssembly.Instance {})(one, stops()))",
            ),
            (
                "the function",
                "from(() => { WebAssembly.instantiate(one, stops()); })",
            ),
            (
                "a module",
                "from(() => throws(() => Reflect.construct(WebAssembly.Module, [bytes], withPrototype(stop))))",
            ),
            (
                "one more inside",
                "from(() => outer({ '': { get 0() { inner(); return none; }, '': none } }))",
            ),
        ] {
            std::thread::spawn(move || {
                with_webassembly(|scope, memory| {
                    // One script: see `a_call_into_webassembly_that_has_begun_comes_to_its_end`. For the same reason there are brackets around
                    // functions: V8 compiles those at once.
                    let code = format!(
                        "const none = (() => {{}}), all = {{ 0: none, '': none }};
                         const bytes = withImports(1, 1, 8);
                         const one = new WebAssembly.Module(bytes);
                         const two = new WebAssembly.Module(withImports(2, 2, 8));
                         const starts = new WebAssembly.Module(Uint8Array.from([...withImports(1, 1, 0), 8, 1, 0]));
                         const stops = ((then = none) => ({{ '': {{ get 0() {{ stop(); then(); return none; }} }} }}));
                         const inner = (then => {{ new WebAssembly.Instance(one, stops(then)); }});
                         const outer = imports => new WebAssembly.Instance(two, imports);
                         const from = make => outer({{ '': {{ get 0() {{ make(); return none; }}, '': none }} }});
                         const withPrototype = get =>
                             Object.defineProperty(function () {{}}.bind(), 'prototype', {{ get() {{ get(); return {{}}; }} }});
                         const throws = (make => {{ try {{ make(); }} catch {{ return; }} throw new Error('no error'); }});
                         new WebAssembly.Instance(starts, {{ '': all }});
                         outer({{ '': all }});
                         {code}; 0"
                    );
                    assert!(!comes_to_its_end(scope, &code), "{way}");
                    assert!(memory.is_over(), "{way}");
                    assert!(wasm::tests::STAYS.get() >= 3, "{way}");
                });
            })
            .join()
            .unwrap();
        }
        // There is no other: V8 takes no value that it would have to ask for a number.
        with_webassembly(|scope, _| {
            evaluate(
                scope,
                "let isAsked = false;
                 const value = { valueOf() { isAsked = true; return 1; }, [Symbol.toPrimitive]() { isAsked = true; return 1; } };
                 for (const kind of [0x7f, 0x7e, 0x7d, 0x7c]) {
                     const module = new WebAssembly.Module(
                         Uint8Array.from([0, 97, 115, 109, 1, 0, 0, 0, 2, 6, 1, 0, 0, 3, kind, 0]));
                     let error;
                     try { new WebAssembly.Instance(module, { '': { '': value } }); } catch (e) { error = e; }
                     check(kind, error instanceof WebAssembly.LinkError && !isAsked);
                 } 0",
            );
        });
    }

    /// Nor does V8 stop a collection, and it holds such a lock there too. It can begin in the middle of an instance, so it has as much room, but
    /// only in a program that has made one.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_collection_that_has_begun_comes_to_its_end() {
        if !is_alone("run::tests::a_collection_that_has_begun_comes_to_its_end") {
            return;
        }
        unsafe extern "C" fn stops(
            _: v8::UnsafeRawIsolatePtr,
            _: v8::GCType,
            _: v8::GCCallbackFlags,
            _: *mut std::ffi::c_void,
        ) {
            OF_THIS_THREAD.with_borrow(|running| {
                let memory = &running.as_ref().unwrap().control.memory;
                memory.stop_for_all();
                malloc::pretend_left(malloc::MOST_WORKING_MEMORY[1]);
                assert!(!memory.has_room(1 << 20));
            });
        }
        with_webassembly(|scope, memory| {
            // V8 needs large blocks to keep the pages of so much garbage.
            evaluate(
                scope,
                "let all = Array.from({ length: 1e6 }, () => Array(20).fill(0)); all = null; 0",
            );
            let all = v8::GCType::kGCTypeMarkSweepCompact;
            scope.add_gc_prologue_callback(stops, std::ptr::null_mut(), all);
            scope.low_memory_notification();
            assert!(memory.is_over() && !memory.has_room(1 << 20));
        });
    }

    /// Only there it can begin with more than a program has elsewhere.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_collection_has_the_room_of_an_instance_only_if_there_was_one() {
        if !is_alone("run::tests::a_collection_has_the_room_of_an_instance_only_if_there_was_one") {
            return;
        }
        const MORE_THAN_ELSEWHERE: usize = 600 << 20;
        unsafe extern "C" fn grows(
            _: v8::UnsafeRawIsolatePtr,
            _: v8::GCType,
            _: v8::GCCallbackFlags,
            _: *mut std::ffi::c_void,
        ) {
            OF_THIS_THREAD.with_borrow(|running| {
                malloc::hold(
                    &running.as_ref().unwrap().control.memory,
                    MORE_THAN_ELSEWHERE,
                );
            });
        }
        unsafe extern "C" fn shrinks(
            _: v8::UnsafeRawIsolatePtr,
            _: v8::GCType,
            _: v8::GCCallbackFlags,
            _: *mut std::ffi::c_void,
        ) {
            OF_THIS_THREAD.with_borrow(|running| {
                malloc::let_go(
                    &running.as_ref().unwrap().control.memory,
                    MORE_THAN_ELSEWHERE,
                );
            });
        }
        let is_lost = |makes_one: bool| {
            let hears = on_a_thread(move |running| {
                with_webassembly_in(running, |scope, _| {
                    // V8 needs large blocks to keep the pages of so much garbage.
                    evaluate(
                        scope,
                        "const module = new WebAssembly.Module(withImports(1, 1, 8));
                         let all = Array.from({ length: 1e6 }, () => Array(20).fill(0)); all = null; 0",
                    );
                    if makes_one {
                        evaluate(
                            scope,
                            "new WebAssembly.Instance(module, { '': { 0() {} } }); 0",
                        );
                    }
                    let all = v8::GCType::kGCTypeMarkSweepCompact;
                    scope.add_gc_prologue_callback(grows, std::ptr::null_mut(), all);
                    scope.add_gc_epilogue_callback(shrinks, std::ptr::null_mut(), all);
                    scope.low_memory_notification();
                });
            });
            (hears.recv() == Ok("leaving"), hears)
        };
        // Of a lost one more is said later, so somebody has to listen until then.
        let (with_one, _hears) = is_lost(true);
        let (without, _hears) = is_lost(false);
        assert!(!with_one && without);
    }

    /// With 3550 it takes V8 more than 20 MiB in one piece. V8 drops the code of an expression that is not used, and equal ones have
    /// one code together.
    #[cfg(feature = "ptrcomp")]
    const MAKE: &str = "const all = [];
            const make = n => {
                const it = new RegExp('\\\\p{L}'.repeat(n) + all.length, 'u');
                const text = '\\u{44f}'.repeat(n + 9) + all.length;
                all.push(() => it.test(text));
                for (let k = 0; k < 2; k++) it.test(text);
                all.forEach(use => use());
            }; 0";

    /// One piece of machine code of 30 KiB or so for each of `n`.
    #[cfg(feature = "ptrcomp")]
    const LARGE: &str = "const large = n => {
                const it = new RegExp('(?:\\\\p{L}1|\\\\p{Lo}2|\\\\p{ID_Continue}3|\\\\p{Alphabetic}4)'.repeat(n), 'u');
                const text = '\\u{44f}'.repeat(n * 3);
                for (let k = 0; k < 3; k++) it.test(text);
                all.push(() => it.test(text));
            }; 0";

    #[cfg(feature = "ptrcomp")]
    const OTHERS: usize = 5;

    /// A program that has machine code, until it is told to go.
    #[cfg(feature = "ptrcomp")]
    struct Other {
        running: Arc<Running>,
        may_go: mpsc::Sender<()>,
        thread: std::thread::JoinHandle<()>,
    }

    #[cfg(feature = "ptrcomp")]
    impl Other {
        /// Returns when it has done `fill`.
        fn holds(heap_bytes: usize, fill: fn(&mut v8::PinScope<'_, '_>)) -> Self {
            let (fills, has_filled) = mpsc::channel();
            let (may_go, goes) = mpsc::channel();
            let limits = Limits {
                heap_bytes,
                ..Limits::default()
            };
            let (running, hears) = running_within(&limits, 1);
            let its = running.clone();
            let thread = std::thread::spawn(move || {
                let _hears = hears;
                in_an_isolate(&its, |scope| {
                    evaluate(scope, MAKE);
                    fill(scope);
                    fills.send(()).unwrap();
                    goes.recv().unwrap();
                });
            });
            has_filled.recv().unwrap();
            Self {
                running,
                may_go,
                thread,
            }
        }

        /// Returns when its isolate is gone. A program waits half a second at most for room, so a test that only lets the others go
        /// at that moment would depend on how busy the machine is.
        fn goes(self) {
            self.may_go.send(()).unwrap();
            self.thread.join().unwrap();
        }
    }

    /// Programs that leave no more than 36 MiB of the range for machine code. The first has by far the most.
    #[cfg(feature = "ptrcomp")]
    fn fill_the_range() -> Vec<Other> {
        // One after the other, so that none of these finds too little room itself.
        let fill = |scope: &mut v8::PinScope<'_, '_>| {
            for _ in 0..8 {
                let left = code::reserved_bytes() - code::open();
                if left > 64 << 20 {
                    evaluate(scope, "make(3550)");
                } else if left > 36 << 20 {
                    evaluate(scope, "make(400)");
                }
            }
        };
        (0..OTHERS).map(|_| Other::holds(256 << 20, fill)).collect()
    }

    /// The same, and one more that has taken all but a step or two and waits itself. The others go before it.
    #[cfg(feature = "ptrcomp")]
    fn fill_the_range_to_the_end() -> Other {
        let others = fill_the_range();
        let (fills, has_filled) = mpsc::channel();
        let (may_go, goes) = mpsc::channel();
        let (running, hears) = running(1);
        let its = running.clone();
        let thread = std::thread::spawn(move || {
            let _hears = hears;
            in_an_isolate(&its, |scope| {
                evaluate(scope, MAKE);
                ONCE_IT_WAITS.set(Some(Box::new(move || {
                    fills.send(()).unwrap();
                    goes.recv().unwrap();
                    others.into_iter().for_each(Other::goes);
                })));
                while WAITS.get() == 0 {
                    evaluate(scope, "make(20)");
                }
            });
        });
        has_filled.recv().unwrap();
        Other {
            running,
            may_go,
            thread,
        }
    }

    /// V8 collects garbage a last time for a buffer too. That needs no room here, and who has filled the range is no reason to wait.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn nobody_waits_for_room_for_machine_code_that_needs_a_buffer() {
        if !is_alone("run::tests::nobody_waits_for_room_for_machine_code_that_needs_a_buffer") {
            return;
        }
        let (other, _hears) = running(1);
        collects_in(|scope, _| {
            other.control.memory.javascript.fill_for_tests();
            assert!(code::open() > code::reserved_bytes() / 8 * 7);
            for before in ["0", A_MODULE] {
                evaluate(scope, before);
                evaluate(
                    scope,
                    "{ let is_refused = false; try { new ArrayBuffer(2 ** 32) } catch { is_refused = true }
                    if (!is_refused) throw 0 }",
                );
            }
            assert_eq!(WAITS.get(), 0);
        });
    }

    /// V8 collects all garbage of a program now and then. Only two collections with nothing of the program between them can be for a
    /// piece of machine code.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn nobody_waits_for_room_for_machine_code_that_makes_garbage() {
        if !is_alone("run::tests::nobody_waits_for_room_for_machine_code_that_makes_garbage") {
            return;
        }
        thread_local!(static ALL: std::cell::Cell<u32> = const { std::cell::Cell::new(0) });
        unsafe extern "C" fn collected(
            isolate: v8::UnsafeRawIsolatePtr,
            _: v8::GCType,
            flags: v8::GCCallbackFlags,
            _: *mut std::ffi::c_void,
        ) {
            assert_eq!(flags, v8::GCCallbackFlags::kNoGCCallbackFlags);
            // SAFETY: V8 passes the isolate that calls, on its own thread.
            let isolate = unsafe { v8::Isolate::from_raw_isolate_ptr(isolate) };
            let share = &isolate::watched(&isolate).share;
            // V8 has its limit back at once: a call of its own code may go on for long.
            assert!(!share.is_lifted());
            // Also while there is room: others can take that before the second one.
            assert!(share.has_just_collected());
            ALL.set(ALL.get() + 1);
        }
        let (other, _hears) = running(1);
        collects_in(|scope, _| {
            let all = v8::GCType::kGCTypeMarkSweepCompact;
            scope.add_gc_epilogue_callback(collected, std::ptr::null_mut(), all);
            // V8 has machine code among the old objects from the beginning. So it seldom collects the new ones in between, which would
            // say the same.
            evaluate(scope, A_MODULE);
            let share = isolate::watched(scope).share.clone();
            for i in 0..200 {
                if ALL.get() > 0 {
                    other.control.memory.javascript.fill_for_tests();
                }
                if ALL.get() < 5 {
                    share.lift(112 << 20, 112 << 20);
                    evaluate(
                        scope,
                        &format!(
                            "new RegExp('\\\\p{{L}}'.repeat(400) + {i}, 'u').test('\\u{{44f}}'.repeat(400)); 0"
                        ),
                    );
                }
            }
            assert!(ALL.get() >= 5);
            // The program does a step and opens nothing, so the next collection is not the second in a row.
            isolate::tests::collects_of_its_own_accord(scope);
            assert!(share.has_just_collected());
            evaluate(scope, "for (let i = 0; i < 1000; i++); 0");
            assert!(!share.has_just_collected());
            assert!(share.has_new_objects());
            // One that was asked to collect does so in this way.
            scope.remove_gc_epilogue_callback(collected, std::ptr::null_mut());
            for _ in 0..2 {
                scope.low_memory_notification();
            }
            assert_eq!(WAITS.get(), 0);
        });
    }

    /// Without that no program waits in V8's first collections.
    #[cfg(feature = "ptrcomp")]
    const A_MODULE: &str =
        "new WebAssembly.Module(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0])); 0";

    /// One at its own limit is told to stop, and has little time for that. V8 collects its heap several times meanwhile.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn whoever_has_to_stop_waits_for_no_room_for_machine_code() {
        if !is_alone("run::tests::whoever_has_to_stop_waits_for_no_room_for_machine_code") {
            return;
        }
        let (other, _hears) = running(1);
        collects_in(|scope, running| {
            other.control.memory.javascript.fill_for_tests();
            let fills = "const all = []; for (;;) all.push(new Array(1000).fill(1.5))";
            assert!(!comes_to_its_end(scope, fills));
            assert!(running.control.is_stopped());
            assert_eq!(WAITS.get(), 0);
            // Nor does it go on to wait if it waited before that.
            let share = &isolate::watched(scope).share;
            share.may_need_room_for_code();
            isolate::tests::comes_to_its_limit(scope);
            share.wait_for_room_for_code();
            assert_eq!(WAITS.get(), 0);
        });
    }

    /// V8 collects, tries once more, and then the thread is lost. The others leave only when they hear that this one waits. The one with the
    /// most is the last to go: on arm64 there is enough in all before that, but not in one piece.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn whoever_finds_no_room_for_machine_code_waits_for_one_that_leaves() {
        if !is_alone("run::tests::whoever_finds_no_room_for_machine_code_waits_for_one_that_leaves")
        {
            return;
        }
        let mut others = fill_the_range();
        assert!(code::reserved_bytes() - code::open() <= 36 << 20);
        let (says, waited) = mpsc::channel();
        let hears = on_a_thread(move |running| {
            in_an_isolate(running, |scope| {
                evaluate(scope, MAKE);
                ONCE_IT_WAITS.set(Some(Box::new(move || {
                    let large = others.remove(0);
                    others.into_iter().for_each(Other::goes);
                    goes_soon(&large.running);
                    // It goes when the program looks a second time, but not if V8 has collected once more in between: then the program had
                    // gone on without it.
                    let measured = || counts::counts().heaps_counted;
                    let before = measured();
                    let goes = move || {
                        if measured() == before {
                            large.goes();
                        }
                    };
                    at_each_look(vec![Box::new(|| ()), Box::new(goes)]);
                })));
                evaluate(scope, "make(3550); make(3550)");
                says.send(WAITS.get()).unwrap();
            });
        });
        // It would say that its thread is lost, and that would never say how often it has waited.
        assert_eq!(hears.recv().ok(), None);
        // V8 has collected at least twice for that.
        assert_eq!(waited.try_recv(), Ok(1));
    }

    /// There is enough in all, but in two pieces, and it needs one. So it waits for one that is about to leave.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn whoever_finds_no_piece_that_is_large_enough_waits_for_one_that_leaves() {
        if !is_alone(
            "run::tests::whoever_finds_no_piece_that_is_large_enough_waits_for_one_that_leaves",
        ) {
            return;
        }
        let its_piece = Other::holds(1024 << 20, |scope| {
            evaluate(scope, LARGE);
            evaluate(scope, "large(1150)");
        });
        let mut others = fill_the_range();
        let large = others.remove(0);
        its_piece.goes();
        // Else it would wait in any case.
        assert!(code::open() <= code::reserved_bytes() / 8 * 7);
        let (says, waited) = mpsc::channel();
        let hears = on_a_thread(move |running| {
            in_an_isolate(running, |scope| {
                evaluate(scope, MAKE);
                evaluate(scope, LARGE);
                goes_soon(&large.running);
                at_each_look(vec![Box::new(|| ()), Box::new(move || large.goes())]);
                evaluate(scope, "large(1500)");
                says.send(WAITS.get()).unwrap();
            });
        });
        assert_eq!(hears.recv().ok(), None);
        assert_ne!(waited.try_recv(), Ok(0), "it had room");
        others.into_iter().for_each(Other::goes);
    }

    /// V8 has a limit for old objects and machine code, and that is less than `heapMiB`. The room for new ones, also if it is empty, is no reason to
    /// tell a program that its heap is full.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_program_with_a_large_heap_that_is_not_full_waits_for_room_for_machine_code_too() {
        if !is_alone(
            "run::tests::a_program_with_a_large_heap_that_is_not_full_waits_for_room_for_machine_code_too",
        ) {
            return;
        }
        let others = fill_the_range_to_the_end();
        let (says, waited) = mpsc::channel();
        let hears = on_a_thread(move |running| {
            in_an_isolate(running, |scope| {
                evaluate(scope, MAKE);
                // 104 of the 112 MiB that V8 lets old objects have.
                evaluate(
                    scope,
                    "const held = Array.from({ length: 13312 }, () => new Array(1000).fill(1.5)); 0",
                );
                ONCE_IT_WAITS.set(Some(Box::new(|| others.goes())));
                evaluate(scope, "make(450); make(450)");
                says.send((running.control.is_stopped(), WAITS.get()))
                    .unwrap();
            });
        });
        assert_eq!(hears.recv().ok(), None);
        assert_eq!(waited.try_recv(), Ok((false, 1)));
    }

    /// With small objects V8 comes to its limit bit by bit. Then the program is told to stop and does not wait. A large object, or a table that
    /// grows, goes far beyond the limit in one request, while the heap is not full yet. Then it may wait, and is stopped after that.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_program_whose_heap_is_full_is_stopped_also_if_others_have_the_room_for_machine_code() {
        if !is_alone(
            "run::tests::a_program_whose_heap_is_full_is_stopped_also_if_others_have_the_room_for_machine_code",
        ) {
            return;
        }
        let others = fill_the_range_to_the_end();
        const LIST: &str = "let all; for (;;) all = { all, b: 1.5 }";
        const ARRAYS: &str = "const all = []; for (;;) all.push(new Array(1000).fill(1.5))";
        const LARGE: &str = "const all = []; for (;;) all.push(new Array(400000).fill(1.5))";
        const TABLE: &str = "const all = new Map(); for (let i = 0; ; i++) all.set(i, i)";
        const ONE: &str = "const all = []; for (;;) all.push(1.5)";
        for (heap_mib, is_bit_by_bit, fills) in [
            (8, true, LIST),
            (8, true, ARRAYS),
            (8, false, LARGE),
            (8, false, TABLE),
            (8, false, ONE),
            (128, true, ARRAYS),
            (128, false, LARGE),
            (128, false, ONE),
        ] {
            let limits = Limits {
                heap_bytes: heap_mib << 20,
                ..Limits::default()
            };
            let (running, hears) = running_within(&limits, 0);
            let mut program = Program::new("");
            program.limits = limits;
            let (says, ended) = mpsc::channel();
            threads::run(Box::new(move || {
                isolate::guarded(&running, || {
                    in_an_isolate_of(&program, &running, |scope| {
                        // The thread may have had another one before.
                        WAITS.set(0);
                        let ends = comes_to_its_end(scope, fills);
                        let waits = is_bit_by_bit && WAITS.get() > 0;
                        says.send((ends, running.control.is_stopped(), waits))
                            .unwrap();
                    });
                });
            }))
            .unwrap();
            // Nothing is said if the thread is not lost.
            assert_eq!(hears.recv().ok(), None, "{heap_mib} MiB: {fills}");
            let ended = ended.try_recv();
            assert_eq!(ended, Ok((false, true, false)), "{heap_mib} MiB: {fills}");
        }
        others.goes();
    }

    /// V8 needs machine code for each function that a WebAssembly module exports with a signature of its own. If it finds no room for that it
    /// collects garbage twice, says nothing of a last time, and gives the thread up. Here there is hardly a step left, until this one
    /// waits.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn whoever_exports_from_web_assembly_waits_for_one_that_leaves_too() {
        if !is_alone("run::tests::whoever_exports_from_web_assembly_waits_for_one_that_leaves_too")
        {
            return;
        }
        const EXPORTS: &str = "const number = n => n < 128 ? [n] : [n & 127 | 128, ...number(n >> 7)];
            const section = (id, items) => {
                const all = [number(items.length), items].flat(2);
                return [id, number(all.length), all].flat();
            };
            const each = make => Array.from({ length: 4000 }, (_, i) => make(i));
            const kept = [];
            // Each takes a vector (123), else V8 has one piece of code for all. And no two have a signature in common, or it has the code for
            // that already.
            const instantiate = k => kept.push(new WebAssembly.Instance(new WebAssembly.Module(new Uint8Array([
                0, 97, 115, 109, 1, 0, 0, 0,
                section(1, each(i => [96, 10, 123, ...Array.from({ length: 9 }, (_, at) => 124 + ((k * 4000 + i) >> 2 * at) % 4), 0])),
                section(3, each(number)),
                section(7, each(i => [5, [...String(10000 + i)].map(it => it.charCodeAt()), 0, number(i)].flat())),
                section(10, each(() => [2, 0, 11])),
            ].flat())))); 0";
        let others = fill_the_range_to_the_end();
        let (says, waited) = mpsc::channel();
        let hears = on_a_thread(move |running| {
            in_an_isolate(running, |scope| {
                // For faster code of JavaScript V8 collects twice too, but it does without. So a program without a module does not wait.
                evaluate(
                    scope,
                    "const sum = n => { let all = 0; for (let i = 0; i < n; i++) all += i % 7; return all };
                    for (let k = 0; k < 3000; k++) sum(500); 0",
                );
                assert_eq!(WAITS.get(), 0);
                ONCE_IT_WAITS.set(Some(Box::new(|| others.goes())));
                evaluate(scope, EXPORTS);
                // The last of the others has collected its garbage before it waits, so there can be a step or two again.
                for k in 0..64 {
                    if WAITS.get() == 0 {
                        evaluate(scope, &format!("instantiate({k}); 0"));
                    }
                }
                says.send(WAITS.get()).unwrap();
            });
        });
        assert_eq!(hears.recv().ok(), None);
        assert_eq!(waited.try_recv(), Ok(1));
    }

    /// Else a program that keeps exactly to its part counts as one with more, and is ended for its neighbours.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn machine_code_is_counted_to_the_step() {
        if !is_alone("run::tests::machine_code_is_counted_to_the_step") {
            return;
        }
        collects_in(|scope, running| {
            // Each has nearly 200 KiB, so a step of its own.
            evaluate(
                scope,
                "const word = n => {
                    let w = '';
                    for (let k = 0; k < 6; k++) { w += String.fromCharCode(97 + n % 26); n = (n * 31 + 17) >>> 0 }
                    return w;
                };
                const make = i => {
                    const words = Array.from({ length: 2000 }, (_, j) => word((i * 7919 + j * 104729 + 12345) >>> 0));
                    const it = new RegExp(words.join('|'));
                    it.test('zzzz qqqq xxxx'); it.test('zzzz qqqq xxxx');
                    return it;
                };
                for (let i = 0; i < 50; i++) make(i);
                const all = Array.from({ length: 60 }, (_, i) => make(i)); 0",
            );
            ask_for_code(running);
            isolate::collect_if_asked(scope);
            // And with each that comes after it was counted, below the part and beyond.
            for large in 60..100 {
                let small = (0..scope.number_of_heap_spaces())
                    .filter_map(|at| scope.get_heap_space_statistics(at))
                    .find(|space| space.space_name().to_bytes() == b"code_space")
                    .unwrap()
                    .space_size();
                assert!(small > 0);
                assert_eq!(
                    code::open() / heap::PIECE,
                    large + small.div_ceil(heap::PIECE)
                );
                evaluate(scope, "all.push(make(all.length))");
            }
        });
    }

    /// As the watchdog does it.
    #[cfg(feature = "ptrcomp")]
    fn ask_for_code(running: &Running) {
        running.control.memory.javascript.ask();
        assert!(running.control.ask_to_collect(Instant::now()));
    }

    /// While a program collects because it was asked, it can be asked once more, for its machine code. It then sleeps, and
    /// must not have forgotten that: nobody else is asked as long as it is waited for.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn whoever_is_asked_while_it_collects_does_so_again_before_it_sleeps() {
        if !is_alone(
            "run::tests::whoever_is_asked_while_it_collects_does_so_again_before_it_sleeps",
        ) {
            return;
        }
        for first_for_code in [false, true] {
            let collects = collects_in(|scope, running| {
                let control = &running.control;
                if first_for_code {
                    ask_for_code(running);
                } else {
                    // Worth a collection.
                    evaluate(scope, "new ArrayBuffer(5e7); 0");
                    assert!(control.ask_to_collect(Instant::now()));
                }
                let again = running.clone();
                BEFORE_IT_FORGETS.set(Some(Box::new(move || {
                    again.control.memory.javascript.forget_asking();
                    ask_for_code(&again);
                })));
                let now = Some(Instant::now());
                while matches!(control.wait(now), News::Collect) {
                    isolate::collect_if_asked(scope);
                }
                assert!(!control.memory.javascript.is_asked());
                // V8 still has the calls for between two steps.
                evaluate(scope, "for (let i = 0; i < 1e5; i++);");
            });
            assert_eq!(collects, 2, "{first_for_code}");
        }
    }

    /// Both ways to it are open to one that runs: the call between two steps comes also after it has collected.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn whoever_is_asked_for_two_reasons_at_once_collects_once() {
        if !is_alone("run::tests::whoever_is_asked_for_two_reasons_at_once_collects_once") {
            return;
        }
        let collects = collects_in(|scope, running| {
            evaluate(scope, "new ArrayBuffer(5e7); 0");
            assert!(running.control.ask_to_collect(Instant::now()));
            ask_for_code(running);
            evaluate(scope, "for (let i = 0; i < 1e5; i++);");
            assert!(!running.control.memory.javascript.is_asked());
            assert_eq!(running.control.asked_at(), None);
        });
        assert_eq!(collects, 1);
    }

    #[test]
    #[cfg(feature = "ptrcomp")]
    fn whoever_has_to_stop_collects_nothing_for_others() {
        if !is_alone("run::tests::whoever_has_to_stop_collects_nothing_for_others") {
            return;
        }
        let collects = collects_in(|scope, running| {
            ask_for_code(running);
            running.control.stop(Stop::Cancelled);
            isolate::collect_if_asked(scope);
        });
        assert_eq!(collects, 0);
    }

    /// Else a program is not asked to collect its garbage any more, and is stopped instead, because others took long to go.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn what_a_program_waits_for_others_is_no_time_of_its_collection() {
        if !is_alone("run::tests::what_a_program_waits_for_others_is_no_time_of_its_collection") {
            return;
        }
        collects_in(|scope, running| {
            let garbage = &running.control.garbage;
            garbage.take_longest();
            let mut took = Duration::ZERO;
            heap::tests::short_until_the_spare_is_gone(
                || took = garbage.take_longest(),
                || scope.low_memory_notification(),
            );
            assert!(took > Duration::ZERO, "its time went on while it waited");
        });
    }

    #[test]
    fn v8_says_when_it_makes_a_full_collection() {
        engine::start(engine::abort);
        let (running, _hears) = running(0);
        let program = Program::new("");
        let share = running.share().unwrap();
        let mut isolate = RunIsolate::new(&program, running.clone(), share);
        let isolate = &mut isolate.isolate;
        {
            v8::scope!(let scope, isolate);
            let context = counts::context(scope);
            let scope = &mut v8::ContextScope::new(scope, context);
            evaluate(
                scope,
                "globalThis.all = Array.from({ length: 1e5 }, () => [])",
            );
        }
        // How long one takes, and no more: a program with a long one is not asked again.
        let garbage = &running.control.garbage;
        garbage.take_longest();
        let began = Instant::now();
        isolate.low_memory_notification();
        let (took, all) = (garbage.take_longest(), began.elapsed());
        assert!(took > Duration::ZERO && took <= all, "{took:?} of {all:?}");

        let clock = ThreadClock::of_this_thread();
        let (began, worked) = (clock.now(), running.control.worked(clock));
        while clock.now() - began < Duration::from_millis(100) {
            isolate.low_memory_notification();
        }
        let (all, worked) = (clock.now() - began, running.control.worked(clock) - worked);
        assert!(worked < all / 2, "{worked:?} of {all:?}");

        // And when it is over.
        const WORK: Duration = Duration::from_millis(20);
        // In this order: the time between the two readings must not be missing in what is compared.
        let (worked, began) = (running.control.worked(clock), clock.now());
        while clock.now() - began < WORK {
            std::hint::spin_loop();
        }
        assert!(running.control.worked(clock) - worked >= WORK);
    }
}
