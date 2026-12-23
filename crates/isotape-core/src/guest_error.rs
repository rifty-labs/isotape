//! Reads an uncaught error without running guest code.
//!
//! V8 describes a thrown value for its own messages without calling getters, `toString` or
//! Proxy traps, and keeps the stack as data. Everything here is read from there.

use std::fmt::Write;

use crate::outcome::{GuestError, GuestErrorKind};

/// Longer text is not copied out: a program could make the host hold a lot of it.
const LONGEST_MESSAGE: usize = 16 * 1024;
const LONGEST_NAME: usize = 256;

pub(crate) fn read(
    scope: &v8::PinScope<'_, '_>,
    kind: GuestErrorKind,
    message: v8::Local<v8::Message>,
) -> GuestError {
    let text = bounded(scope, message.get(scope), LONGEST_MESSAGE);
    let text = match text.strip_prefix("Uncaught ").unwrap_or(&text) {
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
                line.append_to(&mut stack, scope);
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
    fn append_to(self, stack: &mut String, scope: &v8::PinScope<'_, '_>) {
        let name = |name: Option<v8::Local<v8::String>>| match name {
            Some(name) if name.length() > 0 => bounded(scope, name, LONGEST_NAME),
            _ => "<anonymous>".to_owned(),
        };
        let separator = if stack.is_empty() { "" } else { "\n" };
        // Writing to a `String` cannot fail.
        let _ = write!(
            stack,
            "{separator}at {} ({}:{}:{})",
            name(self.function),
            name(self.script),
            self.line,
            self.column
        );
    }
}

fn bounded(scope: &v8::PinScope<'_, '_>, text: v8::Local<v8::String>, longest: usize) -> String {
    let length = text.length();
    if length > longest {
        return format!("<{length} characters, too long to report>");
    }
    text.to_rust_string_lossy(scope)
}
