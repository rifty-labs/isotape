//! What a run ends in.

use isotape_protocol::{Code, ErrorText};

/// The limit a run was stopped at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Limit {
    /// [`Limits::heap_bytes`](crate::Limits::heap_bytes), the bound on what V8 keeps outside the
    /// heap, or the system had no more memory.
    Memory,
    /// [`Limits::cpu_time`](crate::Limits::cpu_time).
    Cpu,
    /// [`Limits::wall_time`](crate::Limits::wall_time).
    Wall,
    /// The programs of the process held too much together, and this one was chosen to stop.
    ProcessMemory,
    /// They did, and are of several tenants. Nobody can say whose doing it is, so all had to stop.
    ProcessMemoryOfAll,
}

impl Limit {
    pub(crate) fn on_the_wire(self) -> isotape_protocol::Limit {
        match self {
            Self::Memory => isotape_protocol::Limit::Memory,
            Self::Cpu => isotape_protocol::Limit::Cpu,
            Self::Wall => isotape_protocol::Limit::Wall,
            Self::ProcessMemory => isotape_protocol::Limit::ProcessMemory,
            Self::ProcessMemoryOfAll => isotape_protocol::Limit::ProcessMemoryOfAll,
        }
    }
}

/// The longest text read from an error, in UTF-16 units.
pub(crate) const LONGEST_TEXT: usize = 8192;

/// An error the program did not catch, or one we give it.
///
/// It is read without running guest code: getters, `toString` and Proxy traps on the thrown
/// value are not called.
#[derive(Debug, Clone, PartialEq)]
pub struct GuestError {
    pub name: String,
    pub message: String,
    /// One `at function (file:line:column)` per line, innermost first. Empty if V8 has none.
    pub stack: String,
    pub code: Code<String>,
}

impl GuestError {
    pub(crate) fn ours(name: &str, message: String) -> Self {
        Self {
            name: name.into(),
            message,
            stack: String::new(),
            code: Code::None,
        }
    }

    pub(crate) fn with_code(name: &str, message: String, code: &str) -> Self {
        Self {
            code: Code::Text(code.into()),
            ..Self::ours(name, message)
        }
    }

    pub(crate) fn as_text(&self) -> ErrorText<'_> {
        ErrorText {
            name: &self.name,
            message: &self.message,
            stack: &self.stack,
            code: match &self.code {
                Code::None => Code::None,
                Code::Text(text) => Code::Text(text),
                Code::Number(number) => Code::Number(*number),
            },
        }
    }

    /// The error as the program can catch it.
    pub(crate) fn to_exception<'s>(
        &self,
        scope: &v8::PinScope<'s, '_>,
    ) -> Option<v8::Local<'s, v8::Value>> {
        let message = v8::String::new(scope, &self.message)?;
        let error = match self.name.as_str() {
            "TypeError" => v8::Exception::type_error(scope, message),
            "RangeError" => v8::Exception::range_error(scope, message),
            "SyntaxError" => v8::Exception::syntax_error(scope, message),
            _ => v8::Exception::error(scope, message),
        };
        let code: v8::Local<v8::Value> = match &self.code {
            Code::None => return Some(error),
            Code::Text(text) => v8::String::new(scope, text)?.into(),
            Code::Number(number) => v8::Number::new(scope, *number).into(),
        };
        set_code(scope, error, code)
    }
}

pub(crate) fn set_code<'s>(
    scope: &v8::PinScope<'s, '_>,
    error: v8::Local<'s, v8::Value>,
    code: v8::Local<'s, v8::Value>,
) -> Option<v8::Local<'s, v8::Value>> {
    let key = v8::String::new(scope, "code")?;
    let object = error.cast::<v8::Object>();
    object.create_data_property(scope, key.into(), code)?;
    Some(error)
}

/// What the program wrote with `console` and `isotape.write`, kept whatever the outcome.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Output {
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    /// The program wrote more than [`Limits::output_bytes`](crate::Limits::output_bytes);
    /// the rest was dropped.
    pub(crate) truncated: bool,
}
