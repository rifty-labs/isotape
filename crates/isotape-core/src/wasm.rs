//! WebAssembly: what a program finds of it, and the one gate in front of V8's compiler.
//!
//! **The gate.** Every module is made by V8's constructor `WebAssembly.Module`, and V8 asks
//! [`gate`] before the constructor does anything. So a program can get past it only by not using the
//! constructor, and there is no other way: V8's own `compile`, `instantiate` and `validate` are replaced
//! by functions that call the constructor, and nothing leads to them any more. Those of them that
//! compile would be refused too, see [`has_paid`].
//!
//! What a module takes is counted while V8 takes it: see `malloc` for working memory, `pages` for
//! machine code and memories. The gate is for what has to be known before.
//!
//! - A module that does not fit is refused with an error the program can catch. Once V8 has begun it
//!   cannot be refused, and while V8 reads types it holds a lock that the whole process needs.
//! - V8 keeps the types of all modules for the whole process and never forgets one. Two million fit,
//!   and one more ends the process. So each program can add a few only, and when many have been added the
//!   process takes no new programs: see [`WORN_OUT_AT`].
//! - V8 keeps a note for imports too, and never forgets one. So each program can have only so many over all its
//!   instances: see [`MAX_IMPORTS`].
//! - V8 has a table with a place for each function of all modules. When it is full the process ends: see [`wasm_places`](crate::wasm_places).

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::ptr;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use crate::isolate;
use crate::outcome::GuestError;
use crate::own_script::OwnScript;
use crate::run::Running;
use crate::wasm_places::{Call, MAX_FUNCTIONS, MAX_IMPORTS_AT_ONCE, Mine, Refused};
use crate::{malloc, spare, wasm_places, wasm_size};

/// What V8 calls the script below. A program sees it in `error.stack`.
pub(crate) const SCRIPT: &str = "isotape/WebAssembly";

/// Gives a function that puts ours in place of V8's on `WebAssembly`. Its argument is [`count_tag_or_ask`].
///
/// V8's `compile` and `instantiate` go on in tasks of V8's own, which nobody runs here, and `validate` adds
/// types and asks nobody. Ours compile at once, on the program's thread, and are async only in how they
/// answer. What this holds on to is what any program can reach, but for V8's constructors of modules, instances and tags: they
/// get a Proxy in front of them. Every way to them (`constructor`, subclasses, `Reflect.construct`, a call without `new`) leads to the Proxy.
///
/// That of tags adds a type and asks nobody either. The other two cannot be stopped once they have begun, and ask the program for
/// options and imports before they take their memory. What it does then could be to make the next one, and so on, until all of
/// them go on with too much. So the Proxy of modules asks for the options first. For instances that would cost too much: `Module.imports`
/// takes longer than a small instance. Theirs goes on only once the program need not stop, if another one has begun.
///
/// Strict mode: `Error.prepareStackTrace` hands out `this` and the function of every sloppy frame,
/// and `this` in a trap is the handler. No prototype: a program may add `get` to `Object.prototype`.
/// Frozen in case there is one more way.
///
/// The brackets around functions make V8 compile them at once, so that they are in the form of the script.
static OPENER: OwnScript = OwnScript::new(
    SCRIPT,
    r#"
(() => {
  "use strict";
  const global = globalThis;
  const { ArrayBuffer, Error, Object, Proxy, TypeError, Uint8Array } = global;
  const { apply, construct, defineProperty, getOwnPropertyDescriptor, getPrototypeOf } = Reflect;
  const { freeze } = Object;
  const { floor } = Math;
  const { get: byteLength } = getOwnPropertyDescriptor(ArrayBuffer.prototype, "byteLength");
  const { get: byteLengthOfArray } = getOwnPropertyDescriptor(getPrototypeOf(Uint8Array.prototype), "byteLength");
  let Module, Instance, Tag, compileError, customSections, countTagOrAsk;

  const hasBytes = (value) => {
    try {
      return apply(byteLengthOfArray, value, []) > 0;
    } catch {}
    try {
      return apply(byteLength, value, []) > 0;
    } catch {}
    return false;
  };
  // Like V8 it asks for nothing if there are no bytes. What V8 would refuse or not look at goes to it as it is, or not at all.
  const readOptions = (bytes, options) => {
    if (Object(options) !== options || !hasBytes(bytes)) return;
    const read = { __proto__: null };
    const { builtins } = options;
    if (Object(builtins) === builtins) {
      const texts = read.builtins = { __proto__: null, length: 0 };
      const length = floor(+builtins.length);
      for (let i = 0; i < length; i++) {
        const text = i in builtins ? builtins[i] : undefined;
        if (typeof text === "string") texts[texts.length++] = text;
      }
    }
    if ("importedStringConstants" in options) {
      const from = options.importedStringConstants;
      if (typeof from === "string") read.importedStringConstants = from;
    }
    return read;
  };
  // How many modules and instances have begun and are not made yet.
  let begun = 0;
  // The end of one that began inside another: V8 goes on with that, unless the program has to stop. Then somebody is about to
  // end it, and it stays here until then.
  const goOn = (() => {
    while (countTagOrAsk(false));
  });
  // With nothing to count or ask it says that none goes on any more.
  const make = ((what, args, newTarget) => {
    begun++;
    try {
      // Ours hears when a module is made, also if the program is stopped in it or has no stack left.
      if (what === Module) return countTagOrAsk(construct, what, args, newTarget);
      return construct(what, args, newTarget);
    } finally {
      if (--begun > 0) goOn();
      else countTagOrAsk();
    }
  });
  const makeModule = ((args, newTarget) => {
    if (args.length > 1) args[1] = readOptions(args[0], args[1]);
    return make(Module, args, newTarget);
  });
  // V8 adds the type right after it has read the last one of its parameters. So that is when it counts: what the program does
  // for the others can be long, and it may have to stop meanwhile.
  const countsAtTheLast = (parameters) => {
    if (Object(parameters) !== parameters) return parameters;
    let last;
    return new Proxy({}, {
      __proto__: null,
      get(_, key) {
        const text = `${parameters[key]}`;
        if (key === "length") last = `${text - 1}`;
        if (key === last || last === "-1") countTagOrAsk(true);
        return text;
      },
    });
  };
  const makeTag = (args, newTarget) => {
    const type = args.length > 0 ? args[0] : undefined;
    if (Object(type) === type) {
      args[0] = { __proto__: null, get parameters() { return countsAtTheLast(type.parameters); } };
    }
    return construct(Tag, args, newTarget);
  };
  const inFront = freeze({
    __proto__: null,
    construct: ((target, args, newTarget) => {
      if (target === Instance) return make(Instance, args, newTarget);
      if (target === Module) return makeModule(args, newTarget);
      return makeTag(args, newTarget);
    }),
    // Without `new`. V8 says this too, but of a module and an instance only after it has asked us whether one may begin.
    apply: ((target) => {
      const name = target === Module ? "Module" : target === Instance ? "Instance" : "Tag";
      throw new TypeError(`WebAssembly.${name}(): WebAssembly.${name} must be invoked with 'new'`);
    }),
  });

  // V8 looks whether it has a module before it asks for the text of a name. So it never comes to copying
  // sections, for which there may be no room.
  const name = { __proto__: null, toString() { throw name; } };
  const isModule = (value) => {
    try {
      customSections(value, name);
    } catch (error) {
      return error === name;
    }
  };
  const functions = {
    async compile(bytes, options = undefined) {
      return makeModule([bytes, options], Module);
    },
    async instantiate(source, imports = undefined, options = undefined) {
      if (imports !== undefined && Object(imports) !== imports) {
        throw new TypeError("WebAssembly.instantiate(): Argument 1 must be an object");
      }
      if (isModule(source)) return make(Instance, [source, imports], Instance);
      const module = makeModule([source, options], Module);
      await undefined;
      return { module, instance: make(Instance, [module, imports], Instance) };
    },
    validate(bytes, options = undefined) {
      let read;
      try {
        read = readOptions(bytes, options);
      } catch {
        return false;
      }
      try {
        makeModule([bytes, read], Module);
        return true;
      } catch (error) {
        if (getPrototypeOf(error) === compileError) return false;
        throw error;
      }
    },
  };
  const missing = (name) => function () {
    throw new Error(
      `WebAssembly.${name} is not available: isotape cannot suspend WebAssembly yet`,
    );
  };
  const promising = missing("promising");
  const Suspending = missing("Suspending");

  return ((ofOurs) => {
    const { WebAssembly } = global;
    countTagOrAsk = ofOurs;
    ({ Module, Instance, Tag, CompileError: { prototype: compileError } } = WebAssembly);
    ({ customSections } = Module);
    WebAssembly.compile = functions.compile;
    WebAssembly.instantiate = functions.instantiate;
    WebAssembly.validate = functions.validate;
    WebAssembly.promising = promising;
    WebAssembly.Suspending = Suspending;
    const guard = ((theirs) => {
      const value = new Proxy(theirs, inFront);
      return defineProperty(theirs.prototype, "constructor", { __proto__: null, value }) && value;
    });
    return !!((WebAssembly.Tag = guard(Tag)) && (WebAssembly.Module = guard(Module))
      && (WebAssembly.Instance = guard(Instance)));
  });
})()
"#,
);

/// See [`OwnScript::make_form`]. Leaves `WebAssembly` as it is.
pub(crate) fn make_form(scope: &mut v8::PinScope<'_, '_>) -> Option<()> {
    OPENER.make_form(scope, |_, _| Some(()))
}

/// Opens `WebAssembly` in a new context that did not come out of a snapshot.
pub(crate) fn open(scope: &mut v8::PinScope<'_, '_>) -> Option<()> {
    let opener = OPENER.function(scope)?;
    call(scope, opener)
}

/// V8 adds `WebAssembly` only to a context that is about to run programs, not to one that goes into a
/// snapshot. So the snapshot gets the function that opens it. It holds on to everything it uses, so nothing
/// the snapshot's source does to the globals can break it.
pub(crate) fn prepare_snapshot(scope: &mut v8::PinScope<'_, '_>) -> Option<()> {
    let opener = OPENER.function(scope)?;
    let context = scope.get_current_context();
    (scope.add_context_data(context, opener) == OPENER_INDEX).then_some(())
}

/// Opens `WebAssembly` in a context that came out of a snapshot.
pub(crate) fn open_in_snapshot(scope: &mut v8::PinScope<'_, '_>) -> Option<()> {
    let opener = scope
        .get_context_data_from_snapshot_once::<v8::Function>(OPENER_INDEX)
        .ok()?;
    call(scope, opener)
}

/// Nothing else is put into a snapshot this way.
const OPENER_INDEX: usize = 0;

fn call(scope: &mut v8::PinScope<'_, '_>, opener: v8::Local<v8::Function>) -> Option<()> {
    let undefined = v8::undefined(scope);
    let ours = v8::Function::builder(count_tag_or_ask)
        .constructor_behavior(v8::ConstructorBehavior::Throw)
        .build(scope)?;
    let opened = opener.call(scope, undefined.into(), &[ours.into()])?;
    opened.is_true().then_some(())
}

/// Modules that one program can make, those that are gone and those that were only checked included. Each
/// takes up to three memory mappings while it lives, and Linux often allows a process only 65,530.
const MAX_MODULES: u32 = 256;

/// Instances that one program can make, those that are gone included. The heap has room for more, but V8
/// has to look after each of them in every garbage collection, and collects for almost every new one
/// once the heap is full. With 140,000 of them a program did not stop within `STOP_GRACE`.
const MAX_INSTANCES: u32 = 16 * 1024;

/// Imports that all instances of one program can have together, those that are gone and those that failed included. For each function
/// among them V8 can keep a note for the whole process, in a table that has to be copied to grow. `malloc` has room for that while
/// a program is in the middle of an instance: see [`malloc::ROOM_FOR_NOTES`]. The largest module we know has 834.
pub(crate) const MAX_IMPORTS: usize = 64 * 1024;

const _: () =
    assert!(malloc::MOST_NOTES_LEFT + MAX_PROGRAMS * MAX_IMPORTS <= malloc::NOTES_THAT_FIT);

/// The types one program can define, by [`wasm_size::type_weight`]: about 26,000 small ones.
pub(crate) const MAX_TYPES: usize = 1024 * 1024;

/// When programs have added this much together, the process takes no new ones. V8 has room for
/// `V8S_TYPES`. Those that run may still add theirs, and no more than `MAX_PROGRAMS` can.
const WORN_OUT_AT: usize = 8 * MAX_TYPES;
/// `kMaxCanonicalTypes` in V8's `src/wasm/canonical-types.h`.
const V8S_TYPES: usize = 2_000_000;
/// The heaps of a process have 4 GiB, and each program has 8 MiB at least and `HEAP_CUSHION`.
const MAX_PROGRAMS: usize = 64;
const _: () = assert!(
    (WORN_OUT_AT + MAX_PROGRAMS * MAX_TYPES) / wasm_size::type_weight(1, 0) < V8S_TYPES
        && (MAX_PROGRAMS + 1) * (crate::Limits::MIN_HEAP_BYTES + crate::HEAP_CUSHION) > 3584 << 20
);

/// What V8 can need for the names in all modules of one program, those that are gone included: see [`wasm_size::Size::later`]. Room for one and
/// a half million names. One error can come through many modules, and V8 makes all of it in one step.
const MAX_LATER: usize = 120 << 20;
const _: () = assert!(
    MAX_FUNCTIONS * wasm_size::MOST_OF_A_NAME < MAX_LATER && MAX_LATER < malloc::MOST_IN_ONE_STEP
);

/// What a tag counts for: a type with the most parameters V8 allows, a byte for each. So a program can make
/// 1,008.
const TAG: usize = wasm_size::type_weight(1, 1000);

/// What one program did here. Lives in a slot of the isolate.
struct Gate {
    running: Arc<Running>,
    /// The only one of the isolate.
    context: v8::Global<v8::Context>,
    modules: Cell<u32>,
    instances: Cell<u32>,
    imports: Cell<usize>,
    functions: Cell<usize>,
    later: Cell<usize>,
    types: Cell<usize>,
    paid: Cell<bool>,
}

/// Puts the gate in front of the compiler, for a run. Comes before all code of the program.
pub(crate) fn guard(scope: &mut v8::PinScope<'_, '_>, running: Arc<Running>) {
    /// What V8 calls `WasmModuleCallback` and `WasmInstanceCallback`.
    type Callback = unsafe extern "C" fn(v8::UnsafeRawIsolatePtr, v8::Local<v8::Value>) -> bool;
    // The binding does not have them. Declared in V8's `include/v8-isolate.h`. If a new V8 has them no
    // more, we do not link.
    unsafe extern "C" {
        #[link_name = "_ZN2v87Isolate21SetWasmModuleCallbackEPFbPS0_NS_5LocalINS_5ValueEEEE"]
        fn set_wasm_module_callback(isolate: v8::UnsafeRawIsolatePtr, callback: Callback);
        #[link_name = "_ZN2v87Isolate23SetWasmInstanceCallbackEPFbPS0_NS_5LocalINS_5ValueEEEE"]
        fn set_wasm_instance_callback(isolate: v8::UnsafeRawIsolatePtr, callback: Callback);
    }
    let context = scope.get_current_context();
    let context = v8::Global::new(scope, context);
    scope.set_slot(Gate {
        running,
        context,
        modules: Cell::new(0),
        instances: Cell::new(0),
        imports: Cell::new(0),
        functions: Cell::new(0),
        later: Cell::new(0),
        types: Cell::new(0),
        paid: Cell::new(false),
    });
    // SAFETY: the isolate is alive and on its own thread. V8 keeps the callbacks and calls them with
    // the isolate and a handle, which is what `UnsafeRawIsolatePtr` and `Local` are: one pointer each.
    unsafe {
        set_wasm_module_callback(scope.as_raw_isolate_ptr(), gate);
        set_wasm_instance_callback(scope.as_raw_isolate_ptr(), count_instance);
    }
    scope.set_allow_wasm_code_generation_callback(has_paid);
}

/// V8 calls this first of all in the constructor `WebAssembly.Module`, with its first argument, see
/// `WebAssemblyModuleImpl` in V8's `src/wasm/wasm-js.cc`. No code of the program runs from here until V8 has
/// copied the bytes, so V8 compiles what we have seen. True: we did V8's work, or threw.
unsafe extern "C" fn gate(isolate: v8::UnsafeRawIsolatePtr, source: v8::Local<v8::Value>) -> bool {
    // SAFETY: V8 passes the live isolate of this thread, and calls this from JavaScript.
    unsafe {
        refuse_or(isolate, |scope| {
            // Whatever V8 does not take for a source of bytes it refuses by itself.
            let bytes = match bytes(&source) {
                // The memory belongs to a buffer that `source` keeps alive. Only this thread runs the
                // program, so nobody writes to it until we return. No garbage collection moves it: see
                // the assertion about typed arrays in `allocator`.
                Some((start, len)) => std::slice::from_raw_parts(start, len),
                None => &[],
            };
            isolate::watched(scope).share.has_a_module();
            admit(scope, bytes)
        })
    }
}

/// V8 calls this first of all in the constructor `WebAssembly.Instance`, with its first argument. Every instance comes from there.
/// True: we threw.
unsafe extern "C" fn count_instance(
    isolate: v8::UnsafeRawIsolatePtr,
    module: v8::Local<v8::Value>,
) -> bool {
    // SAFETY: as in `gate`.
    unsafe {
        refuse_or(isolate, |scope| {
            let gate = scope.get_slot::<Gate>().ok_or("no program runs here")?;
            gate.refuse_if_over()?;
            if gate.instances.get() == MAX_INSTANCES {
                return Err(format!(
                    "too many WebAssembly instances: a program can make {MAX_INSTANCES}"
                ));
            }
            gate.instances.set(gate.instances.get() + 1);
            // Whatever is no module V8 refuses by itself.
            if let Ok(module) = module.try_cast::<v8::WasmModuleObject>() {
                let module = module.get_compiled_module();
                gate.count_imports(wasm_size::imports(module.get_wire_bytes_ref()))?;
            }
            // What it needs depends on the functions it is given. There is room for the most expensive one we know: see the test
            // `the_most_expensive_instance_we_know_fits`.
            gate.running.control.memory.lets_begin_an_instance();
            Ok(())
        })
    }
}

/// Throws what `check` says, and returns whether it did.
///
/// # Safety
///
/// `isolate` is the live isolate of this thread, V8 has a handle scope open, and nothing else uses the
/// isolate until this returns.
unsafe fn refuse_or(
    mut isolate: v8::UnsafeRawIsolatePtr,
    check: impl FnOnce(&mut v8::PinScope<'_, '_>) -> Result<(), String>,
) -> bool {
    // SAFETY: as the caller promises.
    let isolate = unsafe { v8::Isolate::ref_from_raw_isolate_ptr_mut(&mut isolate) };
    let Some(context) = isolate.get_slot::<Gate>().map(|gate| gate.context.clone()) else {
        // `guard` sets the slot and the callbacks together. V8 goes on, and `has_paid` refuses.
        return false;
    };
    // SAFETY: as the caller promises.
    v8::callback_scope!(unsafe scope, isolate);
    let context = v8::Local::new(scope, context);
    let scope = &mut v8::ContextScope::new(scope, context);
    match check(scope) {
        Ok(()) => false,
        Err(message) => {
            throw(scope, message);
            true
        }
    }
}

/// The same as `GetAndCopyFirstArgumentAsBytes` in V8's `src/wasm/wasm-js.cc` takes.
fn bytes(source: &v8::Local<v8::Value>) -> Option<(*const u8, usize)> {
    let (start, len) = if let Ok(buffer) = source.try_cast::<v8::ArrayBuffer>() {
        let start = buffer
            .data()
            .map_or(ptr::null(), |start| start.as_ptr().cast_const());
        (start, buffer.byte_length())
    } else {
        let view = source.try_cast::<v8::TypedArray>().ok()?;
        (view.data().cast_const(), view.byte_length())
    };
    (!start.is_null() && len > 0).then_some((start.cast(), len))
}

fn admit(scope: &mut v8::PinScope<'_, '_>, bytes: &[u8]) -> Result<(), String> {
    let mut hasher = hasher();
    let size = wasm_size::of(bytes, &mut hasher);
    let gate = scope.get_slot::<Gate>().ok_or("no program runs here")?;
    gate.refuse_if_over()?;
    if gate.modules.get() == MAX_MODULES {
        return Err(format!(
            "too many WebAssembly modules: a program can compile or validate {MAX_MODULES}"
        ));
    }
    gate.modules.set(gate.modules.get() + 1);
    gate.count_types(size.types, Some(hasher.finish()))?;
    if !malloc::would_fit(size.kept) {
        // Modules that nobody holds may still be there, and objects with C++ halves. V8 lets go of them only when it is asked to
        // collect everything.
        scope.low_memory_notification();
        // That can take long.
        scope
            .get_slot::<Gate>()
            .ok_or("no program runs here")?
            .refuse_if_over()?;
        if !malloc::would_fit(size.kept) {
            return Err(
                "the WebAssembly module is too large: with it the program would hold more memory \
                 outside the heap than it may. Machine code counts there until the program ends, also of \
                 modules that are gone, and so do objects of `Temporal` as long as the program keeps them"
                    .into(),
            );
        }
    }
    let gate = scope.get_slot::<Gate>().ok_or("no program runs here")?;
    // Not before: V8 never sees one that is too large, so that one takes no place.
    gate.count_functions(size.functions, size.later)?;
    gate.paid.set(true);
    (gate.running.control.memory).lets_begin_a_module(size.kept);
    Ok(())
}

/// V8 calls this before it compiles anything, whoever asked. Only [`gate`] says yes, and once.
unsafe extern "C" fn has_paid(context: v8::Local<v8::Context>, _: v8::Local<v8::String>) -> bool {
    // SAFETY: V8 calls this with a live context, on the isolate's thread.
    v8::callback_scope!(unsafe scope, context);
    scope
        .get_slot::<Gate>()
        .is_some_and(|gate| gate.paid.replace(false))
}

/// With `true` it counts a tag, or throws. With `false` it says whether the program has to stop. With nothing it hears that no module and no
/// instance is being made any more. With more it makes a module, see [`make_module`]. One function for all: each run has to make it.
fn count_tag_or_ask(
    scope: &mut v8::PinScope<'_, '_>,
    arguments: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    if arguments.length() == 0 {
        return have_returned(scope);
    }
    if arguments.length() > 1 {
        return make_module(scope, &arguments, result);
    }
    let counts = arguments.get(0).is_true();
    let counted = match scope.get_slot::<Gate>() {
        Some(gate) if !counts => {
            let is_over = gate.running.control.memory.is_over();
            #[cfg(test)]
            if is_over {
                tests::stays(scope);
            }
            return result.set_bool(is_over);
        }
        Some(gate) => (gate.refuse_if_over()).and_then(|()| gate.count_types(TAG, None)),
        None => Err("no program runs here".into()),
    };
    if let Err(message) = counted {
        throw(scope, message);
    }
}

/// Calls the first argument, `Reflect.construct`, with the others. Whatever comes of it, nobody waits for this thread after that.
fn make_module(
    scope: &mut v8::PinScope<'_, '_>,
    arguments: &v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    let made = arguments
        .get(0)
        .try_cast::<v8::Function>()
        .ok()
        .and_then(|construct| {
            let undefined = v8::undefined(scope).into();
            let [what, with, new_target] = [1, 2, 3].map(|i| arguments.get(i));
            construct.call(scope, undefined, &[what, with, new_target])
        });
    match scope.get_slot::<Gate>() {
        Some(gate) => {
            let memory = &gate.running.control.memory;
            memory.table.is_made(memory.tenant(), made.is_none());
        }
        None => wasm_places::this_thread_makes_none(),
    }
    // Else V8 throws on what it has thrown.
    if let Some(made) = made {
        result.set(made);
    }
}

/// The outermost constructor of a module or an instance has returned, and with it all that began in it.
fn have_returned(scope: &mut v8::PinScope<'_, '_>) {
    let Some(gate) = scope.get_slot::<Gate>() else {
        return;
    };
    let memory = &gate.running.control.memory;
    if !memory.table.have_returned(memory.tenant()) || memory.is_over() {
        return;
    }
    let running = gate.running.clone();
    // The program pays for that, whoever has opened them. It is once, or what is open and empty is closed after it.
    scope.low_memory_notification();
    wear_out(&running, Mine::wears_out());
}

/// The next programs get another process. What is on its way here can still begin.
fn wear_out(running: &Running, by: Option<u32>) {
    if let Some(by) = by {
        malloc::uncounted(|| {
            running.outlet.worn_out(by);
            spare::keep_none();
        });
    }
}

fn throw(scope: &mut v8::PinScope<'_, '_>, message: String) {
    // Without memory for the error V8 stops the program anyway.
    if let Some(error) = GuestError::ours("RangeError", message).to_exception(scope) {
        scope.throw_exception(error);
    }
}

/// What programs have added to V8's types.
#[derive(Default)]
struct Added {
    /// The type sections V8 has seen. Those add nothing the second time, so a module that is run again and
    /// again wears nothing out.
    sections: HashSet<u64>,
    all: usize,
    by_tenant: HashMap<u32, usize>,
}

static ADDED: Mutex<Option<Added>> = Mutex::new(None);

/// With a key that no program knows.
fn hasher() -> impl Hasher {
    static KEY: OnceLock<RandomState> = OnceLock::new();
    KEY.get_or_init(RandomState::new).build_hasher()
}

/// If that wears the process out, whose programs have added the most.
fn add_types(tenant: u32, weight: usize, seen_as: Option<u64>) -> Option<u32> {
    if weight == 0 {
        return None;
    }
    let mut added = ADDED.lock().unwrap_or_else(PoisonError::into_inner);
    let added = added.get_or_insert_default();
    if seen_as.is_some_and(|types| !added.sections.insert(types)) {
        return None;
    }
    // `Added` stays small too, however tiny the sections are.
    let weight = weight + 2 * size_of::<u64>();
    let before = added.all;
    added.all += weight;
    *added.by_tenant.entry(tenant).or_default() += weight;
    let is_now = before < WORN_OUT_AT && added.all >= WORN_OUT_AT;
    let amounts = added
        .by_tenant
        .iter()
        .map(|(&tenant, &amount)| (tenant, amount));
    if is_now { malloc::most(amounts) } else { None }
}

impl Gate {
    /// V8 cannot be stopped in what follows, and holds a lock of the whole process now and then. A program that has to stop
    /// could be lost there with it. It is about to end, so nobody misses this.
    fn refuse_if_over(&self) -> Result<(), String> {
        if self.running.control.memory.is_over() {
            return Err("the program has to stop, so it can use no more of WebAssembly".into());
        }
        Ok(())
    }

    fn count_imports(&self, more: usize) -> Result<(), String> {
        if more > MAX_IMPORTS_AT_ONCE {
            return Err(format!(
                "too many WebAssembly imports: one instance can have {MAX_IMPORTS_AT_ONCE}"
            ));
        }
        let imports = self.imports.get().saturating_add(more);
        if imports > MAX_IMPORTS {
            return Err(format!(
                "too many WebAssembly imports: all instances of a program together can have {MAX_IMPORTS}"
            ));
        }
        self.begin(Call::instance(more))?;
        self.imports.set(imports);
        Ok(())
    }

    fn count_functions(&self, more: usize, more_later: usize) -> Result<(), String> {
        let functions = self.functions.get().saturating_add(more);
        if functions > MAX_FUNCTIONS {
            return Err(format!(
                "too many WebAssembly functions: all modules of a program together can have {MAX_FUNCTIONS}"
            ));
        }
        let later = self.later.get().saturating_add(more_later);
        if later > MAX_LATER {
            return Err(
                "too many or too long names in WebAssembly modules: those of the functions in all modules of a program \
                 together can take 120 MiB. Names of imports and exports count too. A module without the section `name` \
                 needs less, and so do fewer or shorter names"
                    .into(),
            );
        }
        self.begin(Call::module(more))?;
        self.functions.set(functions);
        self.later.set(later);
        Ok(())
    }

    /// If it is refused, that is not for the bound of the program. So its places do not count for it.
    fn begin(&self, call: Call) -> Result<(), String> {
        let memory = &self.running.control.memory;
        match memory.table.begin(memory.tenant(), call) {
            Ok(()) => (),
            Err(Refused::ByItself) => {
                return Err(
                    "no room for more WebAssembly functions beside the modules and instances that this program is \
                     still making. Make this one when those are made"
                        .into(),
                );
            }
            Err(Refused::WornOut { by }) => {
                wear_out(&self.running, by);
                return Err(
                    "no room for more WebAssembly functions in this process. It takes no new programs now, so \
                     if this program is run again it gets another process"
                        .into(),
                );
            }
        }
        // It can have waited.
        self.refuse_if_over()
    }

    /// `seen_as`: what stands for the same types in `Added::sections`.
    fn count_types(&self, weight: usize, seen_as: Option<u64>) -> Result<(), String> {
        let types = self.types.get().saturating_add(weight);
        if types > MAX_TYPES {
            return Err(
                "too many WebAssembly types: V8 keeps them for the whole process, so a program can \
                 define about 26,000, or 1,008 tags"
                    .into(),
            );
        }
        self.types.set(types);
        // Others wait for the lock, and the program must not be lost with it.
        malloc::uncounted(|| {
            let worn_out_by = add_types(self.running.tenant(), weight, seen_as);
            if let Some(tenant) = worn_out_by {
                self.running.wear_out(tenant);
            }
        });
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::counts;
    use crate::run::tests::is_alone;

    thread_local! {
        /// How often a program of this thread has asked whether it can go on, and could not.
        pub(crate) static STAYS: Cell<u32> = const { Cell::new(0) };
    }

    /// Nobody else ends the programs of these tests.
    pub(super) fn stays(scope: &mut v8::PinScope<'_, '_>) {
        STAYS.set(STAYS.get() + 1);
        if STAYS.get() == 3 {
            scope.terminate_execution();
        }
    }

    /// Else each run would compile it when it opens `WebAssembly`, and no count of ours would tell.
    #[test]
    fn the_form_has_all_that_opening_needs() {
        if !is_alone("wasm::tests::the_form_has_all_that_opening_needs") {
            return;
        }
        let compiled_to_open = || {
            let isolate = &mut counts::isolate(v8::CreateParams::default());
            v8::scope!(let scope, isolate);
            let context = counts::context(scope);
            let scope = &mut v8::ContextScope::new(scope, context);
            let opener = OPENER.function(scope).unwrap();
            let bytecode = |scope: &mut v8::PinScope<'_, '_>| {
                let statistics = scope.get_heap_code_and_metadata_statistics().unwrap();
                statistics.bytecode_and_metadata_size()
            };
            let before = bytecode(scope);
            call(scope, opener).unwrap();
            bytecode(scope) - before
        };
        // Also without a form: V8 compiles it with the script.
        assert_eq!(compiled_to_open(), 0);
        {
            let isolate = &mut counts::isolate(v8::CreateParams::default());
            v8::scope!(let scope, isolate);
            let context = counts::context(scope);
            make_form(&mut v8::ContextScope::new(scope, context)).unwrap();
        }
        assert_eq!(compiled_to_open(), 0);
        let counts = counts::counts();
        assert_eq!((counts.compiles, counts.own_forms_used), (2, 1));
    }
}
