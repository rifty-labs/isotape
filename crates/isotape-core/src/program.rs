use std::collections::HashMap;
use std::sync::Arc;

use isotape_protocol::{Code, EncodedValue};

use crate::Error;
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
    pub(crate) tenant: u32,
    pub(crate) snapshot: Option<Snapshot>,
    pub(crate) shared_bytes: HashMap<Arc<str>, SharedBytes>,
    /// It is ours, to try a snapshot. Nobody hears what is said of it, except how it ends.
    pub(crate) is_proof: bool,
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
            tenant: 0,
            snapshot: None,
            shared_bytes: HashMap::new(),
            is_proof: false,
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

    /// Who the program belongs to: any number, the same for two programs of one tenant. Without it, 0.
    ///
    /// When the programs of a process hold too much memory [together](Limits::heap_bytes), one of the
    /// tenant who holds the most is stopped. It changes nothing else.
    ///
    /// ```
    /// use isotape_core::Program;
    ///
    /// let program = Program::new("export default 6 * 7").tenant(42);
    /// # let _ = program;
    /// ```
    pub fn tenant(mut self, tenant: u32) -> Self {
        self.tenant = tenant;
        self
    }

    /// Start from the state `snapshot` was built with instead of an empty context.
    pub fn snapshot(mut self, snapshot: &Snapshot) -> Self {
        self.snapshot = Some(snapshot.clone());
        self
    }

    /// What can be known to be wrong before anything runs.
    pub(crate) fn check(&self) -> Result<(), Error> {
        self.limits.check()?;
        if let Some(snapshot) = &self.snapshot {
            snapshot.check(&self.limits)?;
        }
        Ok(())
    }

    /// Let the program read `bytes` with `isotape.sharedBytes(name)`.
    pub fn shared_bytes(mut self, name: impl Into<Arc<str>>, bytes: &SharedBytes) -> Self {
        self.shared_bytes.insert(name.into(), bytes.clone());
        self
    }
}
