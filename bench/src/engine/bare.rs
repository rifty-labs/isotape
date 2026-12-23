//! The baseline: the least code around the `v8` crate that gives the same results. V8 is set
//! up as `isotape-core` sets it up, because V8's own settings are part of the work: the flags,
//! the platform, the sizes of the heap. Everything else isotape does is what we measure.

use std::ffi::c_void;
use std::sync::OnceLock;
use std::time::Instant;

use super::Side;
use crate::scenarios::{Program, Scenario};
use crate::sys::SharedBytes;

pub struct Bare {
    limits: isotape_core::Limits,
    has_clock: bool,
    snapshot: Option<&'static [u8]>,
}

/// For [`now`], which V8 calls without a pointer to `Bare`.
static STARTED: OnceLock<Instant> = OnceLock::new();
static SHARED: OnceLock<Vec<SharedBytes>> = OnceLock::new();

impl Side for Bare {
    const FLAGS: &'static [&'static str] = isotape_core::V8_FLAGS;

    type Program = Program;

    fn start(scenario: &Scenario) -> Self {
        Self::with_flags(scenario, Self::FLAGS)
    }

    fn program(&self, _: &Scenario, program: &Program) -> Program {
        program.clone()
    }

    fn run(&mut self, program: &Program) -> Option<String> {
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
        if self.has_clock {
            install_clock(scope);
        }
        if let Some(shared) = SHARED.get() {
            install_shared(scope, &shared[..program.shared as usize]);
        }

        let source = v8::String::new(scope, &program.source).expect("the source fits a string");
        let script = v8::Script::compile(scope, source, None).expect("the program compiles");
        let value = script.run(scope).expect("the program runs");
        if value.is_undefined() {
            return None;
        }
        let json = v8::json::stringify(scope, value).expect("the result can be JSON");
        Some(json.to_rust_string_lossy(scope))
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

    fn program(&self, scenario: &Scenario, program: &Program) -> Program {
        self.0.program(scenario, program)
    }

    fn run(&mut self, program: &Program) -> Option<String> {
        self.0.run(program)
    }
}

impl Bare {
    fn with_flags(scenario: &Scenario, flags: &[&str]) -> Self {
        for flag in flags {
            v8::V8::set_flags_from_string(flag);
        }
        let platform = v8::new_default_platform(0, false).make_shared();
        v8::V8::initialize_platform(platform);
        v8::V8::initialize();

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
    set_global(scope, "performance", performance.into());
}

fn set_global(scope: &mut v8::PinScope<'_, '_>, name: &str, value: v8::Local<v8::Value>) {
    let key = v8::String::new(scope, name).expect("a short string");
    let global = scope.get_current_context().global(scope);
    global.set(scope, key.into(), value);
}

fn now(
    _: &mut v8::PinScope<'_, '_>,
    _: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    let started = STARTED.get().expect("set at the start");
    result.set_double(started.elapsed().as_secs_f64() * 1000.0);
}

fn install_shared(scope: &mut v8::PinScope<'_, '_>, shared: &[SharedBytes]) {
    let arrays = v8::Array::new(scope, 0);
    for (index, bytes) in shared.iter().enumerate() {
        let array = map(scope, bytes);
        arrays.set_index(scope, index as u32, array.into());
    }
    set_global(scope, "shared", arrays.into());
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
    use super::*;

    #[test]
    #[should_panic(expected = "the program runs")]
    fn a_program_that_throws_is_not_taken_for_one_without_a_result() {
        let scenario = &crate::scenarios::all()[0];
        Bare::start(scenario).run(&Program {
            source: "throw 1".into(),
            ..scenario.program.clone()
        });
    }
}
