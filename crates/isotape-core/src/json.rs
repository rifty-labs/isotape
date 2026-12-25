//! `JSON.parse` and `JSON.stringify` of a program: V8's own, each behind a function of ours.
//!
//! V8 looks whether it has to stop a program where a function of JavaScript begins, and in a loop only when the
//! function around it has used up its budget. Once it has optimized a loop it may not look there at all, and these two
//! can keep it busy for as long as the loop runs. So an ordinary program that works through a list would run on after its
//! limit until its thread is lost. With a function of JavaScript around them V8 looks at each call.
//!
//! - V8 must not copy the function into the loop, or the look is gone. It does not do that with a long one,
//!   see [`SOURCE`].
//! - V8's own must not get into the hands of a program. They are strict, so neither `caller` nor the frames of a stack trace
//!   give them away. Ours are strict too, and use nothing that a program can replace.
//!
//! Each is made when a program first asks for it, as the other globals are, or ahead by [`make`].

use std::sync::OnceLock;

use v8::MapFnTo;
use v8::script_compiler::Source;

use crate::counts;

macro_rules! ten {
    ($($text:tt)*) => {
        concat!(
            $($text)*, $($text)*, $($text)*, $($text)*, $($text)*,
            $($text)*, $($text)*, $($text)*, $($text)*, $($text)*
        )
    };
}

const NAMES: [&str; 2] = ["parse", "stringify"];

/// Gives a function that takes one of V8's own and returns ours for it, under its name. Methods, because those have no
/// `prototype`, and `new` refuses them as it refuses V8's own.
///
/// The lists are never made. They make the functions longer than what V8 copies into others: that is at most 100 bytes of
/// bytecode in Maglev (`max_maglev_inlined_bytecode_size`) and 460 in Turbofan (`max_inlined_bytecode_size`), and these
/// have more than 900.
const SOURCE: &str = concat!(
    r#"((original) => {
  "use strict";
  let n = 0;
  return {
    parse(text, reviver) {
      // V8's own. This function is so long that V8 does not copy it, and looks for a stop when it is called.
      if (n !== 0) n = ["#,
    ten!(ten!("n,")),
    r#"];
      return original(text, reviver);
    },
    stringify(value, replacer, space) {
      // V8's own. This function is so long that V8 does not copy it, and looks for a stop when it is called.
      if (n !== 0) n = ["#,
    ten!(ten!("n,")),
    r#"];
      return original(value, replacer, space);
    },
  };
})"#
);

/// What a stack trace calls it. [`guest_error`](crate::guest_error) leaves such lines out.
pub(crate) const SCRIPT: &str = "isotape/JSON";

/// What V8 has compiled of [`SOURCE`], once for the process: in [`warm_up`](crate::warm_up), or else with the first isolate
/// that is made ahead without a state. Until it is there, or if V8 does not take it, each isolate compiles the text, and
/// nothing else is different.
///
/// **V8 trusts what is in it.** It compares its own version and flags, the length of the text and the like, and then takes
/// the bytes for code. Whoever could choose them would own the process. So:
///
/// - [`make_form`] is the only one who writes it: from our text, in an isolate in which no program has run. A program
///   in another isolate beside it could change the bytes only after it has broken out of its isolate, and then it has the
///   process anyway.
/// - It is written once and never again. It does not come out of a file or a message, and does not leave the process.
/// - The programs of all tenants read the same bytes. They are ordinary memory of the process, held here until it ends and
///   not on the heap of any isolate. V8 gets them for reading and copies what it needs to the heap of the isolate that asks.
///   No value of a program refers to them.
static FORM: OnceLock<Vec<u8>> = OnceLock::new();

/// Makes [`FORM`], if there is none. Only for an isolate in which no program has run, and no setup: a state brings what its
/// setup has left.
pub(crate) fn make_form(scope: &mut v8::PinScope<'_, '_>) -> Option<()> {
    if FORM.get().is_some() {
        return Some(());
    }
    let script = compile(scope)?;
    let wrap = script.bind_to_current_context(scope).run(scope)?;
    // Only what was called has been compiled.
    let original = json(scope)?.get(scope, v8::String::new(scope, NAMES[0])?.into())?;
    let wrap = wrap.try_cast::<v8::Function>().ok()?;
    let undefined = v8::undefined(scope).into();
    let ours = wrap.call(scope, undefined, &[original])?.cast();
    for name in NAMES {
        let ours = function(scope, ours, name)?;
        call(scope, ours)?;
    }
    let form = counts::script_form(&script)?;
    // Another isolate may have been faster.
    let _ = FORM.set(form.to_vec());
    counts::own_form_made();
    Some(())
}

fn compile<'s>(scope: &mut v8::PinScope<'s, '_>) -> Option<v8::Local<'s, v8::UnboundScript>> {
    let text = v8::String::new(scope, SOURCE)?;
    let name = v8::String::new(scope, SCRIPT)?.into();
    let origin =
        v8::ScriptOrigin::new(scope, name, 0, 0, false, 0, None, false, false, false, None);
    match FORM.get() {
        Some(form) => {
            let form = v8::CachedData::new(form);
            let mut source = Source::new_with_cached_data(text, Some(&origin), form);
            counts::script_from_a_form(scope, &mut source)
        }
        None => counts::unbound_script(scope, &mut Source::new(text, Some(&origin))),
    }
}

fn function<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    of: v8::Local<v8::Object>,
    name: &str,
) -> Option<v8::Local<'s, v8::Function>> {
    let name = v8::String::new(scope, name)?;
    of.get(scope, name.into())?.try_cast().ok()
}

/// Any call will do to have it compiled.
fn call(scope: &mut v8::PinScope<'_, '_>, function: v8::Local<v8::Function>) -> Option<()> {
    let undefined = v8::undefined(scope).into();
    let zero = v8::Integer::new(scope, 0).into();
    function.call(scope, undefined, &[zero]).map(|_| ())
}

/// Puts ours in the place of V8's own, before any code of a program or a setup. Runs no JavaScript.
pub(crate) fn install(scope: &mut v8::PinScope<'_, '_>) -> Option<()> {
    let json = json(scope)?;
    for name in NAMES {
        let name = v8::String::new(scope, name)?;
        // V8 keeps it where only `first_use` finds it.
        let original = json.get(scope, name.into())?;
        json.set_lazy_data_property_with_data(
            scope,
            name.into(),
            first_use,
            original,
            v8::PropertyAttribute::DONT_ENUM,
            v8::SideEffectType::HasSideEffect,
            v8::SideEffectType::HasSideEffect,
        )?;
    }
    Some(())
}

/// Makes both now, and has V8 compile them, so that no run has to: for a state, and for an isolate made ahead.
pub(crate) fn make(scope: &mut v8::PinScope<'_, '_>) -> Option<()> {
    let json = json(scope)?;
    for name in NAMES {
        let ours = function(scope, json, name)?;
        call(scope, ours)?;
    }
    Some(())
}

fn json<'s>(scope: &mut v8::PinScope<'s, '_>) -> Option<v8::Local<'s, v8::Object>> {
    let name = v8::String::new(scope, "JSON")?;
    let global = scope.get_current_context().global(scope);
    global.get(scope, name.into())?.try_cast().ok()
}

/// V8 calls it once for each and keeps the value.
fn first_use(
    scope: &mut v8::PinScope<'_, '_>,
    name: v8::Local<v8::Name>,
    args: v8::PropertyCallbackArguments,
    mut result: v8::ReturnValue<v8::Value>,
) {
    // `None` has left an exception, such as that of a full stack. V8 throws it on, and asks again next time.
    if let Some(ours) = wrap(scope, name, args.data()) {
        result.set(ours);
    }
}

fn wrap<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    name: v8::Local<v8::Name>,
    original: v8::Local<v8::Value>,
) -> Option<v8::Local<'s, v8::Value>> {
    let script = compile(scope)?.bind_to_current_context(scope);
    let wrap = script.run(scope)?.try_cast::<v8::Function>().ok()?;
    let undefined = v8::undefined(scope).into();
    let ours = wrap.call(scope, undefined, &[original])?;
    ours.cast::<v8::Object>().get(scope, name.into())
}

/// For a state: see [`external_references`](crate::ops::external_references).
pub(crate) fn external_reference() -> v8::ExternalReference {
    let first_use: v8::AccessorNameGetterCallback = first_use.map_fn_to();
    v8::ExternalReference {
        pointer: first_use as *mut _,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::ffi::c_void;

    use super::*;
    use crate::run::tests::{is_alone, is_alone_with_flag};

    thread_local! {
        static ROUND: Cell<u32> = const { Cell::new(0) };
        static ASKED: Cell<Option<u32>> = const { Cell::new(None) };
        static LOOKS: Cell<u32> = const { Cell::new(0) };
        static LONGEST: Cell<u32> = const { Cell::new(0) };
    }
    const ROUNDS: u32 = 200_000;

    /// V8 calls it when it looks.
    unsafe extern "C" fn looked(_: v8::UnsafeRawIsolatePtr, _: *mut c_void) {
        let asked = ASKED.take().expect("asked once at a time");
        LONGEST.set(LONGEST.get().max(ROUND.get() - asked));
        LOOKS.set(LOOKS.get() + 1);
    }

    /// Begins a round.
    fn tick(
        scope: &mut v8::PinScope<'_, '_>,
        _: v8::FunctionCallbackArguments,
        _: v8::ReturnValue,
    ) {
        ROUND.set(ROUND.get() + 1);
        if ROUND.get() == ROUNDS {
            scope.terminate_execution();
        } else if ASKED.get().is_none() {
            ASKED.set(Some(ROUND.get()));
            let handle = scope.thread_safe_handle();
            handle.request_interrupt(looked, std::ptr::null_mut());
        }
    }

    fn in_context<R>(
        prepare: impl FnOnce(&mut v8::PinScope<'_, '_>) -> Option<()>,
        body: impl FnOnce(&mut v8::PinScope<'_, '_>) -> R,
    ) -> R {
        let isolate = &mut counts::isolate(v8::CreateParams::default());
        v8::scope!(let scope, isolate);
        let context = counts::context(scope);
        let scope = &mut v8::ContextScope::new(scope, context);
        let name = v8::String::new(scope, "tick").unwrap();
        let function = v8::Function::new(scope, tick).unwrap();
        context
            .global(scope)
            .set(scope, name.into(), function.into());
        prepare(scope).unwrap();
        body(scope)
    }

    /// The text of what `source` gives, or of what it throws.
    fn evaluate(scope: &mut v8::PinScope<'_, '_>, source: &str) -> String {
        let source = v8::String::new(scope, source).unwrap();
        let name = v8::String::new(scope, "program").unwrap().into();
        let origin =
            v8::ScriptOrigin::new(scope, name, 0, 0, false, 0, None, false, false, false, None);
        v8::tc_scope!(let caught, scope);
        let result = counts::script(caught, source, &origin).and_then(|script| script.run(caught));
        match (result, caught.exception()) {
            _ if caught.has_terminated() => "stopped".into(),
            (Some(result), _) => result.to_rust_string_lossy(caught),
            (None, Some(error)) => format!("throws {}", error.to_rust_string_lossy(caught)),
            (None, None) => unreachable!("it throws or is stopped"),
        }
    }

    /// How often V8 looked in [`ROUNDS`] rounds of this loop, and the most rounds between two looks.
    fn looks(
        prepare: impl FnOnce(&mut v8::PinScope<'_, '_>) -> Option<()>,
        body: &str,
        hot: u32,
        more: usize,
    ) -> (u32, u32) {
        ROUND.set(0);
        ASKED.set(None);
        LOOKS.set(0);
        LONGEST.set(0);
        // `more` makes the function around the loop longer, and `hot` has V8 optimize it before the long loop.
        let source = format!(
            "const never = [0];
             function work(times) {{
                 if (never[0]) {{ {} }}
                 for (let i = 0; i < times; i++) {{ tick(); {body}; }}
             }}
             for (let i = 0; i < {hot}; i++) work(1);
             work(1e9);",
            "never[0] = 5;".repeat(more)
        );
        let ended = in_context(prepare, |scope| evaluate(scope, &source));
        assert_eq!(ended, "stopped", "{body}");
        let open = ASKED.get().map_or(0, |asked| ROUND.get() - asked);
        (LOOKS.get(), LONGEST.get().max(open))
    }

    /// If this fails after an update of V8, it copies our functions into the loop: `SOURCE` has to make them longer. Then
    /// an ordinary program does not hear that its time is up, and in `'shared-process'` that costs its neighbours their runs.
    #[test]
    fn v8_looks_for_a_stop_at_each_call() {
        if !is_alone("json::tests::v8_looks_for_a_stop_at_each_call") {
            return;
        }
        let calls = [
            "JSON.parse('1')",
            "JSON.stringify(1)",
            "['1'].map(JSON.parse)",
            // Whatever the program does to `JSON` before the first use.
            "Object.freeze(JSON).parse('1')",
            "Object.getOwnPropertyDescriptor(JSON, 'stringify').value(1)",
            "(globalThis.own ??= [JSON.parse, globalThis.JSON = {}])[0]('1')",
        ];
        // At last from what V8 compiled for the whole process, as in a worker.
        for (call, has_form) in calls.into_iter().zip([false; 6]).chain([(calls[0], true)]) {
            if has_form {
                in_context(|_| Some(()), make_form).unwrap();
            }
            for (hot, more) in [
                (0, 0),
                (0, 1000),
                (600, 0),
                (600, 1000),
                (2000, 0),
                (2000, 5000),
            ] {
                let what = format!("{call}, {hot} calls before, {more} more statements");
                let all = (ROUNDS - 1, 0);
                assert_eq!(looks(install, call, hot, more), all, "{what}");
                let ahead =
                    |scope: &mut v8::PinScope<'_, '_>| install(scope).and_then(|()| make(scope));
                assert_eq!(looks(ahead, call, hot, more), all, "{what}, made ahead");
            }
        }
        let counts = counts::counts();
        assert_eq!((counts.own_forms_made, counts.own_forms_refused), (1, 0));
        assert!(counts.own_forms_used > 0);
        // And this can tell: V8's own do not look by themselves.
        let (_, longest) = looks(|_| Some(()), "JSON.parse('1')", 0, 1000);
        assert!(longest > 1000, "{longest}");
    }

    /// The test above would be red: here V8 is told to copy functions as long as ours.
    #[test]
    fn the_count_of_looks_tells_when_v8_copies_our_functions() {
        let name = "json::tests::the_count_of_looks_tells_when_v8_copies_our_functions";
        let flags = "--max-inlined-bytecode-size=2000 --max-maglev-inlined-bytecode-size=2000 \
             --max-maglev-inlined-bytecode-size-cumulative=4000";
        if !is_alone_with_flag(name, flags) {
            return;
        }
        for call in ["JSON.parse('1')", "JSON.stringify(1)"] {
            for (hot, more) in [(0, 0), (600, 0), (2000, 1000)] {
                let (_, longest) = looks(install, call, hot, more);
                assert!(longest > 1000, "{call}, {hot}, {more}: {longest}");
            }
        }
    }

    /// Else a run would do it at its first call, and no count of ours would tell.
    #[test]
    fn what_is_made_before_a_run_is_compiled_to_the_last_function() {
        if !is_alone("json::tests::what_is_made_before_a_run_is_compiled_to_the_last_function") {
            return;
        }
        let bytecode = |scope: &mut v8::PinScope<'_, '_>| {
            let statistics = scope.get_heap_code_and_metadata_statistics().unwrap();
            statistics.bytecode_and_metadata_size()
        };
        let compiled_at_the_first_call = |scope: &mut v8::PinScope<'_, '_>| {
            let json = json(scope).unwrap();
            let ours = NAMES.map(|name| function(scope, json, name).unwrap());
            let before = bytecode(scope);
            for ours in ours {
                call(scope, ours).unwrap();
            }
            bytecode(scope) - before
        };
        // Without a form, and nothing made ahead: more than both functions have in bytecode.
        let of_both = in_context(install, compiled_at_the_first_call);
        assert!(of_both > 1800, "{of_both}");
        let ahead = |scope: &mut v8::PinScope<'_, '_>| install(scope).and_then(|()| make(scope));
        assert_eq!(in_context(ahead, compiled_at_the_first_call), 0);
        in_context(|_| Some(()), make_form).unwrap();
        assert_eq!(in_context(install, compiled_at_the_first_call), 0);
    }

    #[test]
    fn a_form_that_v8_refuses_costs_a_compile_and_no_run() {
        if !is_alone("json::tests::a_form_that_v8_refuses_costs_a_compile_and_no_run") {
            return;
        }
        let mut form = in_context(
            |_| Some(()),
            |scope| {
                let script = compile(scope).unwrap();
                counts::script_form(&script).unwrap().to_vec()
            },
        );
        // The version of V8 that made it is in the second word. The rest is right, so that no harm is done if it is taken.
        form[4] ^= 1;
        FORM.set(form.clone()).unwrap();
        let before = counts::counts();
        let source = "JSON.parse('[1, 2]').length";
        assert_eq!(in_context(install, |scope| evaluate(scope, source)), "2");
        let after = counts::counts();
        assert_eq!(after.own_forms_refused - before.own_forms_refused, 1);
        assert_eq!(after.own_forms_used, before.own_forms_used);
        // The program, and ours.
        assert_eq!(after.compiles - before.compiles, 2);
        // Nothing takes the place of a form that is there.
        in_context(|_| Some(()), make_form).unwrap();
        assert_eq!(FORM.get(), Some(&form));
    }

    /// Whether ours or V8's own, a program gets the same from them.
    #[test]
    fn they_do_what_those_of_v8_do() {
        if !is_alone("json::tests::they_do_what_those_of_v8_do") {
            return;
        }
        let common = "
            const show = (value) => typeof value === 'function' ? `function ${value.name}` :
                typeof value === 'symbol' ? value.toString() :
                Object(value) === value ? `{${Reflect.ownKeys(value).map((key) => `${String(key)}: ${show(value[key])}`)}}` :
                `${typeof value} ${Object.is(value, -0) ? '-0' : value}`;
            // Where V8 names a function by its text.
            const textless = (message) => message.replace(/(function )?(parse|stringify)\\([^]*\\}(?= is not)/, '$2');
            const of = (work) => { try { return show(work()); } catch (error) {
                return `${Object.getPrototypeOf(error) === globalThis[error.name]?.prototype} ${error.name}: ${textless(error.message)}`; } };
            const both = (work) => ['parse', 'stringify'].map((name) => of(() => work(JSON[name], name))).join(' | ');
            const seen = [];
            const note = (...values) => { seen.push(values.map(show).join()); };
            const cycle = { name: 'a', inner: { list: [1] } }; cycle.inner.list.push(cycle);";
        let cases = [
            // What they are.
            "both((f, name) => Object.getOwnPropertyDescriptor(JSON, name))",
            "both((f, name) => Object.getOwnPropertyDescriptors(f))",
            "both((f) => [f.name, f.length, typeof f, 'prototype' in f, Object.isExtensible(f), Object.isFrozen(f)])",
            "both((f) => Object.getPrototypeOf(f) === Function.prototype)",
            "both((f) => Object.prototype.toString.call(f))",
            "both((f) => f.caller)",
            "both((f) => f.arguments)",
            "both((f) => new f('1'))",
            "both((f) => new JSON.parse('1'))",
            "both((f) => new JSON.stringify(1))",
            "both((f) => Reflect.construct(Object, [], f))",
            "both((f) => class extends f {})",
            "both((f) => ({}) instanceof f)",
            "both((f, name) => JSON[name] === f)",
            "of(() => Reflect.ownKeys(JSON))",
            "of(() => Object.keys(JSON))",
            "of(() => Object.prototype.toString.call(JSON))",
            // How they are called.
            "both((f) => f())",
            "both((f) => f(undefined))",
            "both((f) => f('1', undefined, undefined, 4, 5))",
            "both((f) => f.call(null, '[1]'))",
            "both((f) => f.apply(undefined, ['[1]', null]))",
            "both((f) => Reflect.apply(f, 7, ['\"x\"']))",
            "both((f) => f.bind(null, '3')())",
            "both((f) => ['1', '2', '3'].map(f))",
            "both((f) => f(Symbol('s')))",
            "both((f) => f(5n))",
            "both((f) => f(null))",
            // `parse`.
            "of(() => JSON.parse('{\"a\": [1, -0, 1e400, \"\\\\u0416\", null, true], \"__proto__\": 1, \"a\": {\"b\": {}}}'))",
            "of(() => JSON.parse({ toString() { return '[7]'; } }))",
            "of(() => JSON.parse({ toString() { throw new RangeError('mine'); } }))",
            "['', ' ', '{', '[1,]', '{\"a\":1,}', \"{'a':1}\", '[1 2]', 'nul', '\"\\n\"', '01', '{\"a\"', 'x'.repeat(100), '[' + '1,'.repeat(50) + 'x' + ',1'.repeat(50) + ']', 'Ж😀']
                .map((text) => of(() => JSON.parse(text))).join(' | ')",
            "of(() => { const value = JSON.parse('{\"a\": [1, 2.50], \"b\": \"x\"}', function (...args) { note(this, ...args); return args[1]; }); return [value, ...seen]; })",
            "of(() => JSON.parse('[1, 2, 3]', (key, value) => key === '1' ? undefined : value))",
            "of(() => JSON.parse('[1]', () => { throw new RangeError('mine'); }))",
            "both((f) => f('[1]', 5))",
            "both((f) => f('[1]', {}, {}))",
            // `stringify`.
            "[undefined, () => 1, Symbol('s'), NaN, -0, 1e21, 'Ж\\ud800\"', [undefined, () => 1], { a: undefined, b: () => 1 }, new Date(0), new Map([[1, 2]]), Object(1), Object('s'), Object(false), [1n]]
                .map((value) => of(() => JSON.stringify(value))).join(' | ')",
            "of(() => JSON.stringify({ a: { toJSON(...args) { note(this, ...args); return seen; } }, b: { toJSON: 5 } }))",
            "of(() => JSON.stringify({ toJSON() { throw new RangeError('mine'); } }))",
            "of(() => JSON.stringify({ get a() { throw new RangeError('mine'); } }))",
            "of(() => { const text = JSON.stringify({ a: [1, { b: 2 }] }, function (...args) { note(this, ...args); return args[1]; }); return [text, ...seen]; })",
            "of(() => JSON.stringify({ a: 1, b: 2, 3: { a: 4, b: 5 } }, ['b', 3, 'b', Object('a')]))",
            "[3, 20, -1, '--', 'x'.repeat(20), Object(2), Object('ab'), null, {}].map((space) => of(() => JSON.stringify({ a: [1, {}], b: [] }, null, space))).join(' | ')",
            "of(() => JSON.stringify(cycle))",
            "of(() => JSON.stringify([1, JSON.rawJSON('1.000')]))",
            "of(() => { let deep = []; for (let i = 0; i < 1e5; i++) deep = [deep]; return JSON.stringify(deep); })",
            // They can be replaced, as everything of V8's.
            "of(() => { const { parse } = JSON; JSON.parse = (text) => [parse(text), 'mine']; return JSON.parse('1'); })",
            "of(() => { delete JSON.stringify; return [JSON.stringify, 'stringify' in JSON, Reflect.ownKeys(JSON)]; })",
            "of(() => { Object.freeze(JSON); 'use strict'; JSON.parse = 1; return [JSON.parse('1'), Object.getOwnPropertyDescriptor(JSON, 'parse')]; })",
            "of(() => { Object.defineProperty(JSON, 'parse', { enumerable: true }); return [Object.keys(JSON), JSON.parse('1')]; })",
            "of(() => { Object.defineProperty(JSON, 'parse', { writable: false }); JSON.parse = 5; return JSON.parse('1'); })",
            "of(() => { globalThis.JSON = { parse: () => 'mine' }; return [JSON.parse('1'), JSON.stringify, Object.keys(globalThis)]; })",
            "of(() => { Object.defineProperty(globalThis, 'JSON', { get: () => 'mine' }); return JSON; })",
            "of(() => { Object.seal(JSON); JSON.parse = 1; return [JSON.parse, delete JSON.stringify, JSON.stringify(1)]; })",
            "of(() => { Object.preventExtensions(JSON); return [JSON.parse('[1]'), JSON.stringify(1), Object.isFrozen(JSON)]; })",
            "of(() => { const { stringify } = { ...Object.getOwnPropertyDescriptors(JSON) }; return stringify.value(1); })",
        ];
        for case in cases {
            // Each in a context of its own, before and after the first use.
            for first in ["", "JSON.parse('1'); JSON.stringify(1);"] {
                let source = format!("{common} {first} {case}");
                let expected = in_context(|_| Some(()), |scope| evaluate(scope, &source));
                assert!(!expected.starts_with("throws"), "{case}: {expected}");
                let got = in_context(install, |scope| evaluate(scope, &source));
                assert_eq!(got, expected, "{case}");
            }
        }
        // What differs is in docs/api.md.
        let differs = [
            "`${JSON.parse}${JSON.stringify}`.includes('[native code]')",
            "(() => { try { JSON.parse('{'); } catch ({ stack }) { return stack.split('\\n').length; } })()",
            "(function f() { return JSON.parse('1', function inner() { return inner.caller === f; }); })()",
        ];
        for (source, expected) in
            differs
                .into_iter()
                .zip([["true", "false"], ["4", "5"], ["true", "false"]])
        {
            let of = |prepare: fn(&mut v8::PinScope<'_, '_>) -> Option<()>| {
                in_context(prepare, |scope| evaluate(scope, source))
            };
            assert_eq!([of(|_| Some(())), of(install)], expected, "{source}");
        }
        // If this fails after an update of V8, `docs/v8-bump.md` says what to look at.
        let source = "Reflect.ownKeys(JSON).map(String).sort()";
        let all = "Symbol(Symbol.toStringTag),isRawJSON,parse,rawJSON,stringify";
        assert_eq!(in_context(install, |scope| evaluate(scope, source)), all);
    }

    /// Or it could call them in a loop that nobody can stop. V8's own are in `theirs`, which nothing here uses but `found`.
    #[test]
    fn a_program_finds_no_way_to_those_of_v8() {
        if !is_alone("json::tests::a_program_finds_no_way_to_those_of_v8") {
            return;
        }
        let keep = |scope: &mut v8::PinScope<'_, '_>| {
            // V8's own, before ours take their place.
            let kept = "const { has } = (() => { const theirs = [JSON.parse, JSON.stringify]; const { includes } = Array.prototype;
                const { apply } = Reflect; return { has: (value) => apply(includes, theirs, [value]) }; })(); 1";
            assert_eq!(evaluate(scope, kept), "1");
            Some(())
        };
        let keep_and_install =
            |scope: &mut v8::PinScope<'_, '_>| keep(scope).and_then(|()| install(scope));
        let common = "
            let found = '', looked = 0;
            const { ownKeys, getOwnPropertyDescriptor, getPrototypeOf } = Reflect;
            // Whatever can be reached from `value`.
            const known = new Set();
            const look = (value, how) => {
                looked++;
                if (has(value)) found += how + '; ';
                if (Object(value) !== value || known.has(value)) return;
                known.add(value);
                for (const key of ownKeys(value)) {
                    let property;
                    try { property = getOwnPropertyDescriptor(value, key); } catch { continue; }
                    for (const part of ['value', 'get', 'set']) if (part in (property ?? {})) look(property[part], `${how}.${String(key)}`);
                }
                look(getPrototypeOf(value), how + '.__proto__');
            };
            const callers = (f, how) => {
                for (const name of ['caller', 'arguments']) {
                    let value;
                    looked++;
                    try { value = f[name]; } catch { continue; }
                    look(value, `${how}.${name}`);
                    if (typeof value === 'function' && value !== f) callers(value, `${how}.${name}`);
                }
            };
            const frames = (error, how) => {
                const { prepareStackTrace } = Error;
                Error.prepareStackTrace = (_, sites) => sites;
                Error.captureStackTrace(error);
                look(error.stack, how);
                for (const site of error.stack) {
                    for (const name of ownKeys(getPrototypeOf(site))) {
                        let value;
                        try { value = site[name](); } catch { continue; }
                        look(value, `${how}.${String(name)}()`);
                        if (typeof value === 'function') callers(value, how);
                    }
                }
                Error.prepareStackTrace = prepareStackTrace;
            };
            const caught = (work, how) => {
                const { prepareStackTrace } = Error;
                Error.prepareStackTrace = (error, sites) => {
                    for (const site of sites) for (const name of ownKeys(getPrototypeOf(site))) {
                        let value;
                        try { value = site[name](); } catch { continue; }
                        look(value, `${how}: ${String(name)}()`);
                    }
                    return sites;
                };
                try { work(); } catch (error) { look(error, how); look(error.stack, how); }
                Error.prepareStackTrace = prepareStackTrace;
            };
            // Sloppy, and called from inside.
            function inside(...args) { callers(inside, 'inside'); look(args, 'arguments'); look(this, 'this'); frames(new Error(), 'frames'); return args[1]; }";
        let cases = [
            "look(globalThis, 'globalThis')",
            "callers(JSON.parse, 'parse'); callers(JSON.stringify, 'stringify')",
            "JSON.parse('{\"a\": [1]}', inside)",
            "JSON.stringify({ a: [1] }, inside)",
            "JSON.stringify({ toJSON: inside, inner: { toJSON: inside } })",
            "JSON.stringify({ get a() { return inside(); } })",
            "JSON.parse({ toString() { inside(); return '1'; } })",
            "JSON.stringify(new Proxy({ a: 1 }, { ownKeys(target) { inside(); return ownKeys(target); }, get(target, key) { inside(); return target[key]; } }))",
            "JSON.stringify({}, null, Object.assign(Object(2), { valueOf: inside }))",
            "caught(() => JSON.parse('{'), 'syntax'); caught(() => JSON.stringify(1n), 'bigint'); caught(() => JSON.parse(Symbol()), 'symbol')",
            "const cycle = {}; cycle.cycle = cycle; caught(() => JSON.stringify(cycle), 'cycle')",
            "caught(() => new JSON.parse('1'), 'new'); caught(() => class extends JSON.stringify {}, 'extends')",
            "const deep = () => { deep(); JSON.parse('1'); }; caught(deep, 'deep');
             const at = (work) => { try { at(work); } catch { caught(work, 'at the end of the stack'); } }; at(() => JSON.parse('[[1]]', inside)); at(() => JSON.stringify([[1]], inside))",
            // What ours could use of the program's.
            "for (const name of ['call', 'apply', 'bind', 'constructor', 'toString']) {
                 Object.defineProperty(Function.prototype, name, { configurable: true, get() { look(this, `get ${String(name)}`); }, set(value) { look(value, 'set'); } }); }
             JSON.parse('[1]'); JSON.stringify([1]); JSON.parse.call",
            "for (const name of ['parse', 'stringify', 'original', 'n', 'value', 'get', '0', '1', 'length']) for (const of of [Object.prototype, Array.prototype, Function.prototype]) {
                 try { Object.defineProperty(of, name, { configurable: true, get() { look(this, `get ${name}`); }, set(value) { look(this, `set ${name}`); look(value, `set ${name}`); } }); } catch {} }
             JSON.parse('[1]'); JSON.stringify([1]); ({}).get",
            "const { [Symbol.iterator]: each } = Array.prototype; let busy = false;
             Array.prototype[Symbol.iterator] = function () { if (!busy) { busy = true; look(this, 'iterator'); busy = false; } return Reflect.apply(each, this, []); }; JSON.parse('[1]'); JSON.stringify([1]); [...[1]]",
            "const { JSON: own } = globalThis; globalThis.JSON = new Proxy(own, { get(target, key, receiver) { look(target[key], 'get'); return target[key]; } }); JSON.parse('1'); JSON.stringify(1)",
            "const heir = Object.create(JSON); look(heir.parse, 'heir'); look(heir.stringify, 'heir'); look(Object.assign({}, Object.getOwnPropertyDescriptors(JSON)), 'descriptors')",
            "look(Reflect.get(JSON, 'parse', {}), 'another receiver'); look(Reflect.get(JSON, 'stringify', null), 'another receiver')",
            "Object.freeze(JSON); look(JSON, 'frozen'); JSON.parse('1')",
            "Object.defineProperty(JSON, 'parse', { enumerable: true, configurable: false }); look({ ...JSON }, 'spread'); look(Object.entries(JSON), 'entries')",
            "look(JSON.parse.constructor('return [JSON.parse, JSON.stringify, this]')(), 'Function')",
            "delete JSON.parse; look(JSON.parse, 'deleted'); look(JSON, 'deleted')",
        ];
        for case in cases {
            for first in ["", "JSON.parse('1'); JSON.stringify(1);"] {
                let source =
                    format!("{common} {first} {case}; looked > 0 ? found : 'did not look'");
                assert_eq!(
                    in_context(keep_and_install, |scope| evaluate(scope, &source)),
                    "",
                    "{case}"
                );
            }
        }
        // And this can tell: without ours they are found.
        let source = format!("{common} look(globalThis, 'it'); found");
        let found = in_context(keep, |scope| evaluate(scope, &source));
        assert_eq!(found, "it.JSON.parse; it.JSON.stringify; ");
    }

    /// The first use can come where nothing runs any more. V8 must not keep that for good.
    #[test]
    fn a_first_use_that_fails_is_made_up_for_by_the_next() {
        if !is_alone("json::tests::a_first_use_that_fails_is_made_up_for_by_the_next") {
            return;
        }
        let source = "let failed = 0, depth = 0;
            const get = () => JSON.parse;
            const dive = () => { depth++; try { dive(); } catch {} if (failed < 5) try { get(); } catch { failed++; } };
            dive(); `${failed > 0} ${JSON.parse('[1]').length}`";
        assert_eq!(
            in_context(install, |scope| evaluate(scope, source)),
            "true 1"
        );
    }
}
