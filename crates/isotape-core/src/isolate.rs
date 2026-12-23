//! One isolate for one run, with its limits in place.

use std::cell::RefCell;
use std::ffi::{c_char, c_void};
use std::rc::Rc;
use std::sync::Arc;
use std::thread;

use crate::allocator::{self, Budget};
use crate::codec::Walking;
use crate::control::Stop;
use crate::engine;
use crate::limits::HEAP_CUSHION;
use crate::modules;
use crate::ops;
use crate::outcome::Limit;
use crate::program::Program;
use crate::run::Running;
use crate::snapshot::Snapshot;

/// What the callbacks below need. They get a raw pointer to it.
struct Watched {
    running: Arc<Running>,
    array_buffers: Arc<Budget>,
}

/// Fields drop in this order: the isolate goes first, while everything it points into is
/// still there.
pub(crate) struct RunIsolate {
    pub(crate) isolate: v8::OwnedIsolate,
    _watched: Rc<Watched>,
    _snapshot: Option<Snapshot>,
}

impl RunIsolate {
    pub(crate) fn new(program: &Program, running: Arc<Running>) -> Self {
        let limits = &program.limits;
        let array_buffers = Budget::new(limits.array_buffer_bytes);
        let mut params = v8::CreateParams::default()
            .external_references(ops::external_references())
            .array_buffer_allocator(allocator::bounded(array_buffers.clone()))
            .set_max_young_generation_size_in_bytes(limits.young_heap_bytes())
            .set_max_old_generation_size_in_bytes(limits.old_heap_bytes());
        if let Some(snapshot) = &program.snapshot {
            // SAFETY: `_snapshot` below keeps the bytes alive until the isolate is gone.
            params = params.snapshot_blob(unsafe { snapshot.startup_data() });
        }

        let mut isolate = v8::Isolate::new(params);
        isolate.set_oom_error_handler(out_of_memory);
        let watched = Rc::new(Watched {
            running,
            array_buffers,
        });
        // It outlives the isolate, see the order of the fields. Not a `Box`: moving one makes
        // pointers into it invalid.
        let data = Rc::as_ptr(&watched).cast_mut().cast();
        isolate.add_near_heap_limit_callback(near_heap_limit, data);
        configure(&mut isolate);
        isolate.set_slot(ops::Rejected::default());
        isolate.set_slot(Walking::default());
        isolate.set_host_import_module_dynamically_callback(modules::import);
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
    watched.running.control.stop(Stop::Limit(Limit::Memory));
    // Always the same number: the first call makes room to stop the program in, later calls
    // give nothing more, so a program cannot grow through repeated calls.
    initial + HEAP_CUSHION
}

thread_local! {
    /// The run on this thread. V8's handlers for the worst get no pointer to it, so it is here.
    static RUNNING: RefCell<Option<Arc<Running>>> = const { RefCell::new(None) };
}

/// If V8 cannot go on in `body`, the end of `running` is reported.
pub(crate) fn guarded(running: &Arc<Running>, body: impl FnOnce()) {
    RUNNING.set(Some(running.clone()));
    body();
    RUNNING.set(None);
}

/// V8 calls this when an allocation failed for good.
unsafe extern "C" fn out_of_memory(_: *const c_char, _: &v8::OomDetails) {
    lose_this_thread("V8 is out of memory");
}

/// V8 cannot go on here, and its frames cannot be unwound. Ending the process at once would end
/// every other program in it, so this thread reports and then sleeps for ever, its isolate with it,
/// until the process ends for this reason. If it is not the thread of a run, there is nobody to
/// report to, and the process ends for the reason `why`.
pub(crate) fn lose_this_thread(why: &str) -> ! {
    let running = RUNNING.try_with(RefCell::take).ok().flatten();
    let Some(running) = running else {
        engine::die(&format!("{why}, outside any program"));
    };
    running.lose();
    drop(running);
    loop {
        thread::park();
    }
}
