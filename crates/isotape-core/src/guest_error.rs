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

const UNREADABLE: &str = "<an error whose message cannot be read without running its code>";

pub(crate) fn read(
    scope: &v8::PinScope<'_, '_>,
    thrown: v8::Local<v8::Value>,
    message: v8::Local<v8::Message>,
) -> GuestError {
    if thrown.is_native_error() {
        // `message` is about the last `throw`, the error's own about where it was made.
        let message = v8::Exception::create_message(scope, thrown);
        let stack = stack(scope, thrown, message);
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
    let text = cut(scope, message.get(scope), PREFIX.len() + LONGEST_TEXT);
    let text = match text.strip_prefix(PREFIX).unwrap_or(&text) {
        "" if thrown.is_object() => UNREADABLE,
        text => text,
    };
    GuestError {
        name: String::new(),
        message: text.to_owned(),
        stack: stack(scope, thrown, message),
        code: Code::None,
    }
}

/// The value of a data property of `object` or of what it inherits from. `None` if there is
/// none, or if looking would run code.
fn data<'s>(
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
        line: message.get_line_number(scope).filter(|&line| line > 0)?,
        column: message.get_start_column() + 1,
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
        for index in 0..trace.get_frame_count() {
            if let Some(frame) = trace.get_frame(scope, index) {
                calls.push(Line {
                    function: frame.get_function_name(scope),
                    script: frame.get_script_name(scope),
                    line: frame.get_line_number(),
                    column: frame.get_column(),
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
    line: usize,
    column: usize,
}

impl Line<'_> {
    fn is_at(&self, other: &Self) -> bool {
        let is_same_script = match (self.script, other.script) {
            (Some(one), Some(other)) => one.strict_equals(other.into()),
            (one, other) => one.is_none() && other.is_none(),
        };
        is_same_script && (self.line, self.column) == (other.line, other.column)
    }

    /// Whether there was room for the line.
    fn append_to(self, stack: &mut String, scope: &v8::PinScope<'_, '_>) -> bool {
        let name = |name: Option<v8::Local<v8::String>>| match name {
            Some(name) if name.length() > 0 => cut(scope, name, LONGEST_NAME),
            _ => "<anonymous>".to_owned(),
        };
        let separator = if stack.is_empty() { "" } else { "\n" };
        let line = format!(
            "{separator}at {} ({}:{}:{})",
            name(self.function),
            name(self.script),
            self.line,
            self.column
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
