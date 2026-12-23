use std::io;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::allocator::{self, Budget};
use crate::control::Control;
use crate::isolate;
use crate::limits::Limits;
use crate::ops::{self, Rejected};
use crate::outcome::{Limit, Outcome};
use crate::program::Program;
use crate::run::{self, Ended};
use crate::worker::Worker;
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
/// V8 cannot store everything. When it meets something it cannot store or load again, such as
/// an `Intl` object, a frozen `globalThis` or a changed `Error.stackTraceLimit`, it ends the
/// process with a message. That happens in [`build`](Self::build), which also starts
/// from the snapshot, and not later in a run.
///
/// The source finds no `SharedArrayBuffer`, `WebAssembly` or `Temporal`, and not the newest
/// functions such as `Iterator.concat`: V8 adds them when a program starts. It must not define
/// them.
///
/// A snapshot can only be used by the process that built it. V8 does not check the bytes well
/// enough to take them from anywhere else, and they fit only this build of isotape.
#[derive(Clone)]
pub struct Snapshot {
    bytes: Arc<[u8]>,
    needs: Needs,
}

/// What a snapshot takes in every run before the program starts.
#[derive(Clone, Copy, Default)]
struct Needs {
    heap_bytes: usize,
    array_buffer_bytes: usize,
}

impl Snapshot {
    /// Runs `source` and keeps the state it leaves.
    ///
    /// The operations on `isotape` can be stored in it but not called: they belong to a run.
    ///
    /// Then it runs an empty program from the snapshot, to be sure that programs can start. That
    /// needs heap like any run, so it can fail with [`Error::NoHeapLeft`].
    ///
    /// V8 ends the process if the source leaves more than about 1 GiB.
    pub fn build(source: &str) -> Result<Self, Error> {
        engine::start();
        // On a thread of its own: V8 wants isolates on one thread to nest, and the caller may
        // be inside another one.
        let mut snapshot = thread::scope(|threads| {
            thread::Builder::new()
                .name("isotape-snapshot".into())
                .stack_size(4 * 1024 * 1024)
                .spawn_scoped(threads, || build(source))
                .map_err(|error| Error::System("a thread", error))?
                .join()
                .map_err(|_| Error::RunThreadPanicked)?
        })?;
        snapshot.prove_needs()?;
        Ok(snapshot)
    }

    /// Runs an empty program with the least heap [`check`](Self::check) accepts, and raises
    /// that until it starts: [`START_ROOM`] is measured, not promised by V8.
    fn prove_needs(&mut self) -> Result<(), Error> {
        let most = Limits {
            heap_bytes: Limits::MAX_HEAP_BYTES,
            ..Limits::default()
        };
        loop {
            let tried = self.needs.heap_bytes;
            let limits = Limits {
                heap_bytes: Limits::heap_bytes_for_old(tried).min(most.heap_bytes),
                array_buffer_bytes: self.needs.array_buffer_bytes,
                wall_time: Duration::MAX,
                ..Limits::default()
            };
            let empty = Program::new("").snapshot(self).limits(limits);
            // Refused here if it needs more than any run can have.
            match Worker::new().run(&empty)?.outcome {
                Outcome::Value(_) => return Ok(()),
                Outcome::Error(error) => return Err(Error::SnapshotSource(error)),
                Outcome::Limit(Limit::Heap) => {
                    let more = tried + tried / 16;
                    let room = most.old_heap_bytes();
                    self.needs.heap_bytes = if tried < room { more.min(room) } else { more };
                }
                Outcome::Limit(_) => {
                    let error = io::ErrorKind::OutOfMemory.into();
                    return Err(Error::System("memory to start from the snapshot", error));
                }
            }
        }
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// V8 ends the process if there is no room for a snapshot, so that must not be tried.
    pub(crate) fn check(&self, limits: &Limits) -> Result<(), Error> {
        let Needs {
            heap_bytes,
            array_buffer_bytes,
        } = self.needs;
        if heap_bytes > limits.old_heap_bytes() {
            return Err(Error::SnapshotHeap {
                needed: Limits::heap_bytes_for_old(heap_bytes),
                limit: limits.heap_bytes,
            });
        }
        if array_buffer_bytes > limits.array_buffer_bytes {
            return Err(Error::SnapshotBuffers {
                needed: array_buffer_bytes,
                limit: limits.array_buffer_bytes,
            });
        }
        Ok(())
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

    let (ran, names_are_free) = {
        v8::scope!(let scope, &mut isolate);
        let default = v8::Context::new(scope, Default::default());
        scope.set_default_context(default);
        let context = v8::Context::new(scope, Default::default());
        scope.add_context(context);
        let scope = &mut v8::ContextScope::new(scope, context);
        let ready = uncounted::close_for_snapshot(scope).and_then(|()| ops::install(scope));
        let ran = match ready {
            Some(()) => {
                run::evaluate(scope, source, "setup.js", &Control::new(Duration::MAX)).map(|_| ())
            }
            None => Err(Ended::Stopped),
        };
        (ran, uncounted::names_are_free(scope))
    };
    isolate.remove_slot::<Rejected>();
    // V8 wants this call even if the source failed.
    let blob = isolate.create_blob(v8::FunctionCodeHandling::Keep);

    match ran {
        Ok(()) => {}
        Err(Ended::Error(error)) => return Err(Error::SnapshotSource(error)),
        Err(Ended::Stopped | Ended::ResultSize) => return Err(Error::SnapshotNotWritten),
    }
    if names_are_free != Some(true) {
        return Err(Error::SnapshotReservedName);
    }
    let blob = blob.ok_or(Error::SnapshotNotWritten)?;
    let mut snapshot = Snapshot {
        bytes: Arc::from(&blob[..]),
        needs: Needs::default(),
    };
    snapshot.needs = load(&snapshot)?;
    Ok(snapshot)
}

/// What V8 wants free on top of a snapshot, or it reports a full heap before the program has
/// begun. Measured: up to 1.2 MiB. A first guess for [`Snapshot::prove_needs`].
const START_ROOM: usize = 2 * 1024 * 1024;

/// Starts from `snapshot` once, as a run does, and measures it.
fn load(snapshot: &Snapshot) -> Result<Needs, Error> {
    let array_buffers = Budget::new(usize::MAX);
    let params = v8::CreateParams::default()
        .external_references(ops::external_references())
        .array_buffer_allocator(allocator::bounded(array_buffers.clone()))
        // SAFETY: the isolate is gone when this function returns, `snapshot` is not.
        .snapshot_blob(unsafe { snapshot.startup_data() });
    let mut isolate = v8::Isolate::new(params);
    v8::scope!(let scope, &mut isolate);
    let context = v8::Context::from_snapshot(scope, 0, Default::default())
        .ok_or(Error::SnapshotNotWritten)?;
    let scope = &mut v8::ContextScope::new(scope, context);
    v8::tc_scope!(let caught, scope);
    uncounted::close_rest(caught).ok_or(Error::SnapshotNotWritten)?;
    Ok(Needs {
        // V8 checks its limit in whole pages, so `used_heap_size` would be too little.
        heap_bytes: caught.get_heap_statistics().total_heap_size() + START_ROOM,
        array_buffer_bytes: array_buffers.used(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first guess is enough for every snapshot tried, so this test makes it smaller. The
    /// snapshot is large enough that V8 stops the run, as in earnest, and not the process.
    #[test]
    fn a_first_guess_that_is_too_small_is_raised_until_programs_start() {
        let source = "globalThis.m = new Map(); for (let i = 0; i < 300000; i++) m.set(i, { i })";
        let mut snapshot = Snapshot::build(source).unwrap();
        snapshot.needs.heap_bytes -= 2 * START_ROOM;
        let too_small = snapshot.needs.heap_bytes;
        snapshot.prove_needs().unwrap();
        assert!(snapshot.needs.heap_bytes > too_small);
        let limits = Limits {
            heap_bytes: Limits::heap_bytes_for_old(snapshot.needs.heap_bytes),
            ..Limits::default()
        };
        let program = Program::new("m.size").snapshot(&snapshot).limits(limits);
        let report = Worker::new().run(&program).unwrap();
        assert_eq!(report.outcome, Outcome::Value(Some("300000".into())));
    }
}
