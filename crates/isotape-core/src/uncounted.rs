//! Closes the parts of JavaScript whose memory V8 takes past our allocator: WebAssembly and
//! resizable buffers. Left open, a program could hold any amount of it, whatever its limits
//! say. What opens them again: <https://github.com/rifty-labs/isotape/issues/4>
//!
//! V8 adds `WebAssembly` and `SharedArrayBuffer` only to a context that is about to run
//! programs, not to one that goes into a snapshot. So a snapshot closes what it has and keeps
//! the function that closes the rest when a program starts from it. That function holds on to
//! everything it uses, so nothing the snapshot's source does to the globals can break it.

use crate::run;

/// Gives a function that takes the name of a global and closes it.
///
/// `WebAssembly` becomes an object that is still there for `typeof` and throws at every use,
/// so that a program does not quietly go another way. A buffer constructor gets a Proxy in
/// front of it that refuses the option which makes a buffer resizable. Every way to a
/// constructor (`constructor`, `Symbol.species`, subclasses, `Reflect.construct`) leads to the
/// Proxy.
///
/// A program must not get to see the constructor behind it, so nothing may lead to the handler
/// or add a trap to it. Strict mode: `Error.prepareStackTrace` hands out `this` and the
/// function of every sloppy frame, and `this` in a trap is the handler. No prototype: a program
/// may add `get` to `Object.prototype`. Frozen in case there is one more way.
const CLOSER: &str = r#"
(() => {
  "use strict";
  const global = globalThis;
  const { construct, defineProperty } = Reflect;
  const { freeze } = Object;
  const { Error, Proxy, RangeError } = global;
  return (name) => {
    if (name === "WebAssembly") {
      const value = new Proxy({ __proto__: null }, freeze({
        __proto__: null,
        get(_, key) {
          if (typeof key === "symbol") return undefined;
          throw new Error(
            `WebAssembly.${key} is not available: isotape cannot limit its memory yet`,
          );
        },
      }));
      return defineProperty(global, name, { __proto__: null, value });
    }
    const original = global[name];
    const guarded = new Proxy(original, freeze({
      __proto__: null,
      construct(_, args, newTarget) {
        if (args.length > 1 && args[1]?.maxByteLength !== undefined) {
          throw new RangeError(
            `resizable ${name}s are not available: isotape cannot limit their memory yet`,
          );
        }
        return construct(original, [args[0]], newTarget);
      },
    }));
    const replace = { __proto__: null, value: guarded };
    return defineProperty(original.prototype, "constructor", replace) &&
      defineProperty(global, name, replace);
  };
})()
"#;

/// Closes everything in a new context that is about to run a program.
pub(crate) fn close_all(scope: &mut v8::PinScope<'_, '_>) -> Option<()> {
    let close = closer(scope)?;
    call(scope, close, "ArrayBuffer")?;
    for name in ADDED_LATE {
        call(scope, close, name)?;
    }
    Some(())
}

/// Closes what a new context has that goes into a snapshot, and puts the function for the
/// rest into the snapshot.
pub(crate) fn close_for_snapshot(scope: &mut v8::PinScope<'_, '_>) -> Option<()> {
    let close = closer(scope)?;
    call(scope, close, "ArrayBuffer")?;
    let context = scope.get_current_context();
    (scope.add_context_data(context, close) == CLOSER_INDEX).then_some(())
}

/// Whether the source of a snapshot left the names alone that V8 adds later. V8 does not look
/// whether a name is taken: the global object would have it twice, we would close one of them,
/// and a program that deletes that one would get the other.
pub(crate) fn names_are_free(scope: &mut v8::PinScope<'_, '_>) -> Option<bool> {
    let global = scope.get_current_context().global(scope);
    for name in ADDED_LATE {
        let name = v8::String::new(scope, name)?;
        if global.has_own_property(scope, name.into())? {
            return Some(false);
        }
    }
    Some(true)
}

/// Closes the rest in a context that came out of a snapshot.
pub(crate) fn close_rest(scope: &mut v8::PinScope<'_, '_>) -> Option<()> {
    let close = scope
        .get_context_data_from_snapshot_once::<v8::Function>(CLOSER_INDEX)
        .ok()?;
    for name in ADDED_LATE {
        call(scope, close, name)?;
    }
    Some(())
}

/// What V8 adds to a context only when it is about to run programs.
const ADDED_LATE: [&str; 2] = ["SharedArrayBuffer", "WebAssembly"];

/// Nothing else is put into a snapshot this way.
const CLOSER_INDEX: usize = 0;

fn closer<'s>(scope: &mut v8::PinScope<'s, '_>) -> Option<v8::Local<'s, v8::Function>> {
    let source = v8::String::new(scope, CLOSER)?;
    let origin = run::origin(scope, "isotape")?;
    let closer = v8::Script::compile(scope, source, Some(&origin))?.run(scope)?;
    closer.try_cast().ok()
}

fn call(
    scope: &mut v8::PinScope<'_, '_>,
    close: v8::Local<v8::Function>,
    name: &str,
) -> Option<()> {
    let undefined = v8::undefined(scope);
    let name = v8::String::new(scope, name)?;
    let closed = close.call(scope, undefined.into(), &[name.into()])?;
    closed.is_true().then_some(())
}
