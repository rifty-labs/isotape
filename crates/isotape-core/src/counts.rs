//! The dear steps of a run. V8 is asked for each of them only here, so none goes uncounted: `clippy.toml`
//! refuses its functions everywhere else in this crate. `tests/counts.rs` holds the numbers. Waking a
//! program for its answers is no step of V8's, and is counted where it is done.

#![allow(clippy::disallowed_methods, reason = "this is the one place")]

use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

use crate::{addresses, isolate};

/// Of the whole process, since it started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Each is made from a startup snapshot: V8's own, or a state.
    pub isolates: u32,
    pub isolates_from_a_state: u32,
    /// Those that were made before there was a run for them, see [`keep_a_spare`](crate::keep_a_spare). The others were
    /// made on the way of a run, between [`start`](crate::start) and the first line of its program, but for a few empty ones
    /// that make V8 give back memory.
    pub isolates_ahead: u32,
    /// The same goes for these.
    pub contexts: u32,
    pub contexts_from_a_state: u32,
    pub contexts_ahead: u32,
    /// Isolates made ahead that went without a run: work for nothing.
    pub spares_dropped: u32,
    /// How often the thread of a run gave back what `malloc` had kept for it, before another run could come. Not those that
    /// had nothing to do for a while.
    pub caches_emptied: u32,
    /// Source texts of ours and of programs. What a program compiles by itself, as with `eval`, is not in it.
    pub compiles: u32,
    /// Texts taken from what an earlier run compiled, instead of compiling them.
    pub forms_used: u32,
    /// Those V8 did not take. Each is in `compiles` too.
    pub forms_refused: u32,
    pub forms_made: u32,
    /// The same three for the scripts of ours, the one that opens `WebAssembly` and the one around `JSON.parse` and
    /// `JSON.stringify`: no work of any program is in these. Of the second, the first function that an isolate needs takes the
    /// form. For the other V8 still has the script in that isolate, and it is counted like the first, or like one that was taken.
    pub own_forms_used: u32,
    pub own_forms_refused: u32,
    pub own_forms_made: u32,
    /// How often a program that goes on was handed answers of host functions. It is woken once each time,
    /// for one answer as for many.
    pub answers_handed: u32,
    /// `Uint8Array`s of 64 KiB or more that were copied out of a message or out of a
    /// [`BytesFile`](crate::BytesFile). One that is nearly all of its message is not: see
    /// [`Input::in_place`](crate::Input::in_place).
    pub long_copies: u32,
    /// How often a run waited for memory that nobody needed any more, until its time for that was up, and was sent
    /// away. V8 asks nobody then, it is only late.
    pub waits_in_vain: u32,
    /// How often a program began to wait for room for machine code, or for its turn to take some: see `wait_for_room` in
    /// `code.rs`.
    pub waits_for_code: u32,
    /// How often a program began to wait until it could take far more than its share, to stop in: see `to_stop.rs`.
    pub waits_to_stop: u32,
    /// Objects of programs that were read without asking V8 for their names: others made like them had been read before.
    pub known_names: u32,
    /// How often a program began to collect its garbage because isotape asked it to, since those of its tenant held much together.
    /// V8 goes through the heap at least twice for that.
    pub collected_when_asked: u32,
    /// Objects of a message made in one call into V8. Any other takes one call, and two for each property.
    pub objects_at_once: u32,
    /// How often V8 was asked what is on the heap of a program: when the program begins, before it sleeps, and after each
    /// collection of garbage. V8 gives up the place where it puts the next small objects for that, and has to find one again.
    /// None without the feature `ptrcomp`.
    pub heaps_counted: u32,
}

static ISOLATES: AtomicU32 = AtomicU32::new(0);
static ISOLATES_FROM_A_STATE: AtomicU32 = AtomicU32::new(0);
static ISOLATES_AHEAD: AtomicU32 = AtomicU32::new(0);
static CONTEXTS: AtomicU32 = AtomicU32::new(0);
static CONTEXTS_FROM_A_STATE: AtomicU32 = AtomicU32::new(0);
static CONTEXTS_AHEAD: AtomicU32 = AtomicU32::new(0);
static SPARES_DROPPED: AtomicU32 = AtomicU32::new(0);
static CACHES_EMPTIED: AtomicU32 = AtomicU32::new(0);
static COMPILES: AtomicU32 = AtomicU32::new(0);
static FORMS_USED: AtomicU32 = AtomicU32::new(0);
static FORMS_REFUSED: AtomicU32 = AtomicU32::new(0);
static FORMS_MADE: AtomicU32 = AtomicU32::new(0);
static OWN_FORMS_USED: AtomicU32 = AtomicU32::new(0);
static OWN_FORMS_REFUSED: AtomicU32 = AtomicU32::new(0);
static OWN_FORMS_MADE: AtomicU32 = AtomicU32::new(0);
static ANSWERS_HANDED: AtomicU32 = AtomicU32::new(0);
static LONG_COPIES: AtomicU32 = AtomicU32::new(0);
static WAITS_IN_VAIN: AtomicU32 = AtomicU32::new(0);
static WAITS_FOR_CODE: AtomicU32 = AtomicU32::new(0);
static WAITS_TO_STOP: AtomicU32 = AtomicU32::new(0);
static KNOWN_NAMES: AtomicU32 = AtomicU32::new(0);
static COLLECTED_WHEN_ASKED: AtomicU32 = AtomicU32::new(0);
static OBJECTS_AT_ONCE: AtomicU32 = AtomicU32::new(0);
static HEAPS_COUNTED: AtomicU32 = AtomicU32::new(0);

/// For tests.
pub fn counts() -> Counts {
    Counts {
        isolates: ISOLATES.load(Relaxed),
        isolates_from_a_state: ISOLATES_FROM_A_STATE.load(Relaxed),
        isolates_ahead: ISOLATES_AHEAD.load(Relaxed),
        contexts: CONTEXTS.load(Relaxed),
        contexts_from_a_state: CONTEXTS_FROM_A_STATE.load(Relaxed),
        contexts_ahead: CONTEXTS_AHEAD.load(Relaxed),
        spares_dropped: SPARES_DROPPED.load(Relaxed),
        caches_emptied: CACHES_EMPTIED.load(Relaxed),
        compiles: COMPILES.load(Relaxed),
        forms_used: FORMS_USED.load(Relaxed),
        forms_refused: FORMS_REFUSED.load(Relaxed),
        forms_made: FORMS_MADE.load(Relaxed),
        own_forms_used: OWN_FORMS_USED.load(Relaxed),
        own_forms_refused: OWN_FORMS_REFUSED.load(Relaxed),
        own_forms_made: OWN_FORMS_MADE.load(Relaxed),
        answers_handed: ANSWERS_HANDED.load(Relaxed),
        long_copies: LONG_COPIES.load(Relaxed),
        waits_in_vain: WAITS_IN_VAIN.load(Relaxed),
        waits_for_code: WAITS_FOR_CODE.load(Relaxed),
        waits_to_stop: WAITS_TO_STOP.load(Relaxed),
        known_names: KNOWN_NAMES.load(Relaxed),
        collected_when_asked: COLLECTED_WHEN_ASKED.load(Relaxed),
        objects_at_once: OBJECTS_AT_ONCE.load(Relaxed),
        heaps_counted: HEAPS_COUNTED.load(Relaxed),
    }
}

pub(crate) fn collects_when_asked() {
    COLLECTED_WHEN_ASKED.fetch_add(1, Relaxed);
}

pub(crate) fn long_copy() {
    LONG_COPIES.fetch_add(1, Relaxed);
}

pub(crate) fn waited_in_vain() {
    WAITS_IN_VAIN.fetch_add(1, Relaxed);
}

pub(crate) fn waits_for_code() {
    WAITS_FOR_CODE.fetch_add(1, Relaxed);
}

pub(crate) fn waits_to_stop() {
    WAITS_TO_STOP.fetch_add(1, Relaxed);
}

pub(crate) fn objects_at_once(count: u32) {
    OBJECTS_AT_ONCE.fetch_add(count, Relaxed);
}

pub(crate) fn heap_counted() {
    HEAPS_COUNTED.fetch_add(1, Relaxed);
}

pub(crate) fn spare_dropped() {
    SPARES_DROPPED.fetch_add(1, Relaxed);
}

pub(crate) fn known_names(objects: u32) {
    KNOWN_NAMES.fetch_add(objects, Relaxed);
}

pub(crate) fn cache_emptied() {
    CACHES_EMPTIED.fetch_add(1, Relaxed);
}

pub(crate) fn answers_are_handed() {
    ANSWERS_HANDED.fetch_add(1, Relaxed);
}

pub(crate) fn isolate(params: v8::CreateParams) -> v8::OwnedIsolate {
    ISOLATES.fetch_add(1, Relaxed);
    isolate::made(|| v8::Isolate::new(with_all_room_for_code(params)))
}

/// `params` have the state in them.
pub(crate) fn isolate_from_a_state(params: v8::CreateParams) -> v8::OwnedIsolate {
    ISOLATES_FROM_A_STATE.fetch_add(1, Relaxed);
    isolate(params)
}

/// One that no run waits for.
pub(crate) fn isolate_ahead(params: v8::CreateParams) -> v8::OwnedIsolate {
    ISOLATES_AHEAD.fetch_add(1, Relaxed);
    isolate(params)
}

/// The same. `params` have the state in them.
pub(crate) fn isolate_ahead_from_a_state(params: v8::CreateParams) -> v8::OwnedIsolate {
    ISOLATES_AHEAD.fetch_add(1, Relaxed);
    isolate_from_a_state(params)
}

/// One whose state can be stored.
pub(crate) fn snapshot_creator(
    references: std::borrow::Cow<'static, [v8::ExternalReference]>,
    params: v8::CreateParams,
) -> v8::OwnedIsolate {
    ISOLATES.fetch_add(1, Relaxed);
    let params = with_all_room_for_code(params);
    isolate::made(|| v8::Isolate::snapshot_creator(Some(references), Some(params)))
}

/// V8 reserves the room for the machine code of all programs with the first isolate of the process, as much as that one
/// asks for, and never more. So each asks for all there can be, however small its heap is: `heap_limits` asks for as much as
/// the heap has. 0 is V8's word for all.
fn with_all_room_for_code(params: v8::CreateParams) -> v8::CreateParams {
    params.set_code_range_size_in_bytes(0)
}

pub(crate) fn context<'s>(scope: &v8::PinScope<'s, '_, ()>) -> v8::Local<'s, v8::Context> {
    CONTEXTS.fetch_add(1, Relaxed);
    v8::Context::new(scope, Default::default())
}

pub(crate) fn context_ahead<'s>(scope: &v8::PinScope<'s, '_, ()>) -> v8::Local<'s, v8::Context> {
    CONTEXTS_AHEAD.fetch_add(1, Relaxed);
    context(scope)
}

/// In an isolate that no run waits for.
pub(crate) fn context_ahead_from_a_state<'s>(
    scope: &v8::PinScope<'s, '_, ()>,
) -> Option<v8::Local<'s, v8::Context>> {
    CONTEXTS_AHEAD.fetch_add(1, Relaxed);
    context_from_a_state(scope)
}

/// `None` if the isolate was not made from a state.
pub(crate) fn context_from_a_state<'s>(
    scope: &v8::PinScope<'s, '_, ()>,
) -> Option<v8::Local<'s, v8::Context>> {
    CONTEXTS.fetch_add(1, Relaxed);
    CONTEXTS_FROM_A_STATE.fetch_add(1, Relaxed);
    addresses::refuses_nobody(|| v8::Context::from_snapshot(scope, 0, Default::default()))
}

#[cfg(test)]
pub(crate) fn script<'s>(
    scope: &v8::PinScope<'s, '_>,
    source: v8::Local<v8::String>,
    origin: &v8::ScriptOrigin,
) -> Option<v8::Local<'s, v8::Script>> {
    COMPILES.fetch_add(1, Relaxed);
    v8::Script::compile(scope, source, Some(origin))
}

/// One whose form can be made, or that has none yet.
pub(crate) fn unbound_script<'s>(
    scope: &v8::PinScope<'s, '_>,
    source: &mut v8::script_compiler::Source,
) -> Option<v8::Local<'s, v8::UnboundScript>> {
    COMPILES.fetch_add(1, Relaxed);
    let options = v8::script_compiler::CompileOptions::NoCompileOptions;
    let reason = v8::script_compiler::NoCacheReason::NoReason;
    v8::script_compiler::compile_unbound_script(scope, source, options, reason)
}

/// The same as [`module_from_a_form`] for a script of ours.
pub(crate) fn script_from_a_form<'s>(
    scope: &v8::PinScope<'s, '_>,
    source: &mut v8::script_compiler::Source,
) -> Option<v8::Local<'s, v8::UnboundScript>> {
    let options = v8::script_compiler::CompileOptions::ConsumeCodeCache;
    let reason = v8::script_compiler::NoCacheReason::NoReason;
    let script = v8::script_compiler::compile_unbound_script(scope, source, options, reason);
    is_taken(source, &OWN_FORMS_USED, &OWN_FORMS_REFUSED);
    script
}

pub(crate) fn module<'s>(
    scope: &v8::PinScope<'s, '_>,
    source: &mut v8::script_compiler::Source,
) -> Option<v8::Local<'s, v8::Module>> {
    COMPILES.fetch_add(1, Relaxed);
    v8::script_compiler::compile_module(scope, source)
}

/// `source` has the form that an earlier run compiled. Also gives whether V8 took it; if not, it has compiled
/// the text as always.
pub(crate) fn module_from_a_form<'s>(
    scope: &v8::PinScope<'s, '_>,
    source: &mut v8::script_compiler::Source,
) -> (Option<v8::Local<'s, v8::Module>>, bool) {
    let options = v8::script_compiler::CompileOptions::ConsumeCodeCache;
    let reason = v8::script_compiler::NoCacheReason::NoReason;
    let module = v8::script_compiler::compile_module2(scope, source, options, reason);
    let is_taken = is_taken(source, &FORMS_USED, &FORMS_REFUSED);
    (module, is_taken)
}

/// Whether V8 took the form that `source` has.
fn is_taken(source: &v8::script_compiler::Source, used: &AtomicU32, refused: &AtomicU32) -> bool {
    let is_taken = source
        .get_cached_data()
        .is_some_and(|form| !form.rejected());
    match is_taken {
        true => used.fetch_add(1, Relaxed),
        false => {
            refused.fetch_add(1, Relaxed);
            COMPILES.fetch_add(1, Relaxed)
        }
    };
    is_taken
}

/// What V8 has compiled of a script of ours until now.
pub(crate) fn script_form(
    script: &v8::UnboundScript,
) -> Option<v8::UniqueRef<v8::CachedData<'static>>> {
    script.create_code_cache()
}

/// It is there for the other isolates.
pub(crate) fn own_form_made() {
    OWN_FORMS_MADE.fetch_add(1, Relaxed);
}

/// What V8 has compiled of the module of `script` until now.
pub(crate) fn form(
    script: &v8::UnboundModuleScript,
) -> Option<v8::UniqueRef<v8::CachedData<'static>>> {
    FORMS_MADE.fetch_add(1, Relaxed);
    script.create_code_cache()
}
