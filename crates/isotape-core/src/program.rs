use std::collections::HashMap;
use std::sync::Arc;

use isotape_protocol::{Code, EncodedValue};

use crate::limits::Limits;
use crate::shared_bytes::SharedBytes;
use crate::snapshot::Snapshot;
use crate::text::Text;

/// A program and what it runs with. Cheap to clone.
#[derive(Clone)]
pub struct Program {
    pub(crate) code: Text,
    pub(crate) modules: Vec<(Text, Text)>,
    pub(crate) host: Vec<Text>,
    pub(crate) input: Input,
    pub(crate) limits: Limits,
    pub(crate) snapshot: Option<Snapshot>,
    pub(crate) shared_bytes: HashMap<u32, SharedBytes>,
    pub(crate) among_strangers: bool,
}

/// A value of the wire protocol, not looked at yet.
#[derive(Clone)]
pub struct Input {
    message: Arc<Vec<u8>>,
    at: usize,
}

impl Input {
    /// The value that starts at `at` and goes to the end of `message`.
    pub fn in_message(message: &Arc<Vec<u8>>, at: usize) -> Self {
        Self {
            message: message.clone(),
            at,
        }
    }

    pub(crate) fn value(&self) -> EncodedValue<'_> {
        EncodedValue::at(&self.message, self.at)
    }
}

/// How a host call ended.
pub enum Answer {
    /// The function returned this.
    Value(Input),
    /// The function told the program what went wrong.
    Error { message: Text, code: Code<Text> },
    /// It failed, and the program learns no more than that.
    Failed,
}

impl Program {
    /// `code` is the source of an ES module.
    pub fn new(code: impl Into<Text>) -> Self {
        /// The tag of `undefined`.
        const UNDEFINED: u8 = 0;
        Self {
            code: code.into(),
            modules: Vec::new(),
            host: Vec::new(),
            input: Input::in_message(&Arc::new(vec![UNDEFINED]), 0),
            limits: Limits::default(),
            snapshot: None,
            shared_bytes: HashMap::new(),
            among_strangers: false,
        }
    }

    /// Let the program import `text` by this name.
    pub fn module(mut self, name: impl Into<Text>, text: impl Into<Text>) -> Self {
        self.modules.push((name.into(), text.into()));
        self
    }

    /// Give the program a host function of this name. A call says which one by the number of
    /// functions added before it.
    pub fn host_function(mut self, name: impl Into<Text>) -> Self {
        self.host.push(name.into());
        self
    }

    /// The first argument of the program's function. Without it, `undefined`.
    pub fn input(mut self, input: Input) -> Self {
        self.input = input;
        self
    }

    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Start from this state instead of an empty context.
    pub fn snapshot(mut self, snapshot: &Snapshot) -> Self {
        self.snapshot = Some(snapshot.clone());
        self
    }

    /// Let the input and the answers name `bytes` by `id`.
    pub fn shared_bytes(mut self, id: u32, bytes: &SharedBytes) -> Self {
        self.shared_bytes.insert(id, bytes.clone());
        self
    }

    /// For a process that runs programs of several tenants. There one must not spy on another, nor
    /// hold it up:
    ///
    /// - Every clock the program can read goes in steps of 0.1 ms.
    /// - No run waits for its thread. One that is not back [`STOP_GRACE`](crate::STOP_GRACE) after the
    ///   stop is lost, and the process has to end: see [`Outlet::leaving`](crate::Outlet::leaving).
    ///
    /// ```
    /// # use isotape_core::Program;
    /// let program = Program::new("export default Date.now()").among_strangers();
    /// ```
    pub fn among_strangers(mut self) -> Self {
        self.among_strangers = true;
        self
    }
}
