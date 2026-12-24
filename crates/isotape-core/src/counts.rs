//! The dear steps of a run. V8 is asked for each of them only here, so none goes uncounted: `clippy.toml`
//! refuses its functions everywhere else in this crate. `tests/counts.rs` holds the numbers. Waking a
//! program for its answers is no step of V8's, and is counted where it is done.

#![allow(clippy::disallowed_methods, reason = "this is the one place")]

use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

/// Of the whole process, since it started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Each is made from a startup snapshot: V8's own, or a state.
    pub isolates: u32,
    pub isolates_from_a_state: u32,
    /// The same goes for these.
    pub contexts: u32,
    pub contexts_from_a_state: u32,
    /// Source texts of ours and of programs. What a program compiles by itself, as with `eval`, is not in it.
    pub compiles: u32,
    /// How often a program that goes on was handed answers of host functions. It is woken once each time,
    /// for one answer as for many.
    pub answers_handed: u32,
    /// `Uint8Array`s of 64 KiB or more that were copied out of a message. One that is nearly all of its
    /// message is not, if the program's limit has room for it: see [`Input::in_place`](crate::Input::in_place).
    pub long_copies: u32,
}

static ISOLATES: AtomicU32 = AtomicU32::new(0);
static ISOLATES_FROM_A_STATE: AtomicU32 = AtomicU32::new(0);
static CONTEXTS: AtomicU32 = AtomicU32::new(0);
static CONTEXTS_FROM_A_STATE: AtomicU32 = AtomicU32::new(0);
static COMPILES: AtomicU32 = AtomicU32::new(0);
static ANSWERS_HANDED: AtomicU32 = AtomicU32::new(0);
static LONG_COPIES: AtomicU32 = AtomicU32::new(0);

/// For tests.
pub fn counts() -> Counts {
    Counts {
        isolates: ISOLATES.load(Relaxed),
        isolates_from_a_state: ISOLATES_FROM_A_STATE.load(Relaxed),
        contexts: CONTEXTS.load(Relaxed),
        contexts_from_a_state: CONTEXTS_FROM_A_STATE.load(Relaxed),
        compiles: COMPILES.load(Relaxed),
        answers_handed: ANSWERS_HANDED.load(Relaxed),
        long_copies: LONG_COPIES.load(Relaxed),
    }
}

pub(crate) fn long_copy() {
    LONG_COPIES.fetch_add(1, Relaxed);
}

pub(crate) fn answers_are_handed() {
    ANSWERS_HANDED.fetch_add(1, Relaxed);
}

pub(crate) fn isolate(params: v8::CreateParams) -> v8::OwnedIsolate {
    ISOLATES.fetch_add(1, Relaxed);
    v8::Isolate::new(params)
}

/// `params` have the state in them.
pub(crate) fn isolate_from_a_state(params: v8::CreateParams) -> v8::OwnedIsolate {
    ISOLATES_FROM_A_STATE.fetch_add(1, Relaxed);
    isolate(params)
}

/// One whose state can be stored.
pub(crate) fn snapshot_creator(
    references: std::borrow::Cow<'static, [v8::ExternalReference]>,
    params: v8::CreateParams,
) -> v8::OwnedIsolate {
    ISOLATES.fetch_add(1, Relaxed);
    v8::Isolate::snapshot_creator(Some(references), Some(params))
}

pub(crate) fn context<'s>(scope: &v8::PinScope<'s, '_, ()>) -> v8::Local<'s, v8::Context> {
    CONTEXTS.fetch_add(1, Relaxed);
    v8::Context::new(scope, Default::default())
}

/// `None` if the isolate was not made from a state.
pub(crate) fn context_from_a_state<'s>(
    scope: &v8::PinScope<'s, '_, ()>,
) -> Option<v8::Local<'s, v8::Context>> {
    CONTEXTS.fetch_add(1, Relaxed);
    CONTEXTS_FROM_A_STATE.fetch_add(1, Relaxed);
    v8::Context::from_snapshot(scope, 0, Default::default())
}

pub(crate) fn script<'s>(
    scope: &v8::PinScope<'s, '_>,
    source: v8::Local<v8::String>,
    origin: &v8::ScriptOrigin,
) -> Option<v8::Local<'s, v8::Script>> {
    COMPILES.fetch_add(1, Relaxed);
    v8::Script::compile(scope, source, Some(origin))
}

pub(crate) fn module<'s>(
    scope: &v8::PinScope<'s, '_>,
    source: &mut v8::script_compiler::Source,
) -> Option<v8::Local<'s, v8::Module>> {
    COMPILES.fetch_add(1, Relaxed);
    v8::script_compiler::compile_module(scope, source)
}
