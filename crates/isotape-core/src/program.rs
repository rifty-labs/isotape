use std::collections::HashMap;
use std::sync::Arc;

use crate::Error;
use crate::limits::Limits;
use crate::shared_bytes::SharedBytes;
use crate::snapshot::Snapshot;

/// A program and what it runs with. Cheap to clone.
///
/// The source is a classic script. Its result is the value of its last expression; if that is
/// a promise, the run goes on until the promise settles. Timers still waiting then are
/// dropped.
///
/// ```
/// use isotape_core::{Outcome, Program, Worker};
///
/// let mut worker = Worker::new();
/// let report = worker.run(&Program::new("[1, 2, 3].map((n) => n * 2)"))?;
/// assert_eq!(report.outcome, Outcome::Value(Some("[2,4,6]".into())));
/// # Ok::<(), isotape_core::Error>(())
/// ```
#[derive(Clone)]
pub struct Program {
    pub(crate) source: Arc<str>,
    pub(crate) limits: Limits,
    pub(crate) snapshot: Option<Snapshot>,
    pub(crate) shared_bytes: HashMap<Arc<str>, SharedBytes>,
}

impl Program {
    pub fn new(source: impl Into<Arc<str>>) -> Self {
        Self {
            source: source.into(),
            limits: Limits::default(),
            snapshot: None,
            shared_bytes: HashMap::new(),
        }
    }

    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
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
