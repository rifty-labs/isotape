use std::sync::Arc;
use std::thread;

use crate::control::Control;
use crate::isolate;
use crate::ops::{self, Rejected};
use crate::run::{self, Ended};
use crate::{Error, engine, uncounted};

/// The state of a context after some source ran in it. Programs start from it instead of
/// running that source again. Cheap to clone.
///
/// The source is trusted: it runs without limits, and whatever it leaves behind is there in
/// every program that starts from the snapshot.
///
/// ```
/// use isotape_core::{Outcome, Program, Snapshot, Worker};
///
/// let snapshot = Snapshot::build("globalThis.greet = (name) => `hello ${name}`")?;
/// let report = Worker::new().run(&Program::new("greet('you')").snapshot(&snapshot))?;
/// assert_eq!(report.outcome, Outcome::Value(Some("\"hello you\"".into())));
/// # Ok::<(), isotape_core::Error>(())
/// ```
///
/// V8 cannot store everything. If the source keeps an `Intl` object, V8 ends the process with a
/// message about it; that shows on the first try.
///
/// A snapshot can only be used by the process that built it. V8 does not check the bytes well
/// enough to take them from anywhere else, and they fit only this build of isotape.
#[derive(Clone)]
pub struct Snapshot {
    bytes: Arc<[u8]>,
}

impl Snapshot {
    /// Runs `source` and keeps the state it leaves.
    ///
    /// The operations on `isotape` can be stored in it but not called: they belong to a run.
    pub fn build(source: &str) -> Result<Self, Error> {
        engine::start();
        // On a thread of its own: V8 wants isolates on one thread to nest, and the caller may
        // be inside another one.
        thread::scope(|threads| {
            thread::Builder::new()
                .name("isotape-snapshot".into())
                .stack_size(4 * 1024 * 1024)
                .spawn_scoped(threads, || build(source))
                .map_err(|error| Error::System("a thread", error))?
                .join()
                .map_err(|_| Error::RunThreadPanicked)?
        })
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// # Safety
    ///
    /// The caller keeps a clone of this snapshot until everything made from the result is
    /// gone.
    pub(crate) unsafe fn startup_data(&self) -> v8::StartupData {
        // SAFETY: the bytes do not move or change, and the caller keeps them alive.
        let bytes: &'static [u8] = unsafe { &*Arc::as_ptr(&self.bytes) };
        bytes.into()
    }
}

fn build(source: &str) -> Result<Snapshot, Error> {
    let mut isolate = v8::Isolate::snapshot_creator(Some(ops::external_references()), None);
    isolate::configure(&mut isolate);
    isolate.set_slot(Rejected::default());

    let ran = {
        v8::scope!(let scope, &mut isolate);
        let default = v8::Context::new(scope, Default::default());
        scope.set_default_context(default);
        let context = v8::Context::new(scope, Default::default());
        scope.add_context(context);
        let scope = &mut v8::ContextScope::new(scope, context);
        let ready = uncounted::close_for_snapshot(scope).and_then(|()| ops::install(scope));
        match ready {
            Some(()) => run::evaluate(scope, source, &Control::default()).map(|_| ()),
            None => Err(Ended::Stopped),
        }
    };
    isolate.remove_slot::<Rejected>();
    // V8 wants this call even if the source failed.
    let blob = isolate.create_blob(v8::FunctionCodeHandling::Keep);

    match ran {
        Ok(()) => {}
        Err(Ended::Error(error)) => return Err(Error::SnapshotSource(error)),
        Err(Ended::Stopped | Ended::ResultSize) => return Err(Error::SnapshotNotWritten),
    }
    let blob = blob.ok_or(Error::SnapshotNotWritten)?;
    Ok(Snapshot {
        bytes: Arc::from(&blob[..]),
    })
}
