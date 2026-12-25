//! One isolate ahead: made before there is a run for it, so that the run need not wait for that.
//!
//! It is empty, with a context in which nothing but our own code has run, and it waits on the thread it was made on: V8
//! binds an isolate to its thread, and its limits are set when it is made. The next plain run with these limits is handed
//! to that thread, whoever's it is. Until then the isolate is nobody's: no tenant, account or share is in it, and
//! [`RunIsolate::from_blank`](crate::isolate::RunIsolate::from_blank) puts in those of the run.
//!
//! - **When it is made.** On the thread of a plain run that came to its own end, after that was said and all of the run is
//!   gone. Nobody waits for it: a run that comes meanwhile makes its own isolate as always. And only if the last
//!   two plain runs had the same limits, so runs whose limits always change cause no work.
//!   Nor while the programs at work leave no processor for it: it would take one from them. See [`is_busy`].
//! - **How many.** One, or one that is being made. So for each run that ends there is at most one more isolate.
//! - **When it goes.** It has no share of the heap, so it keeps no run from being accepted. It is made only if there is
//!   room for more than it needs, see [`Room::ahead`], and is the first thing to go when that gets less.
//!
//! [`let_go`] is called inside of V8, under its locks. So nothing here allocates, or calls V8, while it has the lock.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::counts;
use crate::heap::{self, Room};
use crate::isolate::Blank;
use crate::program::Program;
use crate::run::{self, Running};
use crate::watchdog;

/// A run that was accepted.
pub(crate) struct Job {
    // In this order: see `run::on_thread`.
    pub(crate) program: Program,
    pub(crate) running: Arc<Running>,
}

/// On the thread it was made on.
pub(crate) struct Spare {
    pub(crate) context: v8::Global<v8::Context>,
    pub(crate) blank: Blank,
}

/// The limits that are set when an isolate is made. All others are the run's.
#[derive(Clone, Copy, PartialEq)]
struct Fits {
    heap_bytes: usize,
    array_buffer_bytes: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Place {
    Empty,
    /// A thread makes one, or is about to.
    Making,
    /// It waits for a run.
    Ready,
    /// `State::job` is for it.
    Taken,
    /// Its thread has yet to see that it has to go.
    Unwanted,
}

struct State {
    is_wanted: bool,
    /// That this process may use.
    processors: usize,
    /// Of the plain run that was accepted last.
    last: Option<Fits>,
    /// Those of the one before were the same.
    came_again: bool,
    place: Place,
    /// Of the isolate that has the place.
    fits: Option<Fits>,
    job: Option<Job>,
}

static STATE: Mutex<State> = Mutex::new(State {
    is_wanted: false,
    processors: 1,
    last: None,
    came_again: false,
    place: Place::Empty,
    fits: None,
    job: None,
});
static CHANGED: Condvar = Condvar::new();

fn lock() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

impl State {
    /// What to make one for, if one is to be made.
    fn fits_next(&self) -> Option<Fits> {
        let may_be_made = self.is_wanted && self.came_again && self.place == Place::Empty;
        self.last.filter(|_| may_be_made)
    }

    fn drop_spare(&mut self) {
        if matches!(self.place, Place::Making | Place::Ready) {
            self.place = Place::Unwanted;
            CHANGED.notify_all();
        }
    }
}

/// From now on the process keeps one isolate ready for the next run without a [snapshot](Program::snapshot), so that
/// this run begins sooner. Off if this is not called.
///
/// It is made when such a run has come to its own end, if the last two had the same
/// [`heap_bytes`](crate::Limits::heap_bytes) and [`array_buffer_bytes`](crate::Limits::array_buffer_bytes), and serves
/// one run with these, of any [tenant](Program::tenant). No program has run in it. While it waits it takes
/// 1 to 3 MB and a thread. It goes when the heaps of the programs need the room, and no run is refused because of it.
///
/// It does not make the work less, only earlier: a process that is busy all the time gains nothing. So none is made while
/// as many programs are at work as there are processors, the next one counted too. A program that waits for a host function
/// or a timer is not at work.
///
/// Asks the system how many processors there are for this process, so call it before the process gives up its access
/// to files. If the system does not say, it counts as one.
///
/// ```
/// isotape_core::keep_a_spare();
/// ```
pub fn keep_a_spare() {
    keep_a_spare_beside(std::thread::available_parallelism().map_or(1, usize::from));
}

/// The same for so many processors. For tests.
#[doc(hidden)]
pub fn keep_a_spare_beside(processors: usize) {
    // On macOS its first use takes memory. Under the lock a program inside of V8 could be lost for that, see `let_go`.
    CHANGED.notify_all();
    let mut state = lock();
    state.is_wanted = true;
    state.processors = processors;
}

/// Whether the programs at work need all the processors, once the next run is there. A process that runs nothing else is
/// never busy: it has nothing to do but this.
///
/// Those that wait are asked only here, once for each isolate that could be made. For that a program notes that it waits in
/// memory of its own, and nothing is written that programs share.
fn is_busy(processors: usize) -> bool {
    let at_work = heap::how_many_run().saturating_sub(watchdog::how_many_wait());
    at_work > 0 && at_work + 1 >= processors
}

/// Nothing begins in this process any more, or nothing new should.
pub(crate) fn keep_none() {
    let mut state = lock();
    state.is_wanted = false;
    state.drop_spare();
}

/// Others need the room. Returns before it is there. V8 keeps next to nothing of an isolate without a program, so its
/// thread need not empty V8's store. A run that waits for just that hears when the isolate is gone, and does so.
pub(crate) fn let_go() {
    lock().drop_spare();
}

/// Hands the run to the spare isolate. Gives it back if there is none for it.
pub(crate) fn give(job: Job) -> Option<Job> {
    if job.program.snapshot.is_some() {
        return Some(job);
    }
    let fits = Fits {
        heap_bytes: job.program.limits.heap_bytes,
        array_buffer_bytes: job.program.limits.array_buffer_bytes,
    };
    let mut state = lock();
    state.came_again = state.last.replace(fits) == Some(fits);
    if state.place != Place::Ready {
        return Some(job);
    }
    if state.fits == Some(fits) {
        state.place = Place::Taken;
        state.job = Some(job);
        // Before that the thread would wake to find the lock taken, and sleep once more.
        drop(state);
        CHANGED.notify_all();
        return None;
    }
    if state.came_again {
        // The end of this run makes the place free for one that fits.
        state.drop_spare();
    }
    Some(job)
}

/// The place for a spare one, which this thread will make.
pub(crate) struct Reserved(Fits);

/// A plain run has come to its end on this thread. Whether to make a spare isolate here once all of it is gone.
pub(crate) fn reserve() -> Option<Reserved> {
    let processors = {
        let state = lock();
        state.fits_next()?;
        state.processors
    };
    // Without the lock, which is taken inside of V8 too.
    if is_busy(processors) {
        return None;
    }
    let mut state = lock();
    let fits = state.fits_next()?;
    state.place = Place::Making;
    state.fits = Some(fits);
    Some(Reserved(fits))
}

impl Reserved {
    /// Makes it, and waits until there is a run for it. `None` if it has to go before that.
    pub(crate) fn make(self) -> Option<(Job, Spare)> {
        let Some(spare) = Spare::make(self.0) else {
            set_empty(&mut lock());
            return None;
        };
        spare.wait()
    }
}

fn set_empty(state: &mut State) {
    state.place = Place::Empty;
    state.fits = None;
    CHANGED.notify_all();
}

impl Spare {
    /// Waits until there is a run for it. `None` if it has to go before that.
    pub(crate) fn wait(self) -> Option<(Job, Self)> {
        let mut state = lock();
        if state.place == Place::Making {
            state.place = Place::Ready;
            CHANGED.notify_all();
        }
        loop {
            match state.place {
                Place::Taken => {
                    let job = state.job.take().expect("`give` sets both at once");
                    set_empty(&mut state);
                    return Some((job, self));
                }
                Place::Unwanted => {
                    drop(state);
                    counts::spare_dropped();
                    heap::give_up(self);
                    set_empty(&mut lock());
                    return None;
                }
                _ => state = CHANGED.wait(state).unwrap_or_else(PoisonError::into_inner),
            }
        }
    }

    /// `None` if there is too little room.
    fn make(fits: Fits) -> Option<Self> {
        let room = Room::ahead(heap::ENOUGH_FOR_A_SPARE)?;
        let mut blank = Blank::ahead(fits.heap_bytes, fits.array_buffer_bytes);
        let context = {
            v8::scope!(let scope, &mut blank.isolate);
            let context = counts::context_ahead(scope);
            let scope = &mut v8::ContextScope::new(scope, context);
            run::open(scope)
                .expect("no program has run in this context yet that could make this fail");
            v8::Global::new(scope, context)
        };
        drop(room);
        Some(Self { context, blank })
    }
}

/// Whether there is a spare isolate, once it is known: waits for one that is being made or has to go. For tests: when
/// all of a run is gone, it is decided whether one will be made.
#[doc(hidden)]
pub fn has_spare() -> bool {
    let mut state = lock();
    while !matches!(state.place, Place::Empty | Place::Ready) {
        state = CHANGED.wait(state).unwrap_or_else(PoisonError::into_inner);
    }
    state.place == Place::Ready
}

#[cfg(all(test, feature = "ptrcomp"))]
pub(crate) mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use isotape_protocol::Violation;

    use super::*;
    use crate::run::tests::is_alone;
    use crate::{Input, Limits, Lost, Outlet, Run, process};

    /// It goes with all that is left of its run.
    struct Silent(#[expect(dead_code, reason = "it only has to go")] mpsc::Sender<()>);

    impl Outlet for Silent {
        fn call(&self, _: u32, _: &mut Vec<u8>) {
            unreachable!("no host functions");
        }
        fn leaving(&self, _: Lost) {
            unreachable!("every program ends");
        }
        fn worn_out(&self, _: u32) {
            unreachable!("nothing is left behind");
        }
        fn ended(&self, _: Vec<u8>) {}
        fn broken(&self, violation: Violation) -> ! {
            panic!("{violation}")
        }
    }

    #[test]
    fn one_that_goes_with_a_cancelled_run_is_counted() {
        if !is_alone("spare::tests::one_that_goes_with_a_cancelled_run_is_counted") {
            return;
        }
        keep_a_spare();
        let start = || {
            let (alive, gone) = mpsc::channel();
            let run = crate::start(Program::new("export default 1"), Silent(alive)).unwrap();
            (run, move || assert!(gone.recv().is_err()))
        };
        while !has_spare() {
            let (run, gone) = start();
            // It keeps the outlet too.
            drop(run);
            gone();
        }
        // It gets the isolate, and cannot begin.
        let _hold = heap::Hold::new();
        let (run, gone) = start();
        run.cancel();
        drop(run);
        gone();
        assert!(!has_spare());
        assert_eq!(counts::counts().spares_dropped, 1);
    }

    #[derive(Debug, PartialEq)]
    enum Said {
        Call,
        /// The number of its outcome in the protocol.
        Ended(u8),
    }

    const CANCELLED: Said = Said::Ended(3);
    const INPUT_TOO_LARGE: Said = Said::Ended(4);

    /// It goes with all that is left of its run.
    struct Tells(mpsc::Sender<Said>);

    impl Outlet for Tells {
        fn call(&self, _: u32, _: &mut Vec<u8>) {
            self.0.send(Said::Call).unwrap();
        }
        fn leaving(&self, _: Lost) {
            unreachable!("every program stops");
        }
        fn worn_out(&self, _: u32) {
            unreachable!("nothing is left behind");
        }
        fn ended(&self, body: Vec<u8>) {
            self.0.send(Said::Ended(body[0])).unwrap();
        }
        fn broken(&self, violation: Violation) -> ! {
            panic!("{violation}")
        }
    }

    /// The bound of the process has to know whose memory it is. That of a spare isolate is nobody's.
    #[test]
    fn a_run_that_takes_one_counts_for_its_tenant_from_then_until_it_is_gone() {
        const MIB: usize = 1 << 20;
        if !is_alone(
            "spare::tests::a_run_that_takes_one_counts_for_its_tenant_from_then_until_it_is_gone",
        ) {
            return;
        }
        keep_a_spare_beside(64);
        let start = |code: &str, input: Option<Input>| {
            let (says, hears) = mpsc::channel();
            let mut program = Program::new(code)
                .tenant(7)
                .host_function("call")
                .limits(Limits {
                    array_buffer_bytes: MIB,
                    wall_time: Duration::from_secs(600),
                    cpu_time: Duration::from_secs(600),
                    ..Limits::default()
                });
            program.input = input;
            (crate::start(program, Tells(says)).unwrap(), hears)
        };
        // What it says until nothing of it is left. The run keeps the outlet too.
        let until_gone = |run: Run, hears: &mpsc::Receiver<Said>| {
            drop(run);
            hears.iter().collect::<Vec<_>>()
        };
        let is_nobody_here = || {
            let (allowed, accounts) = process::who_is_here();
            allowed == 0 && accounts.is_empty()
        };
        // Isolates that runs have made for themselves.
        let made = || {
            let counts = counts::counts();
            counts.isolates - counts.isolates_ahead
        };
        let one_waits = || {
            while !has_spare() {
                let (run, hears) = start("export default 1", None);
                until_gone(run, &hears);
            }
            assert!(is_nobody_here());
            made()
        };

        let before = one_waits();
        let (run, hears) = start(
            "export default (_, host) => {
                const kept = Array.from({ length: 1000 }, () => new ArrayBuffer(1000));
                host.call();
                while (kept);
            }",
            None,
        );
        assert_eq!(hears.recv(), Ok(Said::Call));
        let (allowed, accounts) = process::who_is_here();
        let [account] = &accounts[..] else {
            panic!("{} accounts", accounts.len());
        };
        assert_eq!((allowed, account.tenant()), (MIB, 7));
        assert_eq!(account.buffers(), (1_000_000, MIB));
        assert!(account.holes.held() >= 1_000_000);
        run.cancel();
        assert_eq!(until_gone(run, &hears), [CANCELLED]);
        assert!(is_nobody_here());
        assert_eq!(account.buffers(), (0, 0));
        // V8 keeps a few small blocks of it for ever.
        assert!(account.holes.held() < 100_000);
        assert_eq!(made(), before);

        // One that fails before its code begins: there is no room for its input, 2 MiB of bytes.
        let before = one_waits();
        // Their length after the 9, and long ones begin at a multiple of 8.
        let mut bytes = vec![9, 0x80, 0x80, 0x80, 0x01, 0, 0, 0];
        bytes.resize(bytes.len() + 2 * MIB, 1);
        let input = Input::in_message(&Arc::new(bytes), 0);
        let (run, hears) = start("export default 1", Some(input));
        assert_eq!(until_gone(run, &hears), [INPUT_TOO_LARGE]);
        assert!(is_nobody_here());
        assert_eq!(made(), before);

        // One that is cancelled when it has been given to the thread of the isolate and has not begun.
        let before = one_waits();
        let _hold = heap::Hold::new();
        let (run, hears) = start("export default 1", None);
        assert!(is_nobody_here());
        run.cancel();
        assert_eq!(until_gone(run, &hears), [CANCELLED]);
        assert!(is_nobody_here());
        assert!(!has_spare());
        assert_eq!(made(), before);
    }

    /// Lost while it holds the lock, a program would keep it. This can fail on macOS only.
    #[test]
    fn a_program_that_makes_one_go_takes_no_memory() {
        if !is_alone("spare::tests::a_program_that_makes_one_go_takes_no_memory") {
            return;
        }
        keep_a_spare();
        // The first one: nobody has waited for it yet, or heard of it.
        lock().place = Place::Making;
        crate::malloc::without_room(&Arc::default(), let_go);
        assert!(has_to_go());
    }

    /// One that waits, but for [`Spare::wait`].
    pub(crate) fn ready_one() -> Spare {
        let Limits {
            heap_bytes,
            array_buffer_bytes,
            ..
        } = Limits::default();
        let spare = Spare::make(Fits {
            heap_bytes,
            array_buffer_bytes,
        });
        pretend_one();
        spare.expect("there is room")
    }

    /// As if one waited.
    pub(crate) fn pretend_one() {
        lock().place = Place::Ready;
    }

    pub(crate) fn has_to_go() -> bool {
        lock().place == Place::Unwanted
    }
}
