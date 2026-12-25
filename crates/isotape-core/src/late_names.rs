//! What a setup may not touch: the names V8 adds only when a program starts.

use crate::own_script::OwnScript;

/// Gives a function that finds what the setup did to the names V8 adds only when a program starts: a
/// text about the first, or `undefined`. It holds the objects V8 will add them to, whatever the setup
/// puts in their place.
///
/// V8 does not look whether a name is taken or an object is frozen. It would have the name twice, `wasm`
/// would put its functions on one of them, and a program that deletes that one would get the other; or V8
/// ends the process.
///
/// A test compares the names with what V8 really adds.
static WATCHER: OwnScript = OwnScript::new(
    "isotape",
    r#"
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
"#,
);

/// Before the setup runs. For [`taken`] after it.
pub(crate) fn watch<'s>(scope: &mut v8::PinScope<'s, '_>) -> Option<v8::Local<'s, v8::Function>> {
    WATCHER.function(scope)
}

/// What the setup did that V8 cannot live with, for a person.
pub(crate) fn taken(
    scope: &mut v8::PinScope<'_, '_>,
    watcher: v8::Local<v8::Function>,
) -> Option<String> {
    let undefined = v8::undefined(scope).into();
    // It throws nothing; without a result the setup was stopped, and that is what counts then.
    let found = watcher.call(scope, undefined, &[])?;
    found.is_string().then(|| found.to_rust_string_lossy(scope))
}
