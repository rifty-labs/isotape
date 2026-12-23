//! One isolate for one run, with its limits in place.

use std::cell::RefCell;
use std::ffi::{CStr, c_char, c_void};
use std::sync::Arc;
use std::sync::mpsc::SyncSender;
use std::thread;

use crate::allocator::{self, Budget};
use crate::control::Control;
use crate::limits::HEAP_CUSHION;
use crate::ops;
use crate::outcome::{Limit, Outcome, Report};
use crate::program::Program;
use crate::run::RunState;
use crate::snapshot::Snapshot;

/// What the callbacks below need. They get a raw pointer to it.
struct Watched {
    control: Arc<Control>,
    array_buffers: Arc<Budget>,
}

/// Fields drop in this order: the isolate goes first, while everything it points into is
/// still there.
pub(crate) struct RunIsolate {
    pub(crate) isolate: v8::OwnedIsolate,
    _watched: Box<Watched>,
    _snapshot: Option<Snapshot>,
}

impl RunIsolate {
    pub(crate) fn new(program: &Program, state: RunState, control: Arc<Control>) -> Self {
        let limits = &program.limits;
        let array_buffers = Budget::new(limits.array_buffer_bytes);
        let young = limits.young_heap_bytes();
        let mut params = v8::CreateParams::default()
            .external_references(ops::external_references())
            .array_buffer_allocator(allocator::bounded(array_buffers.clone()))
            .set_max_young_generation_size_in_bytes(young)
            .set_max_old_generation_size_in_bytes(limits.heap_bytes - young);
        if let Some(snapshot) = &program.snapshot {
            // SAFETY: `_snapshot` below keeps the bytes alive until the isolate is gone.
            params = params.snapshot_blob(unsafe { snapshot.startup_data() });
        }

        let mut isolate = v8::Isolate::new(params);
        isolate.set_oom_error_handler(out_of_memory);
        let watched = Box::new(Watched {
            control,
            array_buffers,
        });
        // The box outlives the isolate, see the order of the fields.
        let data = std::ptr::from_ref::<Watched>(&watched).cast_mut().cast();
        isolate.add_near_heap_limit_callback(near_heap_limit, data);
        configure(&mut isolate);
        isolate.set_slot(ops::Rejected::default());
        isolate.set_slot(RefCell::new(state));
        Self {
            isolate,
            _watched: watched,
            _snapshot: program.snapshot.clone(),
        }
    }
}

/// Settings that isolates for runs and for snapshots share.
pub(crate) fn configure(isolate: &mut v8::Isolate) {
    // Jobs run when we say so, not whenever a call returns.
    isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
    isolate.set_promise_reject_callback(ops::promise_rejected);
    isolate.set_capture_stack_trace_for_uncaught_exceptions(true, 32);
}

/// V8 calls this when it is about to go over the heap limit, and also when the allocator has
/// refused an `ArrayBuffer` and V8 is about to collect garbage for it a last time.
unsafe extern "C" fn near_heap_limit(data: *mut c_void, current: usize, initial: usize) -> usize {
    // SAFETY: `data` is the `Watched` of this isolate, which outlives it; V8 calls this on
    // the isolate's own thread.
    let watched = unsafe { &*data.cast::<Watched>() };
    if watched.array_buffers.is_last_try() {
        // The heap is fine. V8 throws a `RangeError` if collecting does not help.
        return current;
    }
    watched.control.stop(Limit::Heap);
    // Always the same number: the first call makes room to stop the program in, later calls
    // give nothing more, so a program cannot grow through repeated calls.
    initial + HEAP_CUSHION
}

/// Who waits for the run on this thread. The out-of-memory handler gets no pointer to it
/// from V8, so it is kept here.
struct Waiting {
    control: Arc<Control>,
    output: ops::SharedOutput,
    reply: SyncSender<Report>,
}

thread_local! {
    static WAITING: RefCell<Option<Waiting>> = const { RefCell::new(None) };
}

/// While `body` runs, an out-of-memory in V8 on this thread ends in a report to `reply`.
pub(crate) fn guarded<R>(
    control: &Arc<Control>,
    output: &ops::SharedOutput,
    reply: &SyncSender<Report>,
    body: impl FnOnce() -> R,
) -> R {
    WAITING.set(Some(Waiting {
        control: control.clone(),
        output: output.clone(),
        reply: reply.clone(),
    }));
    let result = body();
    WAITING.set(None);
    result
}

/// V8 calls this when an allocation failed for good. It must not return, and V8's frames
/// cannot be unwound. Ending the process would end every other program in it, so this thread
/// reports and then sleeps for ever, its isolate with it.
unsafe extern "C" fn out_of_memory(location: *const c_char, details: &v8::OomDetails) {
    let Ok(Some(waiting)) = WAITING.try_with(RefCell::take) else {
        // One of V8's own threads, or a snapshot being built: there is nobody to report to
        // and V8 cannot go on.
        // SAFETY: V8 passes a valid C string or null.
        let place = (!location.is_null()).then(|| unsafe { CStr::from_ptr(location) });
        eprintln!("isotape: V8 is out of memory outside a run ({place:?}); ending the process");
        std::process::abort();
    };
    waiting.control.stop(if details.is_heap_oom {
        Limit::Heap
    } else {
        Limit::ProcessMemory
    });
    let limit = waiting.control.stopped().unwrap_or(Limit::Heap);
    let report = Report {
        outcome: Outcome::Limit(limit),
        output: waiting.output.take(),
        leaked: true,
    };
    // If nobody waits any more there is nobody to tell.
    let _ = waiting.reply.send(report);
    drop(waiting);
    loop {
        thread::park();
    }
}
