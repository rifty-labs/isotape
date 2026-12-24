use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use isotape_protocol::Violation;

use crate::allocator::{self, Budget};
use crate::control::Control;
use crate::heap::{self, Held, Room, Share};
use crate::isolate;
use crate::limits::Limits;
use crate::malloc::Account;
use crate::ops::{self, Rejected};
use crate::program::Program;
use crate::run::{self, End, Outlet};
use crate::{Error, engine, pages, wasm};

/// The state of a context after some source ran in it. Programs start from it instead of
/// running that source again. Cheap to clone.
///
/// The source is trusted: it runs without limits of time or memory, and whatever it leaves behind is there in
/// every program that starts from the snapshot. One limit is that of programs: 128 resizable `ArrayBuffer`s at
/// a time, and 1 TiB of addresses for them together. One more is a `RangeError`.
///
/// ```
/// use isotape_core::{Program, Snapshot};
///
/// # use std::sync::mpsc;
/// # struct End(mpsc::Sender<Vec<u8>>);
/// # impl isotape_core::Outlet for End {
/// #     fn call(&self, _: u32, _: &mut Vec<u8>) {}
/// #     fn leaving(&self) {}
/// #     fn ended(&self, body: Vec<u8>) { self.0.send(body).unwrap() }
/// #     fn broken(&self, _: isotape_protocol::Violation) -> ! { panic!() }
/// # }
/// # let (end, ended) = mpsc::channel();
/// let snapshot = Snapshot::build("globalThis.double = (number) => number * 2")?;
/// let program = Program::new("export default double(21)").snapshot(&snapshot);
/// isotape_core::start(program, End(end))?; // `End` as in the example of the crate
/// // Finished, with the whole number 42.
/// assert_eq!(ended.recv()?[..3], [0, 4, 84]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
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
    held: Held,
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
    /// V8 ends the process if it finds no room for what the source makes. The source may leave about 1 GiB, less
    /// if programs run at the same time: all heaps of a process share 4 GiB of addresses. So build snapshots in
    /// a process that runs no programs of others.
    pub fn build(source: &str) -> Result<Self, Error> {
        engine::start(engine::abort);
        // On a thread of its own: V8 wants isolates on one thread to nest, and the caller may
        // be inside another one.
        let mut snapshot = thread::scope(|threads| {
            thread::Builder::new()
                .name("isotape-snapshot".into())
                .stack_size(4 * 1024 * 1024)
                .spawn_scoped(threads, || build(source))
                .map_err(|error| Error::System("a thread", error))?
                .join()
                .map_err(|_| Error::ThreadPanicked)?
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
                cpu_time: Duration::MAX,
                ..Limits::default()
            };
            let mut empty = Program::new("export default 0")
                .snapshot(self)
                .limits(limits);
            empty.is_proof = true;
            let (says_end, end) = mpsc::channel();
            // Refused here if it needs more than any run can have.
            run::start(empty, Proof(says_end))?;
            let ended = end.recv().map_err(|_| Error::ThreadPanicked)?;
            match ended[..] {
                // A value.
                [0, ..] => return Ok(()),
                // The limit `memory`, or no room for the input.
                [2, 0, ..] | [4, ..] => {
                    let more = tried + tried / 16;
                    let room = most.old_heap_bytes();
                    self.needs.heap_bytes = if tried < room { more.min(room) } else { more };
                }
                // An error, or the process is about to end, maybe for the program before this one.
                _ => return Err(Error::SnapshotNotProven),
            }
        }
    }

    pub(crate) fn held(&self) -> Held {
        self.needs.held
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
            ..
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
    let room = Room::make(0);
    let mut isolate = v8::Isolate::snapshot_creator(Some(ops::external_references()), None);
    drop(room);
    isolate::configure(&mut isolate);
    isolate.set_slot(Rejected::default());
    // V8 ends the process if there is no room for a buffer of the snapshot later. So the source gets no more
    // resizable buffers, and no more addresses for them, than a program.
    let _pages = pages::Owner::enter(Budget::new(usize::MAX));

    let (ran, names_are_free) = {
        v8::scope!(let scope, &mut isolate);
        let default = v8::Context::new(scope, Default::default());
        scope.set_default_context(default);
        let context = v8::Context::new(scope, Default::default());
        scope.add_context(context);
        let scope = &mut v8::ContextScope::new(scope, context);
        let ready = wasm::prepare_snapshot(scope).and_then(|()| ops::install(scope));
        let ran = match ready {
            Some(()) => run::evaluate(
                scope,
                source,
                "setup.js",
                &Control::new(Duration::MAX, Duration::MAX, Account::default()),
            )
            .map(|_| ()),
            None => Err(End::Stopped),
        };
        (ran, wasm::names_are_free(scope))
    };
    isolate.remove_slot::<Rejected>();
    // V8 wants this call even if the source failed.
    let blob = isolate.create_blob(v8::FunctionCodeHandling::Keep);

    match ran {
        Ok(()) => {}
        Err(End::Error(error)) => return Err(Error::SnapshotSource(error)),
        Err(End::Stopped | End::TooLarge) => return Err(Error::SnapshotNotWritten),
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

/// The empty program calls nothing; only its end is of interest.
struct Proof(mpsc::Sender<Vec<u8>>);

impl Outlet for Proof {
    fn call(&self, _: u32, _: &mut Vec<u8>) {}

    fn leaving(&self) {}

    fn ended(&self, body: Vec<u8>) {
        // If nobody waits any more there is nobody to tell.
        let _ = self.0.send(body);
    }

    fn broken(&self, violation: Violation) -> ! {
        unreachable!("our own input: {violation}")
    }
}

/// What V8 wants free on top of a snapshot, or the heap is full at the first collection of garbage. Measured: up
/// to 1.2 MiB. A first guess for [`Snapshot::prove_needs`].
const START_ROOM: usize = 2 * 1024 * 1024;

/// Starts from `snapshot` once, as a run does, and measures it.
fn load(snapshot: &Snapshot) -> Result<Needs, Error> {
    let array_buffers = Budget::new(usize::MAX);
    let _pages = pages::Owner::enter(array_buffers.clone());
    let params = v8::CreateParams::default()
        .external_references(ops::external_references())
        .array_buffer_allocator(allocator::bounded(array_buffers.clone()))
        // SAFETY: the isolate is gone when this function returns, `snapshot` is not.
        .snapshot_blob(unsafe { snapshot.startup_data() });
    // Not known yet how much room this takes.
    heap::empty_the_store();
    let control = Control::new(Duration::MAX, Duration::MAX, Account::default());
    // Only to see what is opened. It goes after the isolate.
    let share = Share::take(Limits::MIN_HEAP_BYTES, Held::default(), &control)
        .ok_or(Error::SnapshotNotProven)?;
    let _inside = share.enter();
    let mut isolate = v8::Isolate::new(params);
    v8::scope!(let scope, &mut isolate);
    let context = v8::Context::from_snapshot(scope, 0, Default::default())
        .ok_or(Error::SnapshotNotWritten)?;
    let scope = &mut v8::ContextScope::new(scope, context);
    v8::tc_scope!(let caught, scope);
    wasm::open_in_snapshot(caught).ok_or(Error::SnapshotNotWritten)?;
    Ok(Needs {
        // V8 checks its limit in whole pages, so `used_heap_size` would be too little.
        heap_bytes: caught.get_heap_statistics().total_heap_size() + START_ROOM,
        held: share.held(caught),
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
        let program = Program::new("export default m.size")
            .snapshot(&snapshot)
            .limits(limits);
        let (says_end, end) = mpsc::channel();
        run::start(program, Proof(says_end)).unwrap();
        // A value: a whole number, written as a varint of twice as much.
        let ended = end.recv().unwrap();
        assert_eq!(ended[..5], [0, 4, 0xc0, 0xcf, 0x24], "{ended:?}");
    }
}
