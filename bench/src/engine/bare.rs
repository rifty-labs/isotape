//! The baseline: the least code around the `v8` crate that gives the same results. V8 is set
//! up as `isotape-core` sets it up, because V8's own settings are part of the work: the flags,
//! the platform, the sizes of the heap, where random numbers come from. Everything else isotape
//! does is what we measure.

use std::ffi::c_void;
use std::sync::OnceLock;
use std::time::Instant;

use super::Side;
use crate::scenarios::Scenario;
use crate::sys::SharedBytes;

pub struct Bare {
    limits: isotape_core::Limits,
    operations: Vec<String>,
    snapshot: Option<&'static [u8]>,
}

/// For the operations, which V8 calls without a pointer to `Bare`.
static STARTED: OnceLock<Instant> = OnceLock::new();
static SHARED: OnceLock<SharedBytes> = OnceLock::new();

impl Side for Bare {
    const FLAGS: &'static [&'static str] = isotape_core::V8_FLAGS;

    type Program = String;

    fn start(scenario: &Scenario) -> Self {
        Self::with_flags(scenario, Self::FLAGS)
    }

    fn program(&self, _: &Scenario, source: &str) -> String {
        assert!(source.is_ascii(), "the baseline knows one kind of string");
        source.into()
    }

    fn run(&mut self, source: &String) -> Option<String> {
        let mut params = v8::CreateParams::default()
            .set_max_young_generation_size_in_bytes(self.limits.young_heap_bytes())
            .set_max_old_generation_size_in_bytes(self.limits.old_heap_bytes());
        if let Some(snapshot) = self.snapshot {
            params = params.snapshot_blob(snapshot.into());
        }
        let mut isolate = v8::Isolate::new(params);
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        if !self.operations.is_empty() {
            install(scope, &self.operations);
        }

        // ASCII needs no decoding, neither here nor in isotape.
        let text = v8::NewStringType::Normal;
        let source = v8::String::new_from_one_byte(scope, source.as_bytes(), text)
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
        let mut source = v8::script_compiler::Source::new(source, Some(&origin));
        let module =
            v8::script_compiler::compile_module(scope, &mut source).expect("the program compiles");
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
        let result = exports
            .get(scope, key.into())
            .expect("reading an export runs no code");
        if result.is_undefined() {
            return None;
        }
        assert!(result.is_string(), "a program gives JSON or nothing");
        Some(result.to_rust_string_lossy(scope))
    }
}

/// The baseline with the flags V8 has by default. The baseline takes longer than this by what
/// isotape's flags cost.
pub struct DefaultFlags(Bare);

impl Side for DefaultFlags {
    /// The harness uses one isolate with a snapshot and one without in the same process.
    /// Without this flag V8 then corrupts memory, see [`isotape_core::V8_FLAGS`].
    const FLAGS: &'static [&'static str] = &["--no-extensible-ro-snapshot"];

    type Program = String;

    fn start(scenario: &Scenario) -> Self {
        Self(Bare::with_flags(scenario, Self::FLAGS))
    }

    fn program(&self, scenario: &Scenario, source: &str) -> String {
        self.0.program(scenario, source)
    }

    fn run(&mut self, source: &String) -> Option<String> {
        self.0.run(source)
    }
}

impl Bare {
    fn with_flags(scenario: &Scenario, flags: &[&str]) -> Self {
        // By default V8 on Linux reads a file several times for each isolate.
        v8::V8::set_entropy_source(|bytes| {
            // SAFETY: the pointer and length describe `bytes`, which we may write to.
            let failed = unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), bytes.len()) };
            assert_eq!(failed, 0, "the system gives random bytes");
            true
        });
        for flag in flags {
            v8::V8::set_flags_from_string(flag);
        }
        let platform = v8::new_default_platform(0, false).make_shared();
        v8::V8::initialize_platform(platform);
        v8::V8::initialize();

        STARTED.get_or_init(Instant::now);
        if let Some(shared) = &scenario.shared_bytes {
            SHARED.get_or_init(|| SharedBytes::new(&vec![1; shared.len]));
        }
        assert!(
            scenario.snapshot.is_none() || scenario.operations.is_empty(),
            "the baseline cannot put operations into a snapshot yet"
        );
        Self {
            limits: isotape_core::Limits {
                heap_bytes: scenario.heap_bytes,
                ..Default::default()
            },
            operations: scenario.operations.clone(),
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

fn install(scope: &mut v8::PinScope<'_, '_>, operations: &[String]) {
    let object = v8::Object::new(scope);
    for name in operations {
        let function = match name.as_str() {
            "now" => v8::Function::new(scope, now),
            "sharedBytes" => v8::Function::new(scope, shared_bytes),
            _ => panic!("the baseline has no operation {name}"),
        }
        .expect("V8 makes a function");
        let key = v8::String::new(scope, name).expect("a short string");
        object.set(scope, key.into(), function.into());
    }
    let key = v8::String::new(scope, "isotape").expect("a short string");
    let global = scope.get_current_context().global(scope);
    global.set(scope, key.into(), object.into());
}

fn now(
    _: &mut v8::PinScope<'_, '_>,
    _: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    let started = STARTED.get().expect("set at the start");
    result.set_double(started.elapsed().as_secs_f64() * 1000.0);
}

/// All names stand for the same bytes, so the name is not looked at. Finding bytes by name is
/// a service of isotape and counts as its overhead.
fn shared_bytes(
    scope: &mut v8::PinScope<'_, '_>,
    _: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    unsafe extern "C" fn unmap(start: *mut c_void, len: usize, _: *mut c_void) {
        // SAFETY: V8 calls this once, when no buffer uses the mapping any more, with the
        // address and length it was given below.
        unsafe { libc::munmap(start, len) };
    }

    let shared = SHARED.get().expect("set at the start");
    let (start, len) = (shared.map(), shared.len());
    // SAFETY: the mapping is `len` bytes, readable, writable and used by nothing else. The
    // bytes behind it live as long as the process.
    let store = unsafe {
        v8::ArrayBuffer::new_backing_store_from_ptr(start, len, unmap, std::ptr::null_mut())
    };
    let buffer = v8::ArrayBuffer::with_backing_store(scope, &store.make_shared());
    let array = v8::Uint8Array::new(scope, buffer, 0, len).expect("the array covers the buffer");
    result.set(array.into());
}

#[cfg(test)]
mod tests {
    use std::sync::{LazyLock, Mutex, PoisonError};

    use super::*;

    /// V8 starts once per process, and all tests here share one.
    static SIDE: LazyLock<Mutex<Bare>> =
        LazyLock::new(|| Mutex::new(Bare::start(&crate::scenarios::all()[0])));

    fn run(source: &str) -> Option<String> {
        let mut side = SIDE.lock().unwrap_or_else(PoisonError::into_inner);
        side.run(&source.into())
    }

    #[test]
    #[should_panic(expected = "the program did not run to its end")]
    fn a_program_that_throws_is_not_taken_for_one_without_a_result() {
        run("throw 1; export default undefined");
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
