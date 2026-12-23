//! Reads an uncaught error without running guest code.
//!
//! V8 describes a thrown value for its own messages without calling getters, `toString` or
//! Proxy traps, and keeps the stack as data. Everything here is read from there.

use crate::outcome::{GuestError, GuestErrorKind};

/// Longer text is cut, in UTF-16 units: a program could make the host hold a lot of it.
const LONGEST_TEXT: usize = 8192;
const LONGEST_NAME: usize = 256;

/// V8 puts it before the text of every error.
const PREFIX: &str = "Uncaught ";

pub(crate) fn read(
    scope: &v8::PinScope<'_, '_>,
    kind: GuestErrorKind,
    message: v8::Local<v8::Message>,
) -> GuestError {
    let text = cut(scope, message.get(scope), PREFIX.len() + LONGEST_TEXT);
    let text = match text.strip_prefix(PREFIX).unwrap_or(&text) {
        "" => "<an error whose message cannot be read without running its code>".to_owned(),
        text => text.to_owned(),
    };

    let mut stack = String::new();
    if let Some(trace) = message.get_stack_trace(scope) {
        for index in 0..trace.get_frame_count() {
            if let Some(frame) = trace.get_frame(scope, index) {
                let line = Line {
                    function: frame.get_function_name(scope),
                    script: frame.get_script_name(scope),
                    line: frame.get_line_number(),
                    column: frame.get_column(),
                };
                if !line.append_to(&mut stack, scope) {
                    break;
                }
            }
        }
    }
    if stack.is_empty()
        && let Some(line @ 1..) = message.get_line_number(scope)
    {
        let line = Line {
            function: None,
            script: message
                .get_script_resource_name(scope)
                .and_then(|name| name.try_cast().ok()),
            line,
            column: message.get_start_column() + 1,
        };
        line.append_to(&mut stack, scope);
    }
    GuestError {
        kind,
        message: text,
        stack,
    }
}

struct Line<'s> {
    function: Option<v8::Local<'s, v8::String>>,
    script: Option<v8::Local<'s, v8::String>>,
    line: usize,
    column: usize,
}

impl Line<'_> {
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
fn cut(scope: &v8::PinScope<'_, '_>, text: v8::Local<v8::String>, longest: usize) -> String {
    if text.length() <= longest {
        return text.to_rust_string_lossy(scope);
    }
    let mut units = vec![0; longest];
    text.write_v2(scope, 0, &mut units, v8::WriteFlags::empty());
    String::from_utf16_lossy(&units)
}
