//! Reads an uncaught error without running guest code.
//!
//! V8 describes a thrown value for its own messages without calling getters, `toString` or
//! Proxy traps, and keeps the stack as data. The parts of a real error are read from data
//! properties only.

use isotape_protocol::Code;

use crate::outcome::{GuestError, LONGEST_TEXT};

const LONGEST_NAME: usize = 256;

/// V8 puts it before the text of every error.
const PREFIX: &str = "Uncaught ";

/// The message of the error that V8 throws when a program has used up its stack.
const OVERFLOW: &str = "Maximum call stack size exceeded";

const UNREADABLE: &str = "<an error whose message cannot be read without running its code>";

pub(crate) fn read(
    scope: &v8::PinScope<'_, '_>,
    thrown: v8::Local<v8::Value>,
    message: v8::Local<v8::Message>,
) -> GuestError {
    let stack = stack(scope, thrown, message);
    if thrown.is_native_error() {
        let error = thrown.cast::<v8::Object>();
        let text = |key| match data(scope, error, key) {
            Some(value) => value
                .try_cast::<v8::String>()
                .ok()
                .map(|text| cut(scope, text, LONGEST_TEXT)),
            None => None,
        };
        let code = match data(scope, error, "code") {
            Some(code) if code.is_string() => {
                Code::Text(cut(scope, code.cast::<v8::String>(), LONGEST_TEXT))
            }
            Some(code) if code.is_number() => Code::Number(code.cast::<v8::Number>().value()),
            _ => Code::None,
        };
        return GuestError {
            name: text("name").unwrap_or_default(),
            message: text("message").unwrap_or_else(|| UNREADABLE.into()),
            stack,
            code,
        };
    }
    let message = match text(scope, thrown, message) {
        text if text.is_empty() && thrown.is_object() => UNREADABLE.into(),
        text => text,
    };
    GuestError {
        name: String::new(),
        message,
        stack,
        code: Code::None,
    }
}

/// The message to [`read`] `thrown` with. `last` is the one that V8 has when it gives us an exception.
///
/// V8 made it at the last `throw`, so it knows the place, which only an error knows itself. But V8 has one message for all
/// exceptions. WebAssembly can catch one, run code that catches another, and throw the first again. Then `last` is that of
/// the other, or there is none.
///
/// The text tells whose it is. If the other has the same one, the place is that of the other: V8 does not say more. And if
/// V8 has no room to put its word before a string, which is then nearly as long as a string can be, the place is lost.
pub(crate) fn message_of<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    thrown: v8::Local<'s, v8::Value>,
    last: Option<v8::Local<'s, v8::Message>>,
) -> v8::Local<'s, v8::Message> {
    let own = v8::Exception::create_message(scope, thrown);
    let Some(last) = last.filter(|_| !thrown.is_native_error()) else {
        return own;
    };
    // V8 copies the text each time, and it may be half of the heap. In a scope of its own the first copy can go before
    // the second is made.
    let own_text = {
        v8::scope!(let scope, scope);
        text(scope, thrown, own)
    };
    let last_text = {
        v8::scope!(let scope, scope);
        said(scope, last)
    };
    if last_text == own_text { last } else { own }
}

/// The text of `thrown`, which is no error, cut. `message` is its own.
fn text(
    scope: &v8::PinScope<'_, '_>,
    thrown: v8::Local<v8::Value>,
    message: v8::Local<v8::Message>,
) -> String {
    match thrown.try_cast::<v8::String>() {
        // V8 would say the same, and copy it for that.
        Ok(thrown) => cut(scope, thrown, LONGEST_TEXT),
        Err(_) => said(scope, message),
    }
}

/// What V8 says in `message`, cut. V8 makes one text in one piece of it, however long it is.
fn said(scope: &v8::PinScope<'_, '_>, message: v8::Local<v8::Message>) -> String {
    let text = cut(scope, message.get(scope), PREFIX.len() + LONGEST_TEXT);
    text.strip_prefix(PREFIX).unwrap_or(&text).to_owned()
}

/// The value of a data property of `object` or of what it inherits from. `None` if there is
/// none, or if looking would run code.
pub(crate) fn data<'s>(
    scope: &v8::PinScope<'s, '_>,
    object: v8::Local<'s, v8::Object>,
    key: &str,
) -> Option<v8::Local<'s, v8::Value>> {
    /// A chain of classes is short; a program can make one of any length.
    const LONGEST_CHAIN: usize = 100;
    let key = v8::String::new(scope, key)?;
    let value = v8::String::new(scope, "value")?;
    let mut object = object;
    for _ in 0..LONGEST_CHAIN {
        if object.is_proxy() {
            return None;
        }
        // An object V8 made just now, with properties of its own; nothing of the program's.
        let found = object.get_own_property_descriptor(scope, key.into())?;
        if let Ok(found) = found.try_cast::<v8::Object>() {
            // A getter has no `value`, and `get` would go on to `Object.prototype`.
            return match found.has_own_property(scope, value.into()) {
                Some(true) => found.get(scope, value.into()),
                _ => None,
            };
        }
        object = object.get_prototype(scope)?.try_cast().ok()?;
    }
    None
}

/// Where an error of `import()` keeps its place in the module. The program cannot see it.
fn place_key<'s>(scope: &v8::PinScope<'s, '_>) -> Option<v8::Local<'s, v8::Private>> {
    let name = v8::String::new(scope, "isotape place")?;
    Some(v8::Private::for_api(scope, Some(name)))
}

/// `error` rejects an `import()`, so its stack begins at the call. `place`, a line of a stack, says
/// where in the modules the mistake is, and goes before it.
pub(crate) fn set_place(
    scope: &v8::PinScope<'_, '_>,
    error: v8::Local<v8::Value>,
    place: &str,
) -> Option<()> {
    let place = v8::String::new(scope, place)?;
    let error = error.try_cast::<v8::Object>().ok()?;
    error.set_private(scope, place_key(scope)?, place.into())?;
    Some(())
}

fn place(scope: &v8::PinScope<'_, '_>, thrown: v8::Local<v8::Value>) -> Option<String> {
    if !thrown.is_native_error() {
        return None;
    }
    let error = thrown.cast::<v8::Object>();
    let place = error.get_private(scope, place_key(scope)?)?;
    let place = place.try_cast::<v8::String>().ok()?;
    Some(cut(scope, place, LONGEST_TEXT))
}

/// The place in the source that `message` is about.
fn place_of<'s>(message: v8::Local<v8::Message>, scope: &v8::PinScope<'s, '_>) -> Option<Line<'s>> {
    Some(Line {
        function: None,
        script: message
            .get_script_resource_name(scope)
            .and_then(|name| name.try_cast().ok()),
        position: Some((
            message.get_line_number(scope).filter(|&line| line > 0)?,
            message.get_start_column() + 1,
        )),
    })
}

/// The same as a line of a stack.
pub(crate) fn place_in_words(
    scope: &v8::PinScope<'_, '_>,
    message: v8::Local<v8::Message>,
) -> Option<String> {
    let mut place = String::new();
    place_of(message, scope)?.append_to(&mut place, scope);
    Some(place)
}

fn stack(
    scope: &v8::PinScope<'_, '_>,
    thrown: v8::Local<v8::Value>,
    message: v8::Local<v8::Message>,
) -> String {
    let mut calls = Vec::new();
    if let Some(trace) = message.get_stack_trace(scope) {
        // Not by the text of `message`: V8 makes it anew, and may have no room for a long one.
        let is_overflow = thrown.is_native_error()
            && data(scope, thrown.cast::<v8::Object>(), "message")
                .and_then(|text| text.try_cast::<v8::String>().ok())
                .is_some_and(|text| cut(scope, text, OVERFLOW.len() + 1) == OVERFLOW);
        for index in 0..trace.get_frame_count() {
            if let Some(frame) = trace.get_frame(scope, index) {
                let function = frame.get_function_name(scope);
                let position = (frame.get_line_number(), frame.get_column());
                // V8 looks for the place of a call only now, needs room on the stack for it, and says 1:1
                // if there was none. That can also be true, of a module and of a text for `eval`, which V8
                // calls "eval". A call in a function with a name is behind the beginning of the function.
                // (Not in the constructor V8 adds to a class without one; if such a class begins a module,
                // its place is lost.)
                let is_inside = function.is_some_and(|name| {
                    name.length() > 0 && !(frame.is_eval() && cut(scope, name, 5) == "eval")
                });
                let is_known = position != (1, 1) || !(is_overflow || is_inside);
                calls.push(Line {
                    function,
                    script: frame.get_script_name(scope),
                    position: is_known.then_some(position),
                });
            }
        }
    }
    let mut stack = String::new();
    if let Some(place) = place(scope, thrown) {
        stack = place;
    } else if let Some(place) = place_of(message, scope)
        // A mistake in a text that the program compiles is not where the calls begin.
        && calls.first().is_none_or(|first| !first.is_at(&place))
        // V8 found no room for this one either.
        && !(place.position == Some((1, 1))
            && calls.first().is_some_and(|first| first.position.is_none()))
    {
        place.append_to(&mut stack, scope);
    }
    for call in calls {
        if !call.append_to(&mut stack, scope) {
            break;
        }
    }
    stack
}

struct Line<'s> {
    function: Option<v8::Local<'s, v8::String>>,
    script: Option<v8::Local<'s, v8::String>>,
    /// Line and column, from 1. `None` if V8 does not know them.
    position: Option<(usize, usize)>,
}

impl Line<'_> {
    fn is_at(&self, other: &Self) -> bool {
        let is_same_script = match (self.script, other.script) {
            (Some(one), Some(other)) => one.strict_equals(other.into()),
            (one, other) => one.is_none() && other.is_none(),
        };
        is_same_script && self.position == other.position
    }

    /// Whether there was room for the line.
    fn append_to(self, stack: &mut String, scope: &v8::PinScope<'_, '_>) -> bool {
        let name = |name: Option<v8::Local<v8::String>>| match name {
            Some(name) if name.length() > 0 => cut(scope, name, LONGEST_NAME),
            _ => "<anonymous>".to_owned(),
        };
        let separator = if stack.is_empty() { "" } else { "\n" };
        let position = match self.position {
            Some((line, column)) => format!(":{line}:{column}"),
            None => String::new(),
        };
        let line = format!(
            "{separator}at {} ({}{position})",
            name(self.function),
            name(self.script),
        );
        let fits = stack.len() + line.len() <= LONGEST_TEXT;
        if fits {
            stack.push_str(&line);
        }
        fits
    }
}

/// The first `longest` UTF-16 units of `text`. Does not flatten a longer text, which would
/// need heap that the program may have used up.
pub(crate) fn cut(
    scope: &v8::PinScope<'_, '_>,
    text: v8::Local<v8::String>,
    longest: usize,
) -> String {
    if text.length() <= longest {
        return text.to_rust_string_lossy(scope);
    }
    let mut units = vec![0; longest];
    text.write_v2(scope, 0, &mut units, v8::WriteFlags::empty());
    String::from_utf16_lossy(&units)
}
