//! One isolate for one run, with its limits in place.

use std::cell::{Cell, RefCell};
use std::ffi::{c_char, c_void};
use std::io;
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use crate::allocator::{self, Budget, Held};
use crate::codec::Walking;
use crate::control::Stop;
use crate::counts;
use crate::engine;
use crate::heap::{self, After, Share};
use crate::limits::Limits;
use crate::lost::Lost;
use crate::malloc;
use crate::modules::{self, Modules};
use crate::ops;
use crate::outcome::Limit;
use crate::pages;
use crate::program::Program;
use crate::run::{RunState, Running};
use crate::shared_bytes::Views;
use crate::snapshot::Snapshot;
use crate::spare;
use crate::sys::{self, Semaphore};
use crate::watchdog;

/// What the callbacks below need. They get a raw pointer to it.
pub(crate) struct Watched {
    running: Arc<Running>,
    pub(crate) array_buffers: Arc<Budget>,
    share: Rc<Share>,
    /// When the last full collection began.
    collects_since: Cell<Instant>,
    /// Memory that V8 points into and never frees.
    pub(crate) views: Views,
}

impl Watched {
    /// The heap is full.
    fn stop(&self) {
        self.running.control.stop(Stop::Limit(Limit::Memory));
    }

    /// V8 is about to collect garbage, of the whole heap if `is_full`.
    fn collecting(&self, is_full: bool) {
        self.array_buffers.collecting();
        self.share.collecting();
        if is_full {
            self.collects_since.set(Instant::now());
            self.running.control.collection_begins();
        }
    }

    /// V8 gets its limit back if it is done with what it had another for.
    fn lower_limit(&self, isolate: &mut v8::Isolate) {
        if let Some(limit) = self.share.lowered() {
            // V8 has no other way to set a lower one.
            isolate.remove_near_heap_limit_callback(near_heap_limit, limit);
            let data = ptr::from_ref(self).cast_mut().cast();
            isolate.add_near_heap_limit_callback(near_heap_limit, data);
        }
    }

    /// Counts `len` bytes as an `ArrayBuffer` of the program. `None` if they go over its limit.
    pub(crate) fn hold(&self, len: usize) -> Option<Held> {
        self.array_buffers.hold(len)
    }
}

/// Of the run whose isolate this is.
pub(crate) fn watched(isolate: &v8::Isolate) -> Rc<Watched> {
    let watched = isolate.get_slot::<Rc<Watched>>();
    watched.expect("every isolate of ours has it").clone()
}

/// Everything V8 needs for the program is there. From here on its heap is bounded.
pub(crate) fn begin(isolate: &mut v8::Isolate) {
    watched(isolate).share.run(isolate);
}

/// The input is there too, and the program is about to run. Nothing of all that is garbage yet.
pub(crate) fn starts(isolate: &v8::Isolate) {
    let watched = watched(isolate);
    let garbage = &watched.running.control.garbage;
    garbage.begin(watched.share.counted(), &watched.array_buffers);
}

/// An isolate with its limits that is no run's yet.
///
/// Fields drop in this order: the isolate goes first, while everything it points into is still there.
pub(crate) struct Blank {
    pub(crate) isolate: v8::OwnedIsolate,
    array_buffers: Arc<Budget>,
    snapshot: Option<Snapshot>,
    pages: pages::Owner,
}

impl Blank {
    /// One for the next run with these limits that starts from `snapshot`, or from none, whosever that is.
    pub(crate) fn ahead(
        heap_bytes: usize,
        array_buffer_bytes: usize,
        snapshot: Option<Snapshot>,
    ) -> Self {
        let limits = Limits {
            heap_bytes,
            array_buffer_bytes,
            ..Limits::default()
        };
        let make = match &snapshot {
            Some(_) => counts::isolate_ahead_from_a_state,
            None => counts::isolate_ahead,
        };
        Self::make(&limits, snapshot, make)
    }

    fn make(
        limits: &Limits,
        snapshot: Option<Snapshot>,
        make: impl FnOnce(v8::CreateParams) -> v8::OwnedIsolate,
    ) -> Self {
        let array_buffers = Budget::new(limits.array_buffer_bytes);
        let mut params = v8::CreateParams::default()
            .external_references(ops::external_references())
            .array_buffer_allocator(allocator::bounded(array_buffers.clone()))
            .set_max_young_generation_size_in_bytes(limits.young_heap_bytes())
            .set_max_old_generation_size_in_bytes(limits.old_heap_bytes());
        if let Some(snapshot) = &snapshot {
            // SAFETY: `snapshot` below keeps the bytes alive until the isolate is gone, and `RunIsolate` after it.
            params = params.snapshot_blob(unsafe { snapshot.startup_data() });
        }
        // V8 loads the long texts of the state here. If it finds no place for one, it collects figures about
        // the isolate for its message, and one of those (`Heap::NumberOfNativeContexts`) reads a list that is not
        // there yet, at address 0 plus an offset. No handler of ours can be set before that.
        let mut isolate = malloc::uncounted(|| sys::lost_at_zero(|| make(params)));
        // Only now: what V8 reserves for an isolate is no buffer of the program.
        let pages = pages::Owner::enter(array_buffers.clone());
        isolate.set_oom_error_handler(out_of_memory);
        configure(&mut isolate);
        if snapshot.is_none() {
            // A state brings it along: V8 keeps it on the heap.
            isolate.add_message_listener(ops::left_a_job);
        }
        Self {
            isolate,
            array_buffers,
            snapshot,
            pages,
        }
    }
}

/// Fields drop in this order: the isolate goes first, while everything it points into is
/// still there. The memory of shared bytes is given back with `watched`, and counts on that.
pub(crate) struct RunIsolate {
    pub(crate) isolate: v8::OwnedIsolate,
    watched: Rc<Watched>,
    _snapshot: Option<Snapshot>,
    pages: pages::Owner,
    heap: heap::Inside,
    memory: malloc::Owner,
}

impl RunIsolate {
    pub(crate) fn new(program: &Program, running: Arc<Running>, share: Rc<Share>) -> Self {
        let snapshot = program.snapshot.clone();
        let make = match &snapshot {
            Some(_) => counts::isolate_from_a_state,
            None => counts::isolate,
        };
        Self::make(&program.limits, running, share, snapshot, make).of(program)
    }

    /// One whose state can be stored. Only [`into_blob`](Self::into_blob) may end it: V8 has no other
    /// way. Whoever cannot call that has to forget it.
    pub(crate) fn for_setup(limits: &Limits, running: Arc<Running>, share: Rc<Share>) -> Self {
        Self::make(limits, running, share, None, |params| {
            counts::snapshot_creator(ops::external_references(), params)
        })
    }

    fn make(
        limits: &Limits,
        running: Arc<Running>,
        share: Rc<Share>,
        snapshot: Option<Snapshot>,
        make: impl FnOnce(v8::CreateParams) -> v8::OwnedIsolate,
    ) -> Self {
        let memory = malloc::Owner::enter(running.control.memory.clone());
        // Making an isolate and loading its state is no act of the program: see `Limits::heap_bytes`.
        let heap = share.enter();
        let blank = Blank::make(limits, snapshot, make);
        Self::bind(blank, running, share, memory, heap)
    }

    /// `blank` was made for the limits of the run, and nothing of any program has been in it.
    pub(crate) fn from_blank(
        blank: Blank,
        program: &Program,
        running: Arc<Running>,
        share: Rc<Share>,
    ) -> Self {
        let memory = malloc::Owner::enter(running.control.memory.clone());
        let heap = share.enter();
        Self::bind(blank, running, share, memory, heap).of(program)
    }

    /// From here on what the isolate does is the run's.
    fn bind(
        blank: Blank,
        running: Arc<Running>,
        share: Rc<Share>,
        memory: malloc::Owner,
        heap: heap::Inside,
    ) -> Self {
        let Blank {
            mut isolate,
            array_buffers,
            snapshot,
            pages,
        } = blank;
        let watched = Rc::new(Watched {
            running,
            array_buffers,
            share,
            collects_since: Cell::new(Instant::now()),
            views: Views::default(),
        });
        // It outlives the isolate, see the order of the fields. Not a `Box`: moving one makes
        // pointers into it invalid.
        let data = Rc::as_ptr(&watched).cast_mut().cast();
        isolate.add_near_heap_limit_callback(near_heap_limit, data);
        isolate.add_gc_prologue_callback(collecting, data, v8::GCType::kGCTypeAll);
        // From the start: the order to stop may come from another thread in the middle of a collection,
        // and only this thread can add it.
        let [small, minor, full] = COLLECTIONS;
        isolate.add_gc_epilogue_callback(collected, data, small | minor | full);
        isolate.set_slot(ops::Rejected::default());
        isolate.set_slot(Walking::default());
        isolate.set_slot(watched.clone());
        isolate.set_host_import_module_dynamically_callback(modules::import);
        Self {
            isolate,
            watched,
            _snapshot: snapshot,
            pages,
            heap,
            memory,
        }
    }

    fn of(self, program: &Program) -> Self {
        if !program.among_strangers {
            self.watched.array_buffers.leave_out_zeros();
        }
        self
    }

    /// Objects on the heap, garbage included.
    pub(crate) fn used_heap_bytes(&mut self) -> usize {
        self.isolate.get_heap_statistics().used_heap_size()
    }

    pub(crate) fn collect_garbage(&mut self) {
        self.isolate.low_memory_notification();
    }

    /// Bytes in `ArrayBuffer`s, garbage included.
    pub(crate) fn array_buffer_bytes(&self) -> usize {
        self.watched.array_buffers.used()
    }

    /// Stores the state of the isolate, and ends it.
    pub(crate) fn into_blob(mut self) -> Option<v8::StartupData> {
        // V8 stores nothing while a `v8::Global` is left. Those in slots have to go here: when V8 takes
        // the slots down itself, they stay.
        self.isolate.remove_slot::<Modules>();
        self.isolate.remove_slot::<RefCell<RunState>>();
        self.isolate.remove_slot::<ops::Rejected>();
        // V8 collects garbage first, and may ask for more heap then.
        let _watched = self.watched;
        // It keeps the share, which V8 still points to. What V8 opens from here on is refused to nobody.
        drop(self.heap);
        // The code is done. V8 writes the state into a buffer that doubles, up to 1 GiB.
        malloc::uncounted(|| self.isolate.create_blob(v8::FunctionCodeHandling::Keep))
    }

    /// Leaves it as it is, until the process ends. What it holds counts for nobody any more, and nor
    /// does what comes on this thread.
    pub(crate) fn abandon(self) {
        drop((self.pages, self.heap, self.memory));
        std::mem::forget((self.isolate, self.watched, self._snapshot));
    }
}

fn configure(isolate: &mut v8::Isolate) {
    // Jobs run when we say so, not whenever a call returns.
    isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
    isolate.set_promise_reject_callback(ops::promise_rejected);
    isolate.set_capture_stack_trace_for_uncaught_exceptions(true, 32);
}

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
    // Maybe V8 is here because it finds no place in the range, also for a program at its own limit. The isolate that no run
    // waits for can still be on its way out of the only one. A look at the range would not do: a piece counts as closed a
    // moment before V8 can use its place.
    spare::wait_until_it_is_gone();
    if watched.share.is_full(current) {
        // It is not to wait for room as well: its time to stop runs, and the collections take some of it.
        watched.stop();
    } else {
        watched.share.may_need_room_for_code();
    }
    let limit = watched.share.lift(current, initial);
    if limit > current {
        watched.share.interrupt(lower_limit, data);
    }
    limit
}

/// V8 calls this between two steps of the program, so what it was at when it came to its limit is over.
unsafe extern "C" fn lower_limit(isolate: v8::UnsafeRawIsolatePtr, data: *mut c_void) {
    // SAFETY: `data` is that of `near_heap_limit`, and only V8 calls this, as long as the isolate is there.
    let watched = unsafe { &*data.cast::<Watched>() };
    // SAFETY: V8 passes the isolate that calls, on its own thread.
    let mut isolate = unsafe { v8::Isolate::from_raw_isolate_ptr(isolate) };
    watched.lower_limit(&mut isolate);
}

const FULL_COLLECTION: v8::GCType = v8::GCType::kGCTypeMarkSweepCompact;

const COLLECTIONS: [v8::GCType; 3] = [
    v8::GCType::kGCTypeScavenge,
    v8::GCType::kGCTypeMinorMarkSweep,
    FULL_COLLECTION,
];

/// V8 calls this on the isolate's own thread before each collection of garbage.
unsafe extern "C" fn collecting(
    _: v8::UnsafeRawIsolatePtr,
    kind: v8::GCType,
    _: v8::GCCallbackFlags,
    data: *mut c_void,
) {
    // SAFETY: as in `near_heap_limit`.
    let watched = unsafe { &*data.cast::<Watched>() };
    // The other kinds are only parts of one: between them the program goes on.
    if COLLECTIONS.contains(&kind) {
        watched.collecting(kind == FULL_COLLECTION);
    } else {
        watched.array_buffers.collecting();
    }
}

/// V8 calls this after it has collected garbage.
unsafe extern "C" fn collected(
    isolate: v8::UnsafeRawIsolatePtr,
    kind: v8::GCType,
    flags: v8::GCCallbackFlags,
    data: *mut c_void,
) {
    // SAFETY: as in `near_heap_limit`.
    let watched = unsafe { &*data.cast::<Watched>() };
    // SAFETY: V8 passes the isolate that calls, and lets it be asked for its figures here.
    let mut isolate = unsafe { v8::Isolate::from_raw_isolate_ptr(isolate) };
    let is_full = kind == FULL_COLLECTION;
    let mut was_full = is_full;
    let mut after = watched.share.collected(&mut isolate, is_full);
    if after == After::CollectAllNow {
        // V8 lets a callback collect garbage, and calls neither this one nor `collecting` for that.
        watched.collecting(true);
        isolate.low_memory_notification();
        after = watched.share.collected_now(&mut isolate);
        was_full = true;
        watched.running.control.collection_ends();
    }
    match after {
        After::Enough => {}
        After::Stop => watched.stop(),
        // V8 gives up here too when it finds no room while it collects.
        After::Lose => lose_this_thread(Lost::OutOfMemory),
        After::CollectAll | After::CollectAllNow => {
            // Between two steps of the program it costs least: less is alive then than inside a call.
            let handle = isolate.thread_safe_handle();
            heap::interrupt(&handle, collect_all, ptr::null_mut());
        }
    }
    // After V8 has come to its limit it collects garbage first, with this flag, and then makes what it came to it for.
    // A call of its own code may go on for long after that, and no interrupt comes before its end.
    let last_resort = v8::GCCallbackFlags::kGCCallbackFlagLastResort;
    if flags & last_resort != last_resort {
        watched.lower_limit(&mut isolate);
    }
    let control = &watched.running.control;
    let full = was_full.then(|| watched.collects_since.get().elapsed());
    control.garbage.collected(watched.share.known(), full);
    if is_full {
        control.collection_ends();
    }
    // Not after any other collection: `lower_limit` has just said that nothing is needed.
    watched.share.wait_for_room_for_code();
}

/// Collects the garbage of the program if it was asked to, see `garbage` and `code`. For its own thread, between two steps.
pub(crate) fn collect_if_asked(isolate: &mut v8::Isolate) {
    let watched = watched(isolate);
    let control = &watched.running.control;
    let javascript = &control.memory.javascript;
    loop {
        let mut is_for_code = javascript.is_asked() && !control.is_stopped();
        if !is_for_code && control.asked_at().is_none() {
            return;
        }
        // Much can come without any collection, and too much is a reason not to. V8 is asked, since we do not see it all: not
        // the pages V8 has kept of others, nor machine code.
        heap::count(isolate, false);
        control.garbage.grown(watched.share.known());
        if is_for_code && control.garbage.may_take_long() {
            is_for_code = false;
            javascript.cannot_collect();
        }
        // Else V8 has done so of its own accord meanwhile. What it says of machine code is not known then.
        if is_for_code || control.garbage.worth() > 0 {
            // Not `MemoryPressureLevel::Critical`, though that often collects only once: it also closes the pages that V8
            // keeps of ended programs, whoever they were. That can be hundreds of MiB, and this program would pay for it.
            counts::collects_when_asked();
            isolate.low_memory_notification();
        }
        if is_for_code {
            javascript.has_collected();
        }
        // Others may have come to need the room for machine code while it collected. That is asked for once, and may be
        // forgotten here. So it is looked at again, after this.
        control.has_collected();
        watchdog::news();
    }
}

/// V8 calls this between two steps of a program that was asked to: see
/// [`Control::ask_to_collect`](crate::control::Control::ask_to_collect).
pub(crate) unsafe extern "C" fn collect_between_steps(
    isolate: v8::UnsafeRawIsolatePtr,
    _: *mut c_void,
) {
    // SAFETY: as in `collect_all`.
    let mut isolate = unsafe { v8::Isolate::from_raw_isolate_ptr(isolate) };
    collect_if_asked(&mut isolate);
}

/// V8 calls this between two steps of the program.
unsafe extern "C" fn collect_all(isolate: v8::UnsafeRawIsolatePtr, _: *mut c_void) {
    // SAFETY: V8 passes the isolate that calls, on its own thread, and lets it collect garbage here.
    let mut isolate = unsafe { v8::Isolate::from_raw_isolate_ptr(isolate) };
    isolate.low_memory_notification();
}

thread_local! {
    /// The run on this thread. V8's handlers for the worst get no pointer to it, so it is here.
    static RUNNING: RefCell<Option<Arc<Running>>> = const { RefCell::new(None) };
    /// An isolate that no run waits for is made on this thread.
    static IS_AHEAD: Cell<bool> = const { Cell::new(false) };
}

/// If V8 cannot go on in `body`, that is the end of the process, but not at once: the runs beside it may end first.
pub(crate) fn ahead<R>(body: impl FnOnce() -> R) -> R {
    IS_AHEAD.set(true);
    let result = body();
    IS_AHEAD.set(false);
    result
}

/// For tests: the run on this thread.
#[cfg(test)]
pub(crate) fn running_here() -> Option<Arc<Running>> {
    RUNNING.with_borrow(Clone::clone)
}

/// If V8 cannot go on in `body`, the end of `running` is reported.
pub(crate) fn guarded<R>(running: &Arc<Running>, body: impl FnOnce() -> R) -> R {
    RUNNING.set(Some(running.clone()));
    let result = body();
    RUNNING.set(None);
    result
}

/// V8 calls this when an allocation failed for good.
unsafe extern "C" fn out_of_memory(_: *const c_char, _: &v8::OomDetails) {
    lose_this_thread(Lost::OutOfMemory);
}

/// The run whose thread cannot go on and may not even say so, on its way to [`report_lost`]: one place for
/// each reason.
static LOST: [AtomicPtr<Running>; Lost::ALL.len()] =
    [const { AtomicPtr::new(ptr::null_mut()) }; Lost::ALL.len()];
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
    sys::catch_overflows(
        || hand_over(Lost::StackFull),
        // V8 found no room for a part of a state.
        || hand_over(Lost::OutOfMemory),
    )
}

/// Runs in a signal handler or inside `malloc`, so it only passes on whose thread this is, and why it is
/// lost. Can come twice for one thread: [`lose_this_thread`] is no safer from the end of the stack than
/// others.
fn hand_over(why: Lost) {
    let running = RUNNING.try_with(|running| running.try_borrow().ok()?.clone());
    let running = match running.ok().flatten() {
        Some(running) => Arc::into_raw(running).cast_mut(),
        None if IS_AHEAD.get() => no_run_yet(),
        None => nobody(),
    };
    while LOST[why as usize]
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

/// Nor this one: it stands for an isolate that no run waits for.
fn no_run_yet() -> *mut Running {
    ptr::without_provenance_mut(2)
}

fn report_lost() {
    loop {
        HANDED_OVER.wait();
        for why in Lost::ALL {
            let running = LOST[why as usize].swap(ptr::null_mut(), Ordering::Acquire);
            if running.is_null() {
                continue;
            }
            if running == nobody() {
                die_outside(why);
            }
            if running == no_run_yet() {
                spare::is_lost(why);
                continue;
            }
            // SAFETY: `hand_over` made it of an `Arc` and left it to us.
            unsafe { Arc::from_raw(running) }.lose(why);
        }
    }
}

/// The program on this thread asks for memory it must not have, in a place that cannot refuse. Its
/// thread stays here for ever, whatever lock it holds.
///
/// Called inside `malloc`, so nothing here allocates.
pub(crate) fn lose_in_malloc() -> ! {
    hand_over(Lost::OutOfMemory);
    loop {
        thread::sleep(Duration::MAX);
    }
}

/// Whether V8 has this thread in `Atomics.wait`, or in what WebAssembly has like it.
///
/// Can be called inside `malloc`, as `sample_this_thread` can.
pub(crate) fn is_in_atomics_wait() -> bool {
    /// Of `v8::StateTag`. V8 promises that the numbers stay.
    const ATOMICS_WAIT: u16 = 7;
    let mut of_us = Sample::default();
    // SAFETY: `of_us` is a whole `Sample`.
    unsafe { sample_this_thread(&mut of_us) };
    of_us.state == ATOMICS_WAIT
}

/// `v8::SampleInfo`. V8 writes as much as its own has, whatever the size of this one is.
#[repr(C)]
#[derive(Default)]
struct Sample {
    _frames: [usize; 4],
    state: u16,
    _embedder: [u16; 3],
}

/// Has V8 say in `into` what this thread does. Does nothing if no isolate is entered here.
///
/// Can be called inside `malloc`: V8 made this for profilers that interrupt a thread anywhere, so it neither
/// allocates nor waits for a lock. It goes on to walk the stack, also where no frame is asked for, and that
/// it must not do here: `NO_STACK` keeps it from the first step.
///
/// # Safety
///
/// `into` can be written to for the size of a `Sample`.
unsafe fn sample_this_thread(into: *mut Sample) {
    /// `v8::RegisterState`: `pc`, `sp`, `fp`, `lr`, and a pointer that may be null.
    #[repr(C)]
    struct Registers([usize; 5]);
    /// V8 reads the stack only from `sp` up to where it was entered. From here up there is nothing.
    /// With 0 every address was on the stack for it, and it read at 0.
    const NO_STACK: Registers = Registers([0, usize::MAX, 0, 0, 0]);
    unsafe extern "C" {
        // The `v8` crate does not have these. Should V8 rename them, this does not link.
        #[link_name = "_ZN2v87Isolate13TryGetCurrentEv"]
        fn current() -> *mut c_void;
        #[link_name = "_ZN2v87Isolate14GetStackSampleERKNS_13RegisterStateEPPvmPNS_10SampleInfoE"]
        fn sample(
            isolate: *mut c_void,
            registers: *const Registers,
            frames: *mut *mut c_void,
            limit: usize,
            sample: *mut Sample,
        );
    }
    // SAFETY: reads a variable of this thread.
    let isolate = unsafe { current() };
    if !isolate.is_null() {
        // SAFETY: the isolate is entered on this thread, so nobody else takes it down meanwhile. While this thread
        // does, or makes it, it runs no program and has no context, and V8 stops before it looks at one. V8 only
        // reads the registers, finds no address between `sp` and the end of the stack, so it reads none, writes no
        // frame, as there is room for none, and fills the sample. That is no larger than `Sample`: a test looks.
        unsafe { sample(isolate, &NO_STACK, ptr::null_mut(), 0, into) };
    }
}

/// No program is at fault, so there is nobody to report to.
fn die_outside(why: Lost) -> ! {
    engine::die(format_args!("{}: outside any program", why.name()))
}

/// V8 cannot go on here, and its frames cannot be unwound. Ending the process at once would end
/// every other program in it, so this thread sleeps for ever, its isolate with it, until the process
/// ends for this reason. Another thread reports: here the stack may be nearly full, and then this one
/// would keep every lock it takes. If it is neither the thread of a run nor of an isolate made ahead, there is nobody to
/// report to, and the process ends for the reason `why`.
pub(crate) fn lose_this_thread(why: Lost) -> ! {
    let is_a_runs = RUNNING.try_with(|running| running.borrow().is_some());
    if !is_a_runs.unwrap_or(false) && !IS_AHEAD.get() {
        die_outside(why);
    }
    hand_over(why);
    loop {
        thread::park();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Collections {
        began_beside_the_program: Cell<u32>,
        full: Cell<u32>,
    }

    unsafe extern "C" fn begins(
        _: v8::UnsafeRawIsolatePtr,
        kind: v8::GCType,
        _: v8::GCCallbackFlags,
        data: *mut c_void,
    ) {
        // SAFETY: the test keeps it until its isolate is gone, and only its thread uses it.
        let collections = unsafe { &*data.cast::<Collections>() };
        let count = match kind {
            v8::GCType::kGCTypeIncrementalMarking => &collections.began_beside_the_program,
            v8::GCType::kGCTypeMarkSweepCompact => &collections.full,
            _ => return,
        };
        count.set(count.get() + 1);
    }

    /// What dies after V8 has looked at it stays until the next collection, and counts for the heap
    /// limit. If V8 looks while the program runs, chance decides how much that is.
    #[test]
    fn a_full_collection_never_begins_beside_the_program() {
        engine::start(engine::abort);
        let collections = Collections::default();
        let params = v8::CreateParams::default().heap_limits(0, 64 << 20);
        let mut isolate = counts::isolate(params);
        let data = ptr::from_ref(&collections).cast_mut().cast();
        isolate.add_gc_prologue_callback(begins, data, v8::GCType::kGCTypeAll);
        {
            v8::scope!(let scope, &mut isolate);
            let context = counts::context(scope);
            let scope = &mut v8::ContextScope::new(scope, context);
            let source = "for (let round = 0; round < 20; round++) {
                 const kept = [];
                 for (let i = 0; i < 500000; i++) kept.push({ i });
               }";
            let source = v8::String::new(scope, source).unwrap();
            let name = v8::String::empty(scope).into();
            let origin =
                v8::ScriptOrigin::new(scope, name, 0, 0, false, 0, None, false, false, false, None);
            let script = counts::script(scope, source, &origin).unwrap();
            script.run(scope).unwrap();
        }
        drop(isolate);
        assert_ne!(collections.full.get(), 0, "it has to be tried");
        assert_eq!(collections.began_beside_the_program.get(), 0);
    }

    thread_local! {
        static IN_FRONT: Cell<Option<InFront>> = const { Cell::new(None) };
    }

    /// A `Sample` with memory behind it that nobody has a reason to write to.
    #[repr(C)]
    struct InFront {
        sample: Sample,
        behind: [u8; 256],
    }

    /// V8 writes as much as a `v8::SampleInfo` has in its own headers. If this fails after an update of V8, compare
    /// `Sample` with that.
    #[test]
    fn v8_writes_nothing_behind_a_sample() {
        // A field V8 adds is most likely 0 or null here.
        const UNTOUCHED: u8 = 0xA5;
        // Of `v8::StateTag`: a program runs, and a function that it calls is part of that. No state is `NONE`.
        const JS: u16 = 0;
        const NONE: u16 = u16::MAX;
        engine::start(engine::abort);
        let mut isolate = counts::isolate(v8::CreateParams::default());
        v8::scope!(let scope, &mut isolate);
        let context = counts::context(scope);
        let scope = &mut v8::ContextScope::new(scope, context);
        // Called by a program, as in `Atomics.wait`: without one V8 stops earlier.
        let function = v8::Function::builder(
            |_: &mut v8::PinScope<'_, '_>,
             _: v8::FunctionCallbackArguments<'_>,
             _: v8::ReturnValue<'_, v8::Value>| {
                let mut in_front = InFront {
                    sample: Sample {
                        state: NONE,
                        ..Sample::default()
                    },
                    behind: [UNTOUCHED; 256],
                };
                // SAFETY: a `Sample` is the first in there. The pointer is one to all of it, so that what V8 may write
                // behind the sample is still ours.
                unsafe { sample_this_thread((&raw mut in_front).cast()) };
                IN_FRONT.set(Some(in_front));
            },
        )
        .build(scope)
        .unwrap();
        let name = v8::String::new(scope, "look").unwrap();
        let global = context.global(scope);
        global.set(scope, name.into(), function.into()).unwrap();
        let source = v8::String::new(scope, "look()").unwrap();
        let origin = v8::ScriptOrigin::new(
            scope,
            name.into(),
            0,
            0,
            false,
            0,
            None,
            false,
            false,
            false,
            None,
        );
        let script = counts::script(scope, source, &origin).unwrap();
        script.run(scope).unwrap();
        let InFront { sample, behind } = IN_FRONT.take().expect("the program has called it");
        assert_eq!(
            sample.state, JS,
            "V8 has filled it, and this is in its place"
        );
        assert_eq!(behind, [UNTOUCHED; 256]);
    }
}
