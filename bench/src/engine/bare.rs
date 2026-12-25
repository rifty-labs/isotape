//! The baseline: the least code around the `v8` crate that gives the same results. V8 is set
//! up by `isotape-core`, because V8's own settings are part of the work: the flags, its threads,
//! the sizes of the heap. Everything else isotape does is what we measure.

use std::cell::{Cell, OnceCell};
use std::ffi::c_void;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::Side;
use crate::scenarios::{self, Scenario};
use crate::sys::{self, SharedBytes};

pub struct Bare {
    limits: isotape_core::Limits,
    has_clock: bool,
    calls_host: bool,
    snapshot: Option<&'static [u8]>,
}

pub struct Program {
    program: scenarios::Program,
    /// For a known program: what V8 compiled of it in the first run.
    form: Option<OnceCell<Vec<u8>>>,
}

/// What a program runs in. None has yet.
struct Fresh {
    context: v8::Global<v8::Context>,
    isolate: v8::OwnedIsolate,
}

/// For [`now`], which V8 calls without a pointer to `Bare`.
static STARTED: OnceLock<Instant> = OnceLock::new();
static SHARED: OnceLock<Vec<SharedBytes>> = OnceLock::new();
thread_local! {
    /// The call of the host function that has no answer yet.
    static CALL: Cell<Option<v8::Global<v8::PromiseResolver>>> = const { Cell::new(None) };
}

impl Side for Bare {
    const FLAGS: &'static [&'static str] = isotape_core::V8_FLAGS;

    type Program = Program;

    fn start(scenario: &Scenario) -> Self {
        Self::with_flags(scenario, Self::FLAGS)
    }

    fn program(&self, scenario: &Scenario, program: &scenarios::Program) -> Program {
        assert!(
            program.source.is_ascii(),
            "the baseline knows one kind of string"
        );
        Program {
            program: program.clone(),
            form: scenario.is_known.then(OnceCell::new),
        }
    }

    fn run(&mut self, program: &Program) -> (Option<String>, Option<Duration>) {
        (self.run_to_its_end(self.fresh(), program).0, None)
    }
}

impl Bare {
    fn fresh(&self) -> Fresh {
        let mut params = v8::CreateParams::default()
            .set_max_young_generation_size_in_bytes(self.limits.young_heap_bytes())
            .set_max_old_generation_size_in_bytes(self.limits.old_heap_bytes());
        if let Some(snapshot) = self.snapshot {
            params = params.snapshot_blob(snapshot.into());
        }
        let mut isolate = v8::Isolate::new(params);
        let context = {
            v8::scope!(let scope, &mut isolate);
            let context = v8::Context::new(scope, Default::default());
            v8::Global::new(scope, context)
        };
        Fresh { context, isolate }
    }

    /// The result, and the moment it was there. The isolate went after that.
    ///
    /// It does not look for what only isotape refuses, such as a module without a default export or a
    /// rejected promise that nobody waits for: isotape runs the same program, and fails there.
    fn run_to_its_end(&self, fresh: Fresh, program: &Program) -> (Option<String>, Duration) {
        // In this order: the isolate has to go last.
        let Fresh {
            mut isolate,
            context,
        } = fresh;
        self.run_in(&mut isolate, context, program)
    }

    fn run_in(
        &self,
        isolate: &mut v8::Isolate,
        context: v8::Global<v8::Context>,
        program: &Program,
    ) -> (Option<String>, Duration) {
        let Program { program, form } = program;
        let known = form.as_ref().and_then(OnceCell::get);
        v8::scope!(let scope, isolate);
        let context = v8::Local::new(scope, context);
        let scope = &mut v8::ContextScope::new(scope, context);
        if self.has_clock {
            install_clock(scope);
        }

        // ASCII needs no decoding, neither here nor in isotape.
        let text = v8::NewStringType::Normal;
        let source = v8::String::new_from_one_byte(scope, program.source.as_bytes(), text)
            .expect("the source fits a string");
        let name = v8::String::new(scope, "main.js").expect("a short string");
        let origin = v8::ScriptOrigin::new(
            scope,
            name.into(),
            0,
            0,
            false,
            0,
            None,
            false,
            false,
            true, // a module
            None,
        );
        use v8::script_compiler::{self, CachedData, CompileOptions, NoCacheReason, Source};
        let module = if let Some(known) = known {
            let known = CachedData::new(known);
            let mut source = Source::new_with_cached_data(source, Some(&origin), known);
            let options = CompileOptions::ConsumeCodeCache;
            let reason = NoCacheReason::NoReason;
            let module = script_compiler::compile_module2(scope, &mut source, options, reason);
            let is_taken = (source.get_cached_data()).is_some_and(|known| !known.rejected());
            assert!(is_taken, "V8 takes what it compiled itself");
            module
        } else {
            script_compiler::compile_module(scope, &mut Source::new(source, Some(&origin)))
        };
        let module = module.expect("the program compiles");
        // V8 gives it only before the module has run.
        let new = form.as_ref().filter(|form| form.get().is_none());
        let new = new.map(|form| (form, module.get_unbound_module_script(scope)));
        module
            .instantiate_module(scope, |_, _, _, _| None)
            .expect("the program imports nothing");
        let evaluated = module.evaluate(scope).expect("V8 gives a promise");
        assert!(
            evaluated.cast::<v8::Promise>().state() == v8::PromiseState::Fulfilled,
            "the program did not run to its end"
        );
        let exports = module.get_module_namespace().cast::<v8::Object>();
        let key = v8::String::new(scope, "default").expect("a short string");
        let mut result = exports
            .get(scope, key.into())
            .expect("reading an export runs no code");
        if let Some(shared) = SHARED.get() {
            let arrays = map_all(scope, &shared[..program.shared as usize]);
            let function = result.cast::<v8::Function>();
            let this = v8::undefined(scope).into();
            result = (function.call(scope, this, &[arrays.into()])).expect("the program runs");
        }
        if self.calls_host {
            result = run_with_host(scope, result.cast());
        }
        assert!(
            result.is_undefined() || result.is_string(),
            "a program gives JSON or nothing"
        );
        let result = (!result.is_undefined())
            .then(|| result.cast::<v8::String>().to_rust_string_lossy(scope));
        let ended = sys::now();
        // Once, in a run that does not count: a process warms up first.
        if let Some((form, script)) = new {
            form.get_or_init(|| {
                script
                    .create_code_cache()
                    .expect("V8 can write it")
                    .to_vec()
            });
        }
        (result, ended)
    }
}

/// The baseline for isotape as a service sees it. The service has its result before the isolate is taken
/// down, so here the time ends there, too. And as isotape makes an isolate before there is a run for it, this one does so
/// too where it has the time: in the pause before each run, if the scenario [has those](scenarios::Measure::has_pauses).
pub struct UntilResult {
    bare: Bare,
    makes_ahead: bool,
    ahead: Option<Fresh>,
}

impl Side for UntilResult {
    const FLAGS: &'static [&'static str] = Bare::FLAGS;

    type Program = Program;

    fn start(scenario: &Scenario) -> Self {
        Self::of(Bare::start(scenario), scenario)
    }

    fn program(&self, scenario: &Scenario, program: &scenarios::Program) -> Program {
        self.bare.program(scenario, program)
    }

    fn run(&mut self, program: &Program) -> (Option<String>, Option<Duration>) {
        let fresh = self.ahead.take().unwrap_or_else(|| self.bare.fresh());
        let (result, ended) = self.bare.run_to_its_end(fresh, program);
        if self.makes_ahead {
            self.ahead = Some(self.bare.fresh());
        }
        (result, Some(ended))
    }
}

impl UntilResult {
    fn of(bare: Bare, scenario: &Scenario) -> Self {
        Self {
            bare,
            makes_ahead: scenario.measure.has_pauses(),
            ahead: None,
        }
    }
}

/// THROWAWAY: what a fresh isolate for each run costs. This has one for all, and each run a new context in it.
pub struct OneIsolate {
    isolate: v8::OwnedIsolate,
    bare: Bare,
}

impl Side for OneIsolate {
    const FLAGS: &'static [&'static str] = Bare::FLAGS;

    type Program = Program;

    fn start(scenario: &Scenario) -> Self {
        let bare = Bare::start(scenario);
        let isolate = bare.fresh().isolate;
        Self { isolate, bare }
    }

    fn program(&self, scenario: &Scenario, program: &scenarios::Program) -> Program {
        self.bare.program(scenario, program)
    }

    fn run(&mut self, program: &Program) -> (Option<String>, Option<Duration>) {
        let context = {
            v8::scope!(let scope, &mut self.isolate);
            let context = v8::Context::new(scope, Default::default());
            v8::Global::new(scope, context)
        };
        (
            self.bare.run_in(&mut self.isolate, context, program).0,
            None,
        )
    }
}

/// The baseline with the flags V8 has by default. The baseline takes longer than this by what
/// isotape's flags cost.
pub struct DefaultFlags(Bare);

impl Side for DefaultFlags {
    /// The harness uses one isolate with a snapshot and one without in the same process.
    /// Without this flag V8 then corrupts memory, see [`isotape_core::V8_FLAGS`].
    const FLAGS: &'static [&'static str] = &["--no-extensible-ro-snapshot"];

    type Program = Program;

    fn start(scenario: &Scenario) -> Self {
        Self(Bare::with_flags(scenario, Self::FLAGS))
    }

    fn program(&self, scenario: &Scenario, program: &scenarios::Program) -> Program {
        self.0.program(scenario, program)
    }

    fn run(&mut self, program: &Program) -> (Option<String>, Option<Duration>) {
        self.0.run(program)
    }
}

impl Bare {
    fn with_flags(scenario: &Scenario, flags: &[&str]) -> Self {
        isotape_core::set_up_v8(flags);
        STARTED.get_or_init(Instant::now);
        if scenario.shared_bytes.is_some() {
            SHARED.get_or_init(|| scenario.each_shared(SharedBytes::new));
        }
        assert!(
            scenario.snapshot.is_none() || !scenario.has_clock,
            "the baseline cannot put functions into a snapshot yet"
        );
        Self {
            limits: isotape_core::Limits {
                heap_bytes: scenario.heap_bytes,
                ..Default::default()
            },
            has_clock: scenario.has_clock,
            calls_host: scenario.calls_host,
            snapshot: scenario.snapshot.as_deref().map(build_snapshot),
        }
    }
}

/// Lives as long as the process, like the one snapshot of a service.
fn build_snapshot(source: &str) -> &'static [u8] {
    let mut isolate = v8::Isolate::snapshot_creator(None, None);
    {
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        scope.set_default_context(context);
        let scope = &mut v8::ContextScope::new(scope, context);
        let source = v8::String::new(scope, source).expect("the source fits a string");
        let script = v8::Script::compile(scope, source, None).expect("the source compiles");
        script.run(scope).expect("the source runs");
    }
    let blob = isolate
        .create_blob(v8::FunctionCodeHandling::Keep)
        .expect("V8 can write the snapshot");
    Vec::leak(blob.to_vec())
}

fn install_clock(scope: &mut v8::PinScope<'_, '_>) {
    let performance = v8::Object::new(scope);
    let now = v8::Function::new(scope, now).expect("V8 makes a function");
    let key = v8::String::new(scope, "now").expect("a short string");
    performance.set(scope, key.into(), now.into());
    let key = v8::String::new(scope, "performance").expect("a short string");
    let global = scope.get_current_context().global(scope);
    global.set(scope, key.into(), performance.into());
}

fn now(
    _: &mut v8::PinScope<'_, '_>,
    _: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    let started = STARTED.get().expect("set at the start");
    result.set_double(started.elapsed().as_secs_f64() * 1000.0);
}

/// Calls the function of a program that [calls the host](Scenario::calls_host), and answers its calls until its promise has
/// the result. An answer comes when the program can do nothing more, as from a service.
fn run_with_host<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    function: v8::Local<'s, v8::Function>,
) -> v8::Local<'s, v8::Value> {
    let host = v8::Object::new(scope);
    let nothing = v8::Function::new(scope, nothing).expect("V8 makes a function");
    let key = v8::String::new(scope, "nothing").expect("a short string");
    host.set(scope, key.into(), nothing.into());
    let undefined = v8::undefined(scope).into();
    let promise = function.call(scope, undefined, &[undefined, host.into()]);
    // V8 has done all that could be done when `call` and `resolve` return.
    let promise = promise.expect("the program runs").cast::<v8::Promise>();
    while let Some(call) = CALL.take() {
        v8::scope!(let scope, scope);
        let undefined = v8::undefined(scope).into();
        v8::Local::new(scope, call).resolve(scope, undefined);
    }
    assert!(
        promise.state() == v8::PromiseState::Fulfilled,
        "the program did not run to its end"
    );
    promise.result(scope)
}

fn nothing(
    scope: &mut v8::PinScope<'_, '_>,
    _: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    let call = v8::PromiseResolver::new(scope).expect("V8 makes a promise");
    result.set(call.get_promise(scope).into());
    let before = CALL.replace(Some(v8::Global::new(scope, call)));
    assert!(before.is_none(), "the program waits for each answer");
}

fn map_all<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    shared: &[SharedBytes],
) -> v8::Local<'s, v8::Array> {
    let arrays = v8::Array::new(scope, 0);
    for (index, bytes) in shared.iter().enumerate() {
        let array = map(scope, bytes);
        arrays.set_index(scope, index as u32, array.into());
    }
    arrays
}

fn map<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    shared: &SharedBytes,
) -> v8::Local<'s, v8::Uint8Array> {
    unsafe extern "C" fn unmap(start: *mut c_void, len: usize, _: *mut c_void) {
        // SAFETY: V8 calls this once, when no buffer uses the mapping any more, with the
        // address and length it was given below.
        unsafe { libc::munmap(start, len) };
    }

    let (start, len) = (shared.map(), shared.len());
    // SAFETY: the mapping is `len` bytes, readable, writable and used by nothing else. The
    // bytes behind it live as long as the process.
    let store = unsafe {
        v8::ArrayBuffer::new_backing_store_from_ptr(start, len, unmap, std::ptr::null_mut())
    };
    let buffer = v8::ArrayBuffer::with_backing_store(scope, &store.make_shared());
    v8::Uint8Array::new(scope, buffer, 0, len).expect("the array covers the buffer")
}

#[cfg(test)]
mod tests {
    use std::sync::{LazyLock, Mutex, PoisonError};

    use super::*;

    /// V8 starts once per process, and all tests here share one.
    static SIDE: LazyLock<Mutex<Bare>> =
        LazyLock::new(|| Mutex::new(Bare::start(&scenarios::all()[0])));

    fn run(source: &str) {
        let mut side = SIDE.lock().unwrap_or_else(PoisonError::into_inner);
        side.run(&Program {
            program: scenarios::Program {
                source: source.into(),
                ..scenarios::all()[0].program.clone()
            },
            form: None,
        });
    }

    #[test]
    #[should_panic(expected = "the program did not run to its end")]
    fn a_program_that_throws_is_not_taken_for_one_without_a_result() {
        run("throw 1; export default undefined");
    }

    /// Else isotape, which has done so, would look faster than bare V8.
    #[test]
    fn after_a_pause_the_isolate_is_there_before_the_run() {
        LazyLock::force(&SIDE);
        for (id, is_ready) in [
            ("empty", false),
            ("empty-after-pause", true),
            ("native-call", true),
        ] {
            let scenario = scenarios::all().into_iter().find(|one| one.id == id);
            let scenario = scenario.unwrap();
            let bare = Bare {
                limits: Default::default(),
                has_clock: scenario.has_clock,
                calls_host: scenario.calls_host,
                snapshot: None,
            };
            let mut side = UntilResult::of(bare, &scenario);
            let program = side.program(&scenario, &scenario.program);
            // The second run takes what the first has made.
            for _ in 0..2 {
                side.run(&program);
                assert_eq!(side.ahead.is_some(), is_ready, "{id}");
            }
        }
    }

    /// isotape reads none. A file the baseline reads for each isolate would hide overhead.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_run_reads_no_file() {
        /// What this thread has read so far, in calls.
        fn reads() -> u64 {
            let io = std::fs::read_to_string("/proc/thread-self/io").unwrap();
            let calls = io.lines().find_map(|line| line.strip_prefix("syscr: "));
            calls.unwrap().parse().unwrap()
        }
        run("export default undefined");
        let start = reads();
        let looking = reads() - start;
        let start = reads();
        run("export default undefined");
        assert_eq!(reads() - start - looking, 0);
    }
}
