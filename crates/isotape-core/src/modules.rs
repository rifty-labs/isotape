//! The modules a program may import: found by their exact name, compiled when first needed.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

use isotape_protocol::Str;

use crate::code;
use crate::codec;
use crate::counts;
use crate::guest_error;
use crate::heap;
use crate::kept_text::{Base, KeptText};
use crate::malloc;
use crate::ops::Handler;
use crate::outcome::GuestError;
use crate::run::{End, RunState, why};
use crate::text::Text;

/// Lives in a slot of the isolate.
pub(crate) struct Modules {
    texts: HashMap<Name, KeptText>,
    /// What compiled forms have to be made from to be used here. `None`: they are neither used nor made.
    base: Option<Base>,
    /// Compiled here without a form. V8 gives the script of a module only before that has run.
    without_form: RefCell<Vec<(KeptText, v8::Global<v8::UnboundModuleScript>)>>,
    /// No name is longer; a longer one is not copied out of the heap to look.
    longest: usize,
    compiled: RefCell<HashMap<Name, v8::Global<v8::Module>>>,
    /// What `import()` of these gave when the module had to wait for something itself.
    waited: RefCell<HashMap<Name, v8::Global<v8::Promise>>>,
}

/// UTF-16, so that two names are the same exactly when JavaScript says so.
type Name = Box<[u16]>;

fn name_of(text: Str<'_>) -> Name {
    match text {
        Str::OneByte(bytes) => bytes.iter().map(|&byte| byte.into()).collect(),
        Str::TwoByte(bytes) => bytes
            .as_chunks()
            .0
            .iter()
            .map(|&pair| u16::from_ne_bytes(pair))
            .collect(),
    }
}

impl Modules {
    pub(crate) fn new(texts: &[(Text, KeptText)], base: Option<Base>) -> Self {
        // Like the message they came in: no work of the program.
        let texts: HashMap<Name, KeptText> = malloc::uncounted(|| {
            texts
                .iter()
                .map(|(name, text)| (name_of(name.as_str()), text.clone()))
                .collect()
        });
        Self {
            longest: texts.keys().map(|name| name.len()).max().unwrap_or(0),
            texts,
            base,
            without_form: RefCell::default(),
            compiled: RefCell::default(),
            waited: RefCell::default(),
        }
    }

    fn compiled<'s>(
        &self,
        scope: &v8::PinScope<'s, '_>,
        name: &Name,
    ) -> Option<v8::Local<'s, v8::Module>> {
        let compiled = self.compiled.borrow();
        compiled
            .get(name)
            .map(|module| v8::Local::new(scope, module))
    }
}

fn modules<'a>(scope: &'a v8::PinScope<'_, '_>) -> &'a Modules {
    scope
        .get_slot()
        .expect("set before the main module is compiled")
}

/// Why a module was not compiled.
struct Failure {
    /// The stack of an error is its place in the modules, without the calls that led to an `import()`.
    end: End,
    /// What V8 threw.
    thrown: Option<v8::Global<v8::Value>>,
}

impl From<End> for Failure {
    fn from(end: End) -> Self {
        Self { end, thrown: None }
    }
}

impl From<GuestError> for Failure {
    fn from(error: GuestError) -> Self {
        End::Error(error).into()
    }
}

/// Compiles `code` and all it imports. Nothing has run then. `name` stands for it in stack traces.
pub(crate) fn load_main<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    code: &KeptText,
    name: &str,
) -> Result<v8::Local<'s, v8::Module>, End> {
    let name = Text::from(name);
    let module = compile(scope, code, &name).map_err(|failure| failure.end)?;
    load_imports(scope, module, name).map_err(|failure| failure.end)?;
    Ok(module)
}

fn compile<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    text: &KeptText,
    name: &Text,
) -> Result<v8::Local<'s, v8::Module>, Failure> {
    let base = modules(scope).base.clone();
    // Has to stay until V8 has read it.
    let form = base.as_ref().and_then(|base| text.form(base));
    v8::tc_scope!(let caught, scope);
    // Both are strings of the message format, which has none longer than V8 can make.
    let (Some(source), Some(name)) = (
        codec::string(caught, text.text().as_str(), v8::NewStringType::Normal),
        codec::string(caught, name.as_str(), v8::NewStringType::Normal),
    ) else {
        return Err(End::error("RangeError", "the source is longer than V8 can take").into());
    };
    let origin = v8::ScriptOrigin::new(
        caught,
        name.into(),
        0,
        0,
        false,
        0,
        None,
        false,
        false,
        true,
        None,
    );
    let compiled = match &form {
        None => {
            let mut source = v8::script_compiler::Source::new(source, Some(&origin));
            counts::module(caught, &mut source)
        }
        Some(form) => {
            let form = v8::CachedData::new(form);
            let mut source =
                v8::script_compiler::Source::new_with_cached_data(source, Some(&origin), form);
            let (module, is_taken) = counts::module_from_a_form(caught, &mut source);
            if !is_taken {
                text.was_refused();
            }
            module
        }
    };
    match compiled {
        Some(module) => {
            if base.is_some() && form.is_none() {
                let script = module.get_unbound_module_script(caught);
                let kept = (text.clone(), v8::Global::new(caught, script));
                modules(caught).without_form.borrow_mut().push(kept);
            }
            Ok(module)
        }
        None => {
            let thrown = caught.exception().filter(|_| !caught.has_terminated());
            let place = caught
                .message()
                .and_then(|message| guest_error::place_in_words(caught, message));
            let thrown = thrown.map(|thrown| v8::Global::new(caught, thrown));
            let mut end = why(caught);
            if let (End::Error(error), Some(place)) = (&mut end, place) {
                error.stack = place;
            }
            Err(Failure { end, thrown })
        }
    }
}

/// Compiles what `module`, whose name is `name`, imports, and what that imports, and so on.
fn load_imports(
    scope: &mut v8::PinScope<'_, '_>,
    module: v8::Local<v8::Module>,
    name: Text,
) -> Result<(), Failure> {
    v8::scope!(let scope, scope);
    let running = scope
        .get_slot::<RefCell<RunState>>()
        .map(|state| state.borrow().running.clone())
        .expect("set before the program is compiled");
    let mut seen = HashSet::new();
    let mut waiting = vec![(v8::Local::new(scope, module), name)];
    while let Some((module, name)) = waiting.pop() {
        let requests = module.get_module_requests();
        for index in 0..requests.length() {
            // V8 does not look while it compiles, and there can be very many modules.
            if running.control.is_stopped() {
                return Err(End::Stopped.into());
            }
            let request = requests
                .get(scope, index)
                .expect("the index is below the length")
                .cast::<v8::ModuleRequest>();
            let wanted = plain_import(
                request.get_phase(),
                request.get_import_attributes().length(),
            )
            .and_then(|()| find(scope, request.get_specifier()));
            let (key, text) = wanted.map_err(|mut error| {
                let place = module.source_offset_to_location(request.get_source_offset());
                error.stack = format!(
                    "at {name}:{}:{}",
                    place.get_line_number() + 1,
                    place.get_column_number() + 1
                );
                error
            })?;
            let name = in_text(scope, request.get_specifier());
            let module = compile_once(scope, &key, &text, &name)?;
            // An earlier `import()` may have compiled it and then failed at what it imports.
            if module.get_status() == v8::ModuleStatus::Uninstantiated && seen.insert(key) {
                waiting.push((module, name));
            }
        }
    }
    Ok(())
}

fn compile_once<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    key: &Name,
    text: &KeptText,
    name: &Text,
) -> Result<v8::Local<'s, v8::Module>, Failure> {
    if let Some(module) = modules(scope).compiled(scope, key) {
        return Ok(module);
    }
    let module = compile(scope, text, name)?;
    let kept = v8::Global::new(scope, module);
    let mut compiled = modules(scope).compiled.borrow_mut();
    compiled.insert(key.clone(), kept);
    Ok(module)
}

/// Tenants for whom a form is being made.
static MAKING: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// Forms are made only if no more than this is on the heap, without the area for small new objects, which has
/// [16 MiB](crate::Limits::young_heap_bytes) at most. V8 cannot be stopped while it makes a form, and neither the
/// length of the text nor the time of the run says how long that takes: a text of 28 KB can give its functions names
/// of a million parts, which is quickly done, and V8 writes each part.
///
/// But it writes each object once for a form, as it is on the heap and with a few bytes about it. There is one
/// exception: the address of a source map is a part of the text there and written in full. It is no longer than the
/// text, which is on the heap too. So this bounds the time, and what V8 takes from `malloc`, for any text. It counts
/// all there is, not what the program added: a form can get to strings that were there before, in a state or an
/// input.
///
/// Modules can share such strings, and each form has its own copy. So once the forms made after one run have more than
/// this together, no other is made.
const MOST_ON_THE_HEAP: usize = 16 << 20;

/// V8 takes less than this from `malloc` for a form: the most we saw was 88 MiB, for a function that is not called and has a
/// list of 839,000 numbers. How deep that lies in other objects makes a difference: the list alone took 77 MiB, and inside of 24
/// objects 86. Most of it is V8's table of the objects it has written, which has just doubled then. It doubles again at twice as
/// many, and those do not fit into [`MOST_ON_THE_HEAP`].
const MOST_FOR_A_FORM: usize = 96 << 20;

/// Garbage included. New objects too, if they are large: V8 has no fixed bound for those.
fn heap_bytes(isolate: &mut v8::Isolate) -> usize {
    (0..isolate.number_of_heap_spaces())
        .filter_map(|at| isolate.get_heap_space_statistics(at))
        .filter(|space| space.space_name() != c"new_space")
        .map(|space| space.space_used_size())
        .sum()
}

/// For tests: happens once, after the next form that is made.
#[cfg(test)]
pub(crate) static AFTER_A_FORM: Mutex<Option<fn()>> = Mutex::new(None);

/// The texts of a run whose compiled forms are to be made. Until this goes, no others are made for its tenant.
pub(crate) struct Forms {
    tenant: u32,
    base: Base,
    texts: Vec<(KeptText, v8::Global<v8::UnboundModuleScript>)>,
}

/// The program of this isolate came to its result, which is not said yet. What there is to do for [`Forms::make`] after that,
/// if anything. The service has to know of it before: it is work on a thread of the tenant, so the run keeps its place among
/// those that its tenant may have at once until it is done.
///
/// A run that found all its forms looks at nothing here, and one of a new text only at the text.
pub(crate) fn forms_to_make(scope: &mut v8::PinScope<'_, '_>, tenant: u32) -> Option<Forms> {
    let base = modules(scope).base.clone()?;
    let is_one_wanted =
        (modules(scope).without_form.borrow().iter()).any(|(text, _)| text.may_want_form(&base));
    if !is_one_wanted || !may_make_forms(scope) {
        return None;
    }
    {
        let mut making = making();
        if making.contains(&tenant) {
            return None;
        }
        // Under a lock that all runs share.
        malloc::uncounted(|| making.push(tenant));
    }
    Some(Forms {
        tenant,
        base,
        texts: each_text_once(scope),
    })
}

/// Instead of [`Forms::make`] if there is nothing to make: the texts came once more.
pub(crate) fn texts_came(scope: &mut v8::PinScope<'_, '_>) {
    let texts = each_text_once(scope);
    if texts.is_empty() || !may_make_forms(scope) {
        return;
    }
    if let Some(base) = &modules(scope).base {
        for (text, _) in texts {
            text.came(base);
        }
    }
}

fn may_make_forms(isolate: &mut v8::Isolate) -> bool {
    heap_bytes(isolate) <= MOST_ON_THE_HEAP && is_room_for_a_form()
}

/// No form is begun while a run waits for the heap of this one, or the next one could, if it is for the room in all. Nor if V8 could be refused memory
/// for it: the thread is lost then, and the process goes with all runs in it. Nor if the room for machine code gets short: the
/// isolate has some, and nobody can stop it.
fn is_room_for_a_form() -> bool {
    heap::is_half_free()
        && !heap::may_wait_for_a_piece()
        && code::is_enough_for_all()
        && malloc::would_fit_after_the_end(MOST_FOR_A_FORM)
}

fn each_text_once(
    scope: &mut v8::PinScope<'_, '_>,
) -> Vec<(KeptText, v8::Global<v8::UnboundModuleScript>)> {
    let mut texts = modules(scope).without_form.take();
    // A text with two names came once.
    texts.sort_unstable_by_key(|(text, _)| text.address());
    texts.dedup_by_key(|(text, _)| text.address());
    texts
}

fn making() -> MutexGuard<'static, Vec<u32>> {
    MAKING.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Forms {
    /// Makes the forms that the next runs of the program start from, on the processor time of nobody's limit. What V8 takes
    /// from `malloc` for it counts as the program's. What is not done now, a later run does.
    pub(crate) fn make(mut self, scope: &mut v8::PinScope<'_, '_>) {
        let mut written = 0;
        for (text, script) in std::mem::take(&mut self.texts) {
            if written > MOST_ON_THE_HEAP || !is_room_for_a_form() {
                break;
            }
            if !text.wants_form(&self.base) {
                continue;
            }
            v8::scope!(let scope, scope);
            let form = counts::form(&v8::Local::new(scope, script));
            let form = form.as_deref().map(|form| &**form);
            written += form.map_or(0, <[u8]>::len);
            text.keep(&self.base, form);
            #[cfg(test)]
            if let Some(then) = AFTER_A_FORM.lock().unwrap().take() {
                then();
            }
        }
    }
}

impl Drop for Forms {
    fn drop(&mut self) {
        making().retain(|&other| other != self.tenant);
    }
}

fn in_text(scope: &v8::PinScope<'_, '_>, name: v8::Local<v8::String>) -> Text {
    Text::from(name.to_rust_string_lossy(scope))
}

/// The text of the module a program asks for.
fn find(
    scope: &v8::PinScope<'_, '_>,
    specifier: v8::Local<v8::String>,
) -> Result<(Name, KeptText), GuestError> {
    let modules = modules(scope);
    let length = specifier.length();
    if length <= modules.longest {
        let name = units(scope, specifier);
        if let Some(text) = modules.texts.get(&name) {
            return Ok((name, text.clone()));
        }
    }
    let mut start = vec![0; length.min(200)];
    specifier.write_v2(scope, 0, &mut start, v8::WriteFlags::empty());
    let cut = if length > start.len() { "…" } else { "" };
    Err(GuestError::ours(
        "Error",
        format!(
            "Cannot find the module \"{}{cut}\". A program can import only what `modules` holds, \
             by its exact name.",
            String::from_utf16_lossy(&start)
        ),
    ))
}

fn units(scope: &v8::PinScope<'_, '_>, text: v8::Local<v8::String>) -> Name {
    let mut units = vec![0; text.length()].into_boxed_slice();
    text.write_v2(scope, 0, &mut units, v8::WriteFlags::empty());
    units
}

/// `import … with { … }`, `import source` and `import defer` would mean something else than the
/// import they look like.
fn plain_import(phase: v8::ModuleImportPhase, attributes: usize) -> Result<(), GuestError> {
    if phase == v8::ModuleImportPhase::kEvaluation && attributes == 0 {
        return Ok(());
    }
    Err(GuestError::ours(
        "SyntaxError",
        "Only plain imports work here: no `with { … }`, no `import source` and no `import defer`."
            .into(),
    ))
}

/// Links the modules. All of them were compiled by [`load_imports`].
pub(crate) fn instantiate(
    scope: &mut v8::PinScope<'_, '_>,
    module: v8::Local<v8::Module>,
) -> Result<(), End> {
    v8::tc_scope!(let caught, scope);
    match module.instantiate_module(caught, resolve) {
        Some(true) => Ok(()),
        _ => Err(why(caught)),
    }
}

fn resolve<'s>(
    context: v8::Local<'s, v8::Context>,
    specifier: v8::Local<'s, v8::String>,
    _: v8::Local<'s, v8::FixedArray>,
    _: v8::Local<'s, v8::Module>,
) -> Option<v8::Local<'s, v8::Module>> {
    // SAFETY: V8 calls this with the context it links the modules in.
    v8::callback_scope!(unsafe scope, context);
    let name = units(scope, specifier);
    modules(scope).compiled(scope, &name)
}

/// `import()`. The modules are found and compiled at once, so that an error has the place of the call.
/// They are linked and run in a job, as the language says: now one of them may be running, and V8 ends
/// the process if it is asked to run it again.
pub(crate) fn import<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    _: v8::Local<'s, v8::Data>,
    _: v8::Local<'s, v8::Value>,
    specifier: v8::Local<'s, v8::String>,
    attributes: v8::Local<'s, v8::FixedArray>,
) -> Option<v8::Local<'s, v8::Promise>> {
    let loaded = match plain_import(v8::ModuleImportPhase::kEvaluation, attributes.length()) {
        Err(error) => Err(error.into()),
        Ok(()) => match find(scope, specifier) {
            Err(error) => return missing(scope, specifier, error),
            Ok((key, text)) => load(scope, specifier, key, text),
        },
    };
    let resolver = v8::PromiseResolver::new(scope)?;
    match loaded {
        Ok(()) => {
            let import = v8::Array::new_with_elements(scope, &[resolver.into(), specifier.into()]);
            let job = v8::Function::builder(run_import)
                .data(import.into())
                .build(scope)?;
            scope.enqueue_microtask(job);
        }
        Err(Failure {
            end: End::Error(error),
            thrown,
        }) => {
            let thrown = match thrown {
                Some(thrown) => v8::Local::new(scope, thrown),
                None => error.to_exception(scope)?,
            };
            // An error of `import()` itself has none: its place is the call.
            if !error.stack.is_empty() {
                guest_error::set_place(scope, thrown, &error.stack)?;
            }
            resolver.reject(scope, thrown)?;
        }
        // V8 goes on with the termination. If it has not seen the order to stop yet, it needs an
        // exception until then: it takes one for granted when we return nothing.
        Err(_) => {
            if !scope.is_execution_terminating() {
                let nothing = v8::undefined(scope).into();
                scope.throw_exception(nothing);
            }
            return None;
        }
    }
    Some(resolver.get_promise(scope))
}

/// Tells the program's handler first. What that throws is what the promise rejects with then.
fn missing<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    specifier: v8::Local<'s, v8::String>,
    error: GuestError,
) -> Option<v8::Local<'s, v8::Promise>> {
    let mut reason = None;
    if let Some(handler) = Handler::MissingImport.get(scope) {
        v8::tc_scope!(let caught, scope);
        let undefined = v8::undefined(caught);
        if handler
            .call(caught, undefined.into(), &[specifier.into()])
            .is_none()
        {
            if caught.has_terminated() {
                return None;
            }
            reason = caught.exception();
        }
    }
    let reason = match reason {
        Some(reason) => reason,
        None => error.to_exception(scope)?,
    };
    let resolver = v8::PromiseResolver::new(scope)?;
    resolver.reject(scope, reason)?;
    Some(resolver.get_promise(scope))
}

fn load(
    scope: &mut v8::PinScope<'_, '_>,
    specifier: v8::Local<v8::String>,
    key: Name,
    text: KeptText,
) -> Result<(), Failure> {
    let name = in_text(scope, specifier);
    let module = compile_once(scope, &key, &text, &name)?;
    if module.get_status() == v8::ModuleStatus::Uninstantiated {
        load_imports(scope, module, name)?;
    }
    Ok(())
}

/// The data of the functions below is an array that the program cannot reach: the resolver of the
/// promise that `import()` gave, and the name of the module or its namespace.
fn parts<'s>(
    scope: &v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Option<(v8::Local<'s, v8::PromiseResolver>, v8::Local<'s, v8::Value>)> {
    let import = args.data().cast::<v8::Array>();
    let resolver = import.get_index(scope, 0)?;
    // SAFETY: `import` and `run_import` put a resolver there, and the program cannot reach the array.
    let resolver = unsafe { v8::Local::<v8::PromiseResolver>::cast_unchecked(resolver) };
    Some((resolver, import.get_index(scope, 1)?))
}

fn run_import<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: v8::FunctionCallbackArguments<'s>,
    _: v8::ReturnValue,
) {
    let Some((resolver, specifier)) = parts(scope, &args) else {
        return;
    };
    let name = units(scope, specifier.cast());
    let Some(module) = modules(scope).compiled(scope, &name) else {
        return;
    };
    let failed = {
        v8::tc_scope!(let caught, scope);
        match link_and_run(caught, resolver, module, name) {
            Some(()) => return,
            // V8 goes on with it. Rejecting would give the program another turn.
            None if caught.has_terminated() => return,
            None => caught.exception(),
        }
    };
    if let Some(error) = failed {
        resolver.reject(scope, error);
    }
}

/// The name of a module that an `import()` still waits for. V8 cannot store that: its own functions would
/// go on with the module, which is not in the state, and [`give_namespace`] is not a function a state may hold.
pub(crate) fn unfinished_import(scope: &v8::PinScope<'_, '_>) -> Option<String> {
    let waited = modules(scope).waited.borrow();
    waited
        .iter()
        .find(|(_, promise)| v8::Local::new(scope, *promise).state() == v8::PromiseState::Pending)
        .map(|(name, _)| String::from_utf16_lossy(name))
}

fn link_and_run<'s>(
    scope: &v8::PinScope<'s, '_>,
    resolver: v8::Local<'s, v8::PromiseResolver>,
    module: v8::Local<'s, v8::Module>,
    name: Name,
) -> Option<()> {
    if module.get_status() == v8::ModuleStatus::Uninstantiated {
        module.instantiate_module(scope, resolve)?;
    }
    let evaluated = module.evaluate(scope)?.cast::<v8::Promise>();
    if evaluated.state() == v8::PromiseState::Pending {
        let kept = v8::Global::new(scope, evaluated);
        modules(scope).waited.borrow_mut().insert(name, kept);
    }
    let data = [resolver.into(), module.get_module_namespace()];
    let data = v8::Array::new_with_elements(scope, &data).into();
    let give = v8::Function::builder(give_namespace)
        .data(data)
        .build(scope)?;
    let fail = v8::Function::builder(give_error).data(data).build(scope)?;
    // V8's own `then`: it asks nothing the program put on `Promise.prototype`.
    evaluated.then2(scope, give, fail).map(|_| ())
}

fn give_namespace<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: v8::FunctionCallbackArguments<'s>,
    _: v8::ReturnValue,
) {
    if let Some((resolver, namespace)) = parts(scope, &args) {
        resolver.resolve(scope, namespace);
    }
}

fn give_error<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: v8::FunctionCallbackArguments<'s>,
    _: v8::ReturnValue,
) {
    if let Some((resolver, _)) = parts(scope, &args) {
        resolver.reject(scope, args.get(0));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use isotape_protocol::Violation;

    use super::*;
    use crate::lost::Lost;
    #[cfg(feature = "ptrcomp")]
    use crate::run::tests::is_alone;
    use crate::{Outlet, Program};

    struct End(mpsc::Sender<Vec<u8>>);

    impl Outlet for End {
        fn call(&self, _: u32, _: &mut Vec<u8>) {}
        /// Its thread keeps this for good, so whoever waits for the end of the run has to hear something else.
        fn leaving(&self, why: Lost) {
            let _ = self.0.send(why.reason().into());
        }
        fn worn_out(&self, _: u32) {}
        fn ended(&self, body: Vec<u8>) {
            self.0.send(body).unwrap();
        }
        fn broken(&self, violation: Violation) -> ! {
            panic!("{violation}")
        }
    }

    /// Runs `text`, which gives 7, until nothing of the run is left.
    fn run(text: &KeptText, tenant: u32) {
        let (sender, end) = mpsc::channel();
        crate::start(Program::new(text.clone()).tenant(tenant), End(sender)).unwrap();
        // The outcome 0, and the number as the protocol writes it.
        assert_eq!(end.recv().unwrap()[..3], [0, 4, 14]);
        assert!(end.recv().is_err());
    }

    fn own(tenant: u32) -> Base {
        Base::of(tenant, None)
    }

    #[test]
    fn a_form_that_v8_refuses_is_counted_and_the_text_compiled() {
        let text = KeptText::from("export default 7");
        run(&text, 1);
        run(&text, 1);
        let mut form = text.form(&own(1)).unwrap().to_vec();
        // In V8's head, where it says which version made it.
        form[4] ^= 1;
        text.keep(&own(1), Some(&form));
        let before = counts::counts();
        run(&text, 1);
        run(&text, 1);
        run(&text, 1);
        let after = counts::counts();
        // Once: it was let go.
        assert_eq!(after.forms_refused, before.forms_refused + 1);
        assert!(text.form(&own(1)).is_none());
    }

    /// Why a form has to stay with its text. And if V8 did hash the text at each start from a form, it would give 8 here.
    #[test]
    fn v8_compares_only_the_length_of_a_text_with_its_form() {
        let text = KeptText::from("export default 7");
        run(&text, 2);
        run(&text, 2);
        let form = text.form(&own(2)).unwrap();
        let other = KeptText::from("export default 8");
        other.keep(&own(2), Some(&form));
        run(&other, 2);
    }

    /// That can take longer than others can wait for the room. The watchdog does not know the program any more, so it has to
    /// know that this does not go yet.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn machine_code_does_not_go_before_the_form_is_made() {
        if !is_alone("modules::tests::machine_code_does_not_go_before_the_form_is_made") {
            return;
        }
        /// Says how much is about to go.
        struct Goes(mpsc::Sender<(&'static str, bool)>);
        impl Outlet for Goes {
            fn call(&self, _: u32, _: &mut Vec<u8>) {}
            fn leaving(&self, _: Lost) {}
            fn worn_out(&self, _: u32) {}
            fn ended(&self, _: Vec<u8>) {
                self.0.send(("ended", code::tests::going() > 0)).unwrap();
            }
            fn back(&self) {
                self.0.send(("back", code::tests::going() > 0)).unwrap();
            }
            fn broken(&self, violation: Violation) -> ! {
                panic!("{violation}")
            }
        }
        // V8 makes machine code for an expression when it is used once more.
        let text = KeptText::from(
            "const it = /a+b/; for (let i = 0; i < 9; i++) it.test('aab'); export default 7",
        );
        let says = || {
            let (says, hears) = mpsc::channel();
            crate::start(Program::new(text.clone()), Goes(says)).unwrap();
            hears.iter().collect::<Vec<_>>()
        };
        assert_eq!(says(), [("ended", true)]);
        assert_eq!(says(), [("ended", false), ("back", true)]);
        assert_eq!(says(), [("ended", true)]);
    }

    /// Its isolate would keep what it has of that until the form is made, and nobody could stop it.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn no_form_is_made_while_the_room_for_machine_code_gets_short() {
        if !is_alone("modules::tests::no_form_is_made_while_the_room_for_machine_code_gets_short") {
            return;
        }
        let text = KeptText::from("export default 7");
        let others = code::Code::default();
        others.fill_for_tests();
        run(&text, 1);
        run(&text, 1);
        assert!(text.form(&own(1)).is_none());
        others.end(63);
        run(&text, 1);
        run(&text, 1);
        assert!(text.form(&own(1)).is_some());
    }

    /// Or a run that needs one could wait for all forms of a program that has ended, and not only for the one that is being made.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn no_form_is_made_while_a_run_may_wait_for_a_large_piece() {
        if !is_alone("modules::tests::no_form_is_made_while_a_run_may_wait_for_a_large_piece") {
            return;
        }
        let text = KeptText::from("export default 7");
        run(&text, 1);
        heap::tests::leave_no_large_piece();
        let waits = heap::Claim::new(8 << 20, heap::Held::default()).unwrap();
        run(&text, 1);
        run(&text, 1);
        assert!(text.form(&own(1)).is_none());
        // Or one program that leaves none would keep all others from having forms.
        drop(waits);
        run(&text, 1);
        run(&text, 1);
        assert!(text.form(&own(1)).is_some());
    }

    #[test]
    fn a_tenant_has_one_form_made_at_a_time_and_holds_up_no_other() {
        let [one, other] = ["export default 7", "export default 7"].map(KeptText::from);
        MAKING.lock().unwrap().push(100);
        for _ in 0..3 {
            run(&one, 100);
            run(&other, 101);
        }
        assert!(one.form(&own(100)).is_none());
        assert!(other.form(&own(101)).is_some());
        MAKING.lock().unwrap().retain(|&tenant| tenant != 100);
        run(&one, 100);
        run(&one, 100);
        assert!(one.form(&own(100)).is_some());
        assert!(!MAKING.lock().unwrap().contains(&100));
    }
}
