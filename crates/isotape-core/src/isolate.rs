//! One isolate for one run, with its limits in place.

use std::cell::RefCell;
use std::ffi::{c_char, c_void};
use std::io;
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use crate::allocator::{self, Budget};
use crate::codec::Walking;
use crate::control::Stop;
use crate::engine;
use crate::heap::{self, Share, Then};
use crate::malloc;
use crate::modules;
use crate::ops;
use crate::outcome::Limit;
use crate::pages;
use crate::program::Program;
use crate::run::Running;
use crate::snapshot::Snapshot;
use crate::sys::{self, Semaphore};

/// What the callbacks below need. They get a raw pointer to it.
struct Watched {
    running: Arc<Running>,
    array_buffers: Arc<Budget>,
    share: Rc<Share>,
}

/// Fields drop in this order: the isolate goes first, while everything it points into is
/// still there.
pub(crate) struct RunIsolate {
    pub(crate) isolate: v8::OwnedIsolate,
    _watched: Rc<Watched>,
    _snapshot: Option<Snapshot>,
    _pages: pages::Owner,
    _heap: heap::Inside,
    _memory: malloc::Owner,
}

impl RunIsolate {
    pub(crate) fn new(program: &Program, running: Arc<Running>, share: Rc<Share>) -> Self {
        let limits = &program.limits;
        let memory = malloc::Owner::enter(running.control.memory.clone());
        let array_buffers = Budget::new(limits.array_buffer_bytes);
        let mut params = v8::CreateParams::default()
            .external_references(ops::external_references())
            .array_buffer_allocator(allocator::bounded(array_buffers.clone()))
            .set_max_young_generation_size_in_bytes(limits.young_heap_bytes())
            .set_max_old_generation_size_in_bytes(heap::limit_for_v8(limits));
        if let Some(snapshot) = &program.snapshot {
            // SAFETY: `_snapshot` below keeps the bytes alive until the isolate is gone.
            params = params.snapshot_blob(unsafe { snapshot.startup_data() });
        }

        // Loading a snapshot is no act of the program: see `Limits::heap_bytes`.
        let heap = share.enter();
        // V8 loads the long texts of the state here. If it finds no place for one, it collects figures about
        // the isolate for its message, and one of those (`Heap::NumberOfNativeContexts`) reads a list that is not
        // there yet, at address 0 plus an offset. No handler of ours can be set before that.
        let make = || sys::lost_at_zero(|| v8::Isolate::new(params));
        let mut isolate = malloc::uncounted(make);
        // Only now: what V8 reserves for an isolate is no buffer of the program.
        let pages = pages::Owner::enter(array_buffers.clone());
        isolate.set_oom_error_handler(out_of_memory);
        let watched = Rc::new(Watched {
            running,
            array_buffers,
            share,
        });
        // It outlives the isolate, see the order of the fields. Not a `Box`: moving one makes
        // pointers into it invalid.
        let data = Rc::as_ptr(&watched).cast_mut().cast();
        isolate.add_near_heap_limit_callback(near_heap_limit, data);
        isolate.add_gc_prologue_callback(collecting, data, v8::GCType::kGCTypeAll);
        isolate.add_gc_epilogue_callback(collected, data, v8::GCType::kGCTypeAll);
        configure(&mut isolate);
        // Not in `configure`: V8 cannot write it into a snapshot.
        isolate.add_message_listener(nobody_hears);
        isolate.set_slot(ops::Rejected::default());
        isolate.set_slot(Walking::default());
        isolate.set_host_import_module_dynamically_callback(modules::import);
        Self {
            isolate,
            _watched: watched,
            _snapshot: program.snapshot.clone(),
            _pages: pages,
            _heap: heap,
            _memory: memory,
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

/// An exception that leaves a job reaches no caller. Without a listener V8 prints its text, and a
/// program must not print through V8: see `printed` in `engine.rs`.
unsafe extern "C" fn nobody_hears(_: v8::Local<v8::Message>, _: v8::Local<v8::Value>) {}

/// V8 calls this when it is about to go over the heap limit, and also when the allocator or `heap` has
/// refused memory and V8 is about to collect garbage for it a last time.
unsafe extern "C" fn near_heap_limit(data: *mut c_void, current: usize, initial: usize) -> usize {
    // SAFETY: `data` is the `Watched` of this isolate, which outlives it; V8 calls this on
    // the isolate's own thread.
    let watched = unsafe { &*data.cast::<Watched>() };
    if watched.array_buffers.is_last_try() || watched.share.is_last_try() {
        // The heap is fine. If collecting does not help, V8 throws a `RangeError` for a buffer, and for a piece
        // of the range calls `out_of_memory`.
        return current;
    }
    watched.stop();
    // The same number each time, so a program cannot grow through repeated calls.
    heap::limit_after_stop(initial)
}

/// V8 calls this before it collects garbage.
unsafe extern "C" fn collecting(
    _: v8::UnsafeRawIsolatePtr,
    _: v8::GCType,
    _: v8::GCCallbackFlags,
    data: *mut c_void,
) {
    // SAFETY: as in `near_heap_limit`.
    let watched = unsafe { &*data.cast::<Watched>() };
    watched.array_buffers.collecting();
    watched.share.collecting();
}

/// And this after it.
unsafe extern "C" fn collected(
    isolate: v8::UnsafeRawIsolatePtr,
    kind: v8::GCType,
    _: v8::GCCallbackFlags,
    data: *mut c_void,
) {
    // SAFETY: as in `near_heap_limit`.
    let watched = unsafe { &*data.cast::<Watched>() };
    // SAFETY: V8 passes the isolate that calls, and lets it be asked for its figures here.
    let mut isolate = unsafe { v8::Isolate::from_raw_isolate_ptr(isolate) };
    let all = kind == v8::GCType::kGCTypeMarkSweepCompact;
    match watched.share.collected(&mut isolate, all) {
        Then::GoOn => {}
        Then::Stop => watched.stop(),
        Then::Lose => lose_this_thread("a program goes on growing after it was stopped"),
    }
}

impl Watched {
    /// The program has reached the limit of its heap.
    fn stop(&self) {
        self.running.control.stop(Stop::Limit(Limit::Memory));
        self.share.stopped();
    }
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

/// The run whose thread cannot go on and may not even say so, on its way to [`report_lost`].
static LOST: AtomicPtr<Running> = AtomicPtr::new(ptr::null_mut());
static HANDED_OVER: Semaphore = Semaphore::new();
static READY: Barrier = Barrier::new(2);

/// Some functions of V8 call themselves without a look at the stack. Linking modules is one: it
/// follows the names that modules export from each other, and one module can have a hundred
/// thousand that lead to the next. From now on that costs the program and not the process.
///
/// A bound on modules would not do: what counts is modules times names, and V8 does not tell the
/// names before it links. Measured with 4 MiB of stack: a chain of
/// `export *` ends it between 11 000 and 12 000 modules, a chain of names in one module between
/// 14 000 and 30 000, and a rejection that goes up a chain of modules that wait for each other
/// between 60 000 and 100 000.
pub(crate) fn catch_overflows() -> io::Result<()> {
    HANDED_OVER.start();
    thread::Builder::new()
        .name("isotape-lost".into())
        .stack_size(256 * 1024)
        .spawn(|| {
            READY.wait();
            report_lost()
        })?;
    // A thread allocates while it starts, and once a stack is full that may be impossible.
    READY.wait();
    sys::catch_overflows(hand_over)
}

/// Runs in a signal handler or inside `malloc`, so it only passes on whose thread this is. Can come
/// twice for one thread: [`lose_this_thread`] is no safer from the end of the stack than others.
fn hand_over() {
    let running = RUNNING.try_with(|running| running.try_borrow().ok()?.clone());
    let running = match running.ok().flatten() {
        Some(running) => Arc::into_raw(running).cast_mut(),
        None => nobody(),
    };
    while LOST
        .compare_exchange(
            ptr::null_mut(),
            running,
            Ordering::Release,
            Ordering::Relaxed,
        )
        .is_err()
    {
        // The one before is about to be taken. It may be from this thread, whose stack was full just
        // before it could say so.
        HANDED_OVER.post();
        thread::sleep(Duration::from_millis(1));
    }
    HANDED_OVER.post();
}

/// No run can have this address.
fn nobody() -> *mut Running {
    ptr::without_provenance_mut(1)
}

fn report_lost() {
    loop {
        HANDED_OVER.wait();
        let running = LOST.swap(ptr::null_mut(), Ordering::Acquire);
        if running.is_null() {
            continue;
        }
        if running == nobody() {
            engine::die("the stack or the memory is full, outside any program");
        }
        // SAFETY: `hand_over` made it of an `Arc` and left it to us.
        unsafe { Arc::from_raw(running) }.lose();
    }
}

/// The program on this thread asks for memory it must not have, in a place that cannot refuse. Its
/// thread stays here for ever, whatever lock it holds.
///
/// Called inside `malloc`, so nothing here allocates.
pub(crate) fn lose_in_malloc() -> ! {
    hand_over();
    loop {
        thread::sleep(Duration::MAX);
    }
}

/// V8 cannot go on here, and its frames cannot be unwound. Ending the process at once would end
/// every other program in it, so this thread sleeps for ever, its isolate with it, until the process
/// ends for this reason. Another thread reports: here the stack may be nearly full, and then this one
/// would keep every lock it takes. If it is not the thread of a run, there is nobody to report to,
/// and the process ends for the reason `why`.
pub(crate) fn lose_this_thread(why: &str) -> ! {
    let is_a_runs = RUNNING.try_with(|running| running.borrow().is_some());
    if !is_a_runs.unwrap_or(false) {
        engine::die(&format!("{why}, outside any program"));
    }
    hand_over();
    loop {
        thread::park();
    }
}
