//! Trusted code whose state is stored, for programs to start from.

use std::cell::RefCell;
use std::sync::Arc;

use isotape_protocol::{Outcome, PREPARE_OUTPUT_BYTES};

use crate::control::{Control, Finish, Grace};
use crate::heap::{Held, Room};
use crate::isolate::{self, RunIsolate};
use crate::kept_text::KeptText;
use crate::limits::Limits;
use crate::malloc::{self, Account};
use crate::modules::{self, Modules};
use crate::outcome::GuestError;
use crate::run::{self, End, Outlet, Run, RunState, Running};
use crate::snapshot::Snapshot;
use crate::text::Text;
use crate::{Error, counts, engine, json, late_names, ops, threads, wasm, watchdog};

/// The code that makes a state, and what it runs with.
#[derive(Clone)]
pub struct Setup {
    code: KeptText,
    modules: Vec<(Text, KeptText)>,
    limits: Limits,
}

impl Setup {
    /// `code` is the source of an ES module. What it exports is not looked at.
    pub fn new(code: impl Into<Text>) -> Self {
        Self {
            code: code.into().into(),
            modules: Vec::new(),
            limits: Limits::default(),
        }
    }

    /// Let it import `text` by this name.
    pub fn module(mut self, name: impl Into<Text>, text: impl Into<Text>) -> Self {
        self.modules.push((name.into(), text.into().into()));
        self
    }

    /// The limits for values and host calls have no meaning here. Those of time are for the code; what
    /// V8 takes to store the state comes on top.
    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }
}

/// Runs `setup` and stores the state it leaves, on a thread of its own. The end is a message `ended`
/// with that state, for [`Snapshot::from_state`], or with what went wrong.
///
/// **The setup is trusted.** What it leaves is there in every program that starts from the state.
///
/// It finds what a program finds, except for what V8 adds when a program starts. Its clocks count from its
/// own start. Handlers it sets with `isotape.onUnhandledRejection` and `isotape.onMissingImport` are called
/// while it runs and stay set in every program.
///
/// **It needs a process of its own**, one that runs no program:
///
/// - V8 cannot store everything, and ends the process over most of what it cannot. The reason that is
///   given to [`start_v8`](crate::start_v8) says that it was for this.
/// - After a setup that failed or was stopped, its isolate stays: V8 can end it only by storing it.
///
/// With the feature `ptrcomp` it can leave 64 `ArrayBuffer`s of 983,033 bytes or more, which is about 960 KiB, and 16,384 smaller ones with 24 MiB together. That is as many as each program
/// has room for, whatever the others in its process hold. More of them fit into one large buffer, as parts of it.
///
/// The state was loaded once, and an empty program has started from it, before this says so.
///
/// An error means that nothing has started and `outlet` will not be called.
pub fn prepare(setup: Setup, outlet: impl Outlet) -> Result<Run, Error> {
    let account = Account::default();
    let running = Running::accept(
        &setup.limits,
        Held::default(),
        account,
        true,
        outlet,
        Grace::USUAL,
    )?;
    let run = Run(running.clone());
    threads::run(Box::new(move || on_thread(&setup, &running)))
        .map_err(|error| Error::System("a thread", error))?;
    Ok(run)
}

/// Begins the reason if V8 ends the process over what the setup left. V8's own words that follow name
/// parts of V8, so this says what usually is behind them.
const CANNOT_KEEP: &str = "V8 cannot keep what the setup left. The usual cause is an `Intl` object, such as an \
     `Intl.NumberFormat`, a `FinalizationRegistry` with an object that is gone, or a resizable `ArrayBuffer`. \
     Create it on first use instead. V8 says";

/// Programs count the ids of their timers from 1. What the setup left may still know an id of its own, and
/// must not clear a timer of the program with it. A program would first have to start as many as this.
const TIMER_IDS: u32 = 1 << 30;

/// What the setup left.
enum Left {
    State,
    Failed(GuestError),
    CannotBeKept(String),
}

fn on_thread(setup: &Setup, running: &Arc<Running>) {
    let Some(share) = running.share() else {
        return;
    };
    running.begins();
    let ended = isolate::guarded(running, || {
        let room = Room::make(&share, || false).expect("nobody else is here");
        let mut isolate = RunIsolate::for_setup(&setup.limits, running.clone(), share.clone());
        let ended = evaluate(&mut isolate.isolate, setup, running, |isolate| {
            drop(room);
            isolate::begin(isolate);
        });
        (isolate, ended)
    });
    let (mut isolate, ended) = ended;
    let Some((finish, left)) = ended else {
        // Its thread was late, or lost, and its end has been said.
        running.say_back_if_awaited();
        isolate.abandon();
        return std::mem::forget(share);
    };
    let left = match left {
        Left::State if !finish.is_early() => cannot_be_stored(&mut isolate).unwrap_or(Left::State),
        left => left,
    };
    let mut body = Vec::new();
    let outcome = match &left {
        _ if finish.is_early() => running.no_result(&finish),
        Left::State => {
            let stored = engine::while_doing(CANNOT_KEEP, || {
                let blob = isolate.into_blob();
                // The next isolates have the same memory. The end is said when they are gone too.
                drop(share);
                running.claim.release();
                // If the setup has used up the addresses, nothing begins here from now on, however late the watchdog is. If it is in time, no test
                // notices the loss of this.
                malloc::uncounted(|| watchdog::say_news_of_addresses(running));
                Snapshot::prove(&blob.ok_or("V8 gave no state")?)
            });
            // What a run was given is what `ended` says, so this limit is checked last.
            let limits = &setup.limits;
            let most = limits.heap_bytes.saturating_add(limits.array_buffer_bytes);
            let stored = stored.and_then(|state| match state.len() {
                size if size > most => Err(format!(
                    "The state takes {size} bytes, more than `heapMiB` and `buffersMiB` of the setup \
                     together. Raise one of them."
                )),
                _ => Ok(state),
            });
            match &stored {
                Ok(state) => {
                    // Room for all that follows it too. Growth would copy the state once more.
                    body.reserve_exact(state.len() + PREPARE_OUTPUT_BYTES as usize + run::SMALL);
                    let outcome = Outcome::Environment(state);
                    running.complete_without_value(&mut body, outcome, &finish);
                }
                Err(why) => {
                    let outcome = Outcome::CannotBeKept(why);
                    running.complete_without_value(&mut body, outcome, &finish);
                }
            }
            return running.say_end(body);
        }
        Left::Failed(error) => Outcome::Error(error.as_text()),
        Left::CannotBeKept(why) => Outcome::CannotBeKept(why),
    };
    running.complete_without_value(&mut body, outcome, &finish);
    running.say_end(body);
    isolate.abandon();
    std::mem::forget(share);
}

/// What the objects of a state can have at most, see [`cannot_be_stored`].
pub(crate) const MOST_IN_OBJECTS: usize = MOST / 2;
const MOST: usize = 1008 * 1024 * 1024;

/// V8 writes a state into a buffer that doubles when it is full, and its allocator ends the process
/// without a word when asked for 2 GiB at once. So a state has to stay below 1 GiB. An object can take
/// about twice as much there as on the heap; the few MiB below that are for V8's own.
///
/// The code is done: what V8 takes from here on is ours.
fn cannot_be_stored(isolate: &mut RunIsolate) -> Option<Left> {
    malloc::uncounted(|| is_too_large(isolate))
}

fn is_too_large(isolate: &mut RunIsolate) -> Option<Left> {
    let size = |isolate: &mut RunIsolate| {
        isolate.used_heap_bytes().saturating_mul(2) + isolate.array_buffer_bytes()
    };
    if size(isolate) <= MOST {
        return None;
    }
    isolate.collect_garbage();
    let heap = isolate.used_heap_bytes() >> 20;
    let buffers = isolate.array_buffer_bytes() >> 20;
    (size(isolate) > MOST).then(|| {
        Left::CannotBeKept(format!(
            "The setup left {heap} MiB of objects and {buffers} MiB in ArrayBuffers. V8 can store \
             504 MiB of objects, or 1008 MiB in ArrayBuffers and correspondingly less of both."
        ))
    })
}

/// Runs the setup. `None` if its end was said meanwhile, because the thread was late. `is_made`: V8 has all it
/// starts from.
fn evaluate(
    isolate: &mut v8::Isolate,
    setup: &Setup,
    running: &Arc<Running>,
    is_made: impl FnOnce(&mut v8::Isolate),
) -> Option<(Finish, Left)> {
    let control = &running.control;
    let handle = isolate.thread_safe_handle();
    v8::scope!(let scope, isolate);
    let default = counts::context(scope);
    scope.set_default_context(default);
    let context = counts::context(scope);
    // Programs find it at index 0.
    scope.add_context(context);
    is_made(scope);
    let scope = &mut v8::ContextScope::new(scope, context);
    let added_late = wasm::prepare_snapshot(scope)
        .and_then(|()| json::install(scope))
        .and_then(|()| json::make(scope))
        .and_then(|()| ops::install(scope))
        .and_then(|()| late_names::watch(scope))
        .expect("no code has run in this context yet that could make this fail");
    scope.set_slot(Modules::new(&setup.modules, None));

    let Some(started) = control.attach(handle) else {
        return Some((control.finish().ok()?, Left::State));
    };
    isolate::starts(scope);
    watchdog::add(running, started);
    // It shares its process with nobody, so its clocks need not be coarse.
    let mut state = RunState::new(&setup.limits, false, running.clone(), started);
    state.timers.count_from(TIMER_IDS);
    scope.set_slot(RefCell::new(state));
    let left = match run_code(scope, setup, control) {
        Ok(()) => what_it_left(scope, added_late),
        Err(End::Error(error)) => Left::Failed(error),
        // If somebody did, `finish` says why, and that goes first.
        Err(End::Stopped) => Left::Failed(run::nobody_stopped_it()),
        Err(End::TooLarge) => unreachable!("nobody asks for the value of a setup"),
    };
    Some((running.finish()?, left))
}

fn run_code(scope: &mut v8::PinScope<'_, '_>, setup: &Setup, control: &Control) -> Result<(), End> {
    let (_, evaluated) = run::begin(scope, &setup.code, "setup.js")?;
    run::settle(scope, evaluated, control, None).map(|_| ())
}

/// Looks for what is known not to survive. What this does not find, V8 does.
fn what_it_left(scope: &mut v8::PinScope<'_, '_>, added_late: v8::Local<v8::Function>) -> Left {
    let timers = scope
        .get_slot::<RefCell<RunState>>()
        .map_or(0, |state| state.borrow().timers.len());
    if timers > 0 {
        return Left::CannotBeKept(format!(
            "The setup left timers that are still waiting: {timers}. Clear them, or wait for them with \
             a top-level `await`."
        ));
    }
    if let Some(name) = modules::unfinished_import(scope) {
        return Left::CannotBeKept(format!(
            "The setup left an `import()` of \"{name}\" that has not finished. Wait for it with a top-level \
             `await`."
        ));
    }
    match late_names::taken(scope, added_late) {
        Some(why) => Left::CannotBeKept(why),
        None => Left::State,
    }
}

#[cfg(all(test, feature = "ptrcomp"))]
mod tests {
    use super::*;
    use crate::run::tests::{is_alone, on_a_thread};

    /// The code of the setup is done. What we do then to find out whether V8 can store its state is not on its
    /// account, or a setup close to its bound would be lost for it, and never hear why.
    #[test]
    fn a_setup_does_not_pay_for_the_look_at_what_it_left() {
        if !is_alone("setup::tests::a_setup_does_not_pay_for_the_look_at_what_it_left") {
            return;
        }
        let hears = on_a_thread(|running| {
            let limits = Limits {
                array_buffer_bytes: 1010 << 20,
                ..Limits::default()
            };
            let share = running.share().unwrap();
            let mut isolate = RunIsolate::for_setup(&limits, running.clone(), share);
            {
                v8::scope!(let scope, &mut isolate.isolate);
                let context = counts::context(scope);
                scope.set_default_context(context);
                let scope = &mut v8::ContextScope::new(scope, context);
                let buffer = v8::ArrayBuffer::new(scope, 1009 << 20);
                let key = v8::String::new(scope, "kept").unwrap().into();
                context
                    .global(scope)
                    .set(scope, key, buffer.into())
                    .unwrap();
            }
            let left =
                malloc::without_room(&running.control.memory, || cannot_be_stored(&mut isolate));
            isolate.abandon();
            if matches!(left, Some(Left::CannotBeKept(_))) {
                running.outlet.worn_out(0);
            }
        });
        assert_eq!(hears.recv(), Ok("worn out"));
    }
}
