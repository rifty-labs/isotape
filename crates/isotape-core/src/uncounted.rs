//! Closes the parts of JavaScript whose memory V8 takes past our allocator: WebAssembly and
//! resizable buffers. Left open, a program could hold any amount of it, whatever its limits
//! say. What opens them again: <https://github.com/rifty-labs/isotape/issues/4>
//!
//! V8 adds `WebAssembly` and `SharedArrayBuffer` only to a context that is about to run
//! programs, not to one that goes into a snapshot. So a snapshot closes what it has and keeps
//! the function that closes the rest when a program starts from it. That function holds on to
//! everything it uses, so nothing the snapshot's source does to the globals can break it.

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

/// Gives a function that finds what the setup did to the names V8 adds only when a program starts: a
/// text about the first, or `undefined`. It holds the objects V8 will add them to, whatever the setup
/// puts in their place.
///
/// V8 does not look whether a name is taken or an object is frozen. It would have the name twice, we
/// would close one of them, and a program that deletes that one would get the other; or V8 ends the
/// process.
///
/// A test compares the names with what V8 really adds.
const WATCHER: &str = r#"
(() => {
  "use strict";
  const { deleteProperty, getOwnPropertyDescriptor, isExtensible, setPrototypeOf } = Reflect;
  const late = [
    globalThis, "", "SharedArrayBuffer Temporal WebAssembly",
    Date.prototype, "Date.prototype", "toTemporalInstant",
    Error, "Error", "stackTraceLimit",
    Iterator, "Iterator", "concat zip zipKeyed",
    Iterator.prototype, "Iterator.prototype", "includes join",
  ];
  for (let i = 2; i < late.length; i += 3) late[i] = late[i].split(" ");
  // V8 gives an error no stack while this is not there. Taken away again before V8 adds its own.
  Error.stackTraceLimit = 10;
  return () => {
    for (let i = 0; i < late.length; i += 3) {
      const object = late[i], path = late[i + 1], names = late[i + 2];
      if (!isExtensible(object)) {
        return `The setup froze or sealed \`${path || "globalThis"}\`. V8 still has to add to it when a ` +
          `program starts. Do it on first use instead.`;
      }
      for (let j = 0; j < names.length; j++) {
        const property = getOwnPropertyDescriptor(object, names[j]);
        // Or the setup could add to it by way of `Object.prototype`.
        if (property !== undefined) setPrototypeOf(property, null);
        // `Error.stackTraceLimit` has to be as it was made above.
        if (object === late[6]) {
          if (property?.value === 10 && property.writable && property.enumerable &&
            deleteProperty(object, names[j])) continue;
        } else if (property === undefined) continue;
        return `The setup ${property === undefined ? "deleted" : "assigned to"} \`${path && path + "."}${names[j]}\`. V8 adds its own when a ` +
          `program starts, so this cannot be kept. Do it on first use instead.`;
      }
    }
  };
})()
"#;

/// Before the setup runs. For [`late_names_taken`] after it.
pub(crate) fn watch_late_names<'s>(
    scope: &mut v8::PinScope<'s, '_>,
) -> Option<v8::Local<'s, v8::Function>> {
    evaluate(scope, WATCHER)
}

/// What the setup did that V8 cannot live with, for a person.
pub(crate) fn late_names_taken(
    scope: &mut v8::PinScope<'_, '_>,
    watcher: v8::Local<v8::Function>,
) -> Option<String> {
    let undefined = v8::undefined(scope).into();
    // It throws nothing; without a result the setup was stopped, and that is what counts then.
    let found = watcher.call(scope, undefined, &[])?;
    found.is_string().then(|| found.to_rust_string_lossy(scope))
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

/// What we close of the names V8 adds only when a program starts. [`WATCHER`] has all of them.
const ADDED_LATE: [&str; 2] = ["SharedArrayBuffer", "WebAssembly"];

/// Nothing else is put into a snapshot this way.
const CLOSER_INDEX: usize = 0;

fn closer<'s>(scope: &mut v8::PinScope<'s, '_>) -> Option<v8::Local<'s, v8::Function>> {
    evaluate(scope, CLOSER)
}

/// Runs a script of ours, whose result is a function.
fn evaluate<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    source: &str,
) -> Option<v8::Local<'s, v8::Function>> {
    let source = v8::String::new(scope, source)?;
    let name = v8::String::new(scope, "isotape")?.into();
    let origin =
        v8::ScriptOrigin::new(scope, name, 0, 0, false, 0, None, false, false, false, None);
    let result = v8::Script::compile(scope, source, Some(&origin))?.run(scope)?;
    result.try_cast().ok()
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
