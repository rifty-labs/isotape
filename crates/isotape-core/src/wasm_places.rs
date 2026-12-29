//! How much of V8's table of WebAssembly functions is open.
//!
//! V8 has one such table for the whole process, with a place for each function that a module defines and for each kind of function
//! that an instance imports. It opens the table in segments and cannot make it longer, and when all are open it ends the process.
//! So nobody may get there. One line holds, see [`fits`]:
//!
//! **what is open + the most that all calls can still open that have begun <= what there is, less something to spare.**
//!
//! A call is a constructor of a module or an instance. Once it has begun nobody can stop it. So it promises first how much it can open at the
//! most, and takes that back when it has returned: what it has opened shows in the number that is read from V8, see [`table`].
//!
//! **Full collections open some too.** V8 takes the whole list of free places away for each of them, whoever's it is, to look through it. If a
//! module is being made just then, it opens one segment more than it needs. So each full collection promises one from before it begins until it
//! is over, see [`collection_begins`]. If there is no room for that, it waits until no module is being made.
//!
//! A call without room waits for the calls of others too, but for a fifth of a second at the most, see [`Mine::begin`]. A collection waits as long
//! as modules are being made. So that nobody waits in a circle there, whoever others can wait for never waits to collect: it promises some
//! collections at once, before anybody can wait for it. That is who makes a module, and who holds an [`Ahead`].
//!
//! V8 can have more places open than programs have. If there are far more, the process is replaced, see [`Mine::wears_out`].

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::control::MOST_STILL;
use crate::{isolate, malloc};

pub(crate) use table::is_known;

/// The functions that all modules of one program can define together. Twice as many as the module with the most we know has, a pandoc
/// with 649,730. That one has 270 MiB, and is refused for its size today. The next one after it has 134,405.
pub(crate) const MAX_FUNCTIONS: usize = 20 * 64 * 1024;

/// The imports that one instance can have. The largest module we know has 834, and two like that have room at a time.
pub(crate) const MAX_IMPORTS_AT_ONCE: usize = 1500;

/// What stays closed in any case, for what goes over the line:
///
/// - V8 can still be opening a segment for a collection that is just over. It does that under a lock, so this is one.
/// - A module for which V8 collects more often than [`AHEAD_OF_A_MODULE`], and whoever has an [`Ahead`] and collects more often than that. Each such
///   collection can be one.
/// - A collection that has waited for [`MOST_STILL`] and goes on. A thread can do that once in so long, and only if another one says all that
///   time that it makes a module.
///
/// At most 64 programs are in a process. So there is room for one such collection of each of the others at the same time. More than that is
/// not ruled out, but we know of no way to it: of some 3,000 modules, with up to 1.3 million functions or 90 MiB of code, and with heaps
/// from 8 to 256 MiB that were full or nearly so, none had more than one collection.
const TO_SPARE: usize = 64;

/// So many full collections are promised at once by whoever has an [`Ahead`]. One call of `low_memory_notification` makes up to
/// [`MOST_IN_A_ROW`]. What one has opened is in V8's number when it is over, and all of these stay promised for the next ones.
const AHEAD: usize = 8;

/// The same for a module. Before V8 takes its places it can collect 11 times: twice if there is much machine code in the process
/// (`CollectGarbageOnMemoryPressure`), and if it finds no addresses for this one, twice and then [`MOST_IN_A_ROW`]
/// (`RetryCustomAllocate`). After that it can still copy a long text of the module to the heap, and what that takes is in [`TO_SPARE`].
const AHEAD_OF_A_MODULE: usize = 16;

/// `kMaxNumberOfAttempts` of `Heap::CollectAllAvailableGarbage` in V8's `src/heap/heap.cc`.
const MOST_IN_A_ROW: usize = 7;

/// A call that opens no more than that finds room also when larger ones find none: a module of up to half a million functions, which is enough
/// for all but one of the 76 npm packages we looked at, or an instance with so many imports.
const SMALL: usize = 80;
/// For those.
const FOR_SMALL: usize = 3 * SMALL;

/// With so many segments open beyond what the places need that programs have, the process takes no new programs. V8 goes through all free
/// places in each full collection of any program.
const MOST_BEYOND: usize = 64;

const _: () = assert!(
    MAX_IMPORTS_AT_ONCE + MOST_BEYOND <= room(MAX_IMPORTS_AT_ONCE)
        && segments(MAX_FUNCTIONS) + MOST_BEYOND <= room(segments(MAX_FUNCTIONS)),
    "all that one call can ask for fits into a process that is not worn out"
);
const _: () = assert!(
    Call::module(500_000).opens <= SMALL && SMALL <= FOR_SMALL,
    "a small call has room where larger ones have none"
);
const _: () = assert!(
    MOST_IN_A_ROW <= AHEAD && 2 + 2 + MOST_IN_A_ROW <= AHEAD_OF_A_MODULE,
    "what V8 is known to make is paid for"
);

/// How many segments have to be open for so many places that are taken one right after the other.
const fn segments(places: usize) -> usize {
    places.div_ceil(table::PLACES_IN_A_SEGMENT)
}

/// How much can be open and promised together at the most.
const ALL: usize = table::SEGMENTS - TO_SPARE;

/// The same when a call begins that can open so many.
const fn room(opens: usize) -> usize {
    if opens <= SMALL { ALL } else { ALL - FOR_SMALL }
}

/// What all calls that have begun can still open, and all full collections.
static PROMISED: AtomicUsize = AtomicUsize::new(0);
/// How many threads are making a module.
static MAKING: AtomicUsize = AtomicUsize::new(0);
/// The places of all programs whose isolate is there. Changed only under the lock of [`AMOUNTS`].
static PLACES: AtomicUsize = AtomicUsize::new(0);
/// Whether the service has been told that the process is worn out for this.
static IS_WORN_OUT: AtomicBool = AtomicBool::new(false);

/// What a call takes.
#[derive(Clone, Copy)]
pub(crate) struct Call {
    places: usize,
    /// Segments, at the most.
    opens: usize,
    is_a_module: bool,
}

impl Call {
    /// V8 takes the places of a module one right after the other, so it fills a segment before it opens the next. It opens one more for each
    /// full collection that falls into that. Those of other threads promise that themselves. Those of its own thread, which open one for
    /// the modules of others, are promised here, so that it never waits: see [`AHEAD_OF_A_MODULE`].
    pub(crate) const fn module(functions: usize) -> Self {
        Self {
            places: functions,
            opens: if functions == 0 {
                0
            } else {
                segments(functions) + 1 + AHEAD_OF_A_MODULE
            },
            is_a_module: true,
        }
    }

    /// V8 can compile something for each import before it takes the place, and that takes long enough for the free places to be away
    /// each time. One with 1,500 imports was seen to open 215 segments. It never opens more than this, whoever collects.
    pub(crate) fn instance(imports: usize) -> Self {
        Self {
            places: imports,
            opens: imports,
            is_a_module: false,
        }
    }
}

/// What one program has here. Only its thread uses it.
#[derive(Default)]
pub(crate) struct Mine {
    places: AtomicUsize,
    /// The places of the module that is being made.
    of_a_module: AtomicUsize,
    /// The segments that its places filled when its last call had returned.
    filled: AtomicUsize,
    /// By the calls that have not returned.
    promised: AtomicUsize,
    /// The places of those calls.
    taking: AtomicUsize,
    /// How many segments were open when the first of them began.
    before: AtomicUsize,
    /// How many of those other tenants needed at the least, see [`Amounts::needed_by_others`].
    others_needed: AtomicUsize,
}

/// There is no room, and the program has got none.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// Only beside what the program is still making itself. So nothing is wrong with the process.
    ByItself,
    /// The process is worn out, see [`wear_out`].
    WornOut { by: Option<u32> },
}

impl Mine {
    /// Waits for the calls of others for up to a fifth of a second. Most need far less. But V8 asks a program for its imports in the middle of
    /// one, and it can take as long as it likes for that.
    ///
    /// If it is a module, it is being made from here on: call [`is_made`](Self::is_made) when V8 has returned, whatever came of it.
    pub(crate) fn begin(&self, tenant: u32, call: Call) -> Result<(), Refused> {
        const LOOKS: usize = 200;
        /// So many if there is nobody to wait for. V8's number can be too high for a moment.
        const LOOKS_ALONE: usize = 10;
        const PAUSE: Duration = Duration::from_millis(1);

        if call.opens == 0 {
            return Ok(());
        }
        let own = self.promised.load(Ordering::Relaxed);
        let mut looks = 0;
        // In a row.
        let mut looks_alone = 0;
        let mut fits_without_own = false;
        let (open, others_need) = loop {
            // Before it reads what is open. Who begins in between has opened nothing yet.
            let others_need = with(|amounts| {
                amounts.forget_what_is_closed();
                amounts.needed_by_others(tenant).at_least
            });
            match fits(call, own) {
                Fits::Yes { open } => break (open, others_need),
                Fits::WithoutOwn => fits_without_own = true,
                Fits::No => (),
            }
            looks += 1;
            if PROMISED.load(Ordering::Relaxed) > own {
                looks_alone = 0;
            } else {
                // Maybe the last of the others has just returned, and there is room now.
                looks_alone += 1;
            }
            if looks_alone >= LOOKS_ALONE || looks_alone == 0 && looks >= LOOKS {
                return Err(if fits_without_own {
                    Refused::ByItself
                } else {
                    // What it asks for now does not count: it has got nothing.
                    Refused::WornOut {
                        by: wear_out(|amount| amount.holds + amount.wasted),
                    }
                });
            }
            thread::sleep(PAUSE);
        };
        if own == 0 {
            self.before.store(open, Ordering::Relaxed);
            self.others_needed.store(others_need, Ordering::Relaxed);
        }
        self.promised.store(own + call.opens, Ordering::Relaxed);
        self.taking.fetch_add(call.places, Ordering::Relaxed);
        self.places.fetch_add(call.places, Ordering::Relaxed);
        if call.is_a_module {
            self.of_a_module.store(call.places, Ordering::Relaxed);
        }
        // Before V8 takes the places. Else somebody could see more open than there are places for.
        change(tenant, |amount| {
            amount.holds += call.opens;
            amount.places += call.places;
            if call.is_a_module {
                amount.being_made += call.places;
            }
        });
        Ok(())
    }

    /// V8 has returned from the constructor of a module, or never came to begin with it. If nothing came of it, V8 has given its places back, so
    /// what it has opened for them is open beyond what is needed.
    pub(crate) fn is_made(&self, tenant: u32, has_failed: bool) {
        this_thread_makes_none();
        let places = self.of_a_module.swap(0, Ordering::Relaxed);
        if places == 0 {
            return;
        }
        let gives_back = if has_failed { places } else { 0 };
        self.taking.fetch_sub(gives_back, Ordering::Relaxed);
        self.places.fetch_sub(gives_back, Ordering::Relaxed);
        change(tenant, |amount| {
            amount.being_made -= places;
            amount.places -= gives_back;
        });
    }

    /// No call of the program goes on any more. Whether far more is open than there are places for: if it still is after a full collection,
    /// that is for [`wears_out`](Self::wears_out).
    pub(crate) fn have_returned(&self, tenant: u32) -> bool {
        let promised = self.promised.swap(0, Ordering::Relaxed);
        if promised == 0 {
            return false;
        }
        let needed = segments(self.taking.swap(0, Ordering::Relaxed));
        let before = self.before.load(Ordering::Relaxed);
        let is_worn_out = IS_WORN_OUT.load(Ordering::Relaxed);
        let expected = before + needed;
        let open = look(if is_worn_out {
            expected
        } else {
            expected.min(most_open())
        });
        // V8 has written on this thread what the calls have opened, so whoever sees that they promise no more sees that too.
        PROMISED.fetch_sub(promised, Ordering::Release);
        let fills = whole(self.places.load(Ordering::Relaxed));
        let filled = self.filled.swap(fills, Ordering::Relaxed);
        with(|amounts| {
            // After it has read what is open. Who begins in between can only seem to need more of it.
            let others_need = amounts
                .needed_by_others(tenant)
                .at_most
                .saturating_sub(self.others_needed.load(Ordering::Relaxed));
            // The rest can be of others too, if they have wasted it. But no more than these calls could open.
            let opened = open.saturating_sub(before + others_need).min(promised);
            amounts.change(tenant, |amount| {
                amount.holds = amount.holds + fills - filled - promised;
                amount.wasted += opened.saturating_sub(needed);
            });
            amounts.forget_what_is_closed();
        });
        !is_worn_out && open > most_open()
    }

    /// After a full collection, which closes the segments in which no place is taken. Whom to name if the process is worn out now, see [`wear_out`].
    pub(crate) fn wears_out() -> Option<u32> {
        let most = most_open();
        let open = look(most);
        // Somebody can have begun meanwhile and opened what it needs. Or it is gone, and what it has filled is open until the next collection.
        (open > most.max(most_open())).then(|| wear_out(|amount| amount.wasted))?
    }

    /// The isolate is gone, and with it what V8 had of the program. If it was stopped in the middle of a call, that has not returned.
    pub(crate) fn go(&self, tenant: u32) {
        // It is the thread of the isolate. Whatever way the program came to its end, the next one on it makes no module yet.
        this_thread_makes_none();
        // Most programs have no WebAssembly.
        if self.places.load(Ordering::Relaxed) == 0 && self.promised.load(Ordering::Relaxed) == 0 {
            return;
        }
        let places = self.places.swap(0, Ordering::Relaxed);
        let promised = self.promised.swap(0, Ordering::Relaxed);
        let filled = self.filled.swap(0, Ordering::Relaxed);
        let being_made = self.of_a_module.swap(0, Ordering::Relaxed);
        PROMISED.fetch_sub(promised, Ordering::Release);
        change(tenant, |amount| {
            amount.holds -= promised + filled;
            amount.places -= places;
            amount.being_made -= being_made;
        });
    }
}

enum Fits {
    Yes {
        open: usize,
    },
    /// If the program were making nothing else, there would be room.
    WithoutOwn,
    No,
}

/// Promises that `call` opens no more than it says, and says how many are open. If there is no room nothing is promised. `own`: what the program
/// has promised already.
fn fits(call: Call, own: usize) -> Fits {
    let opens = call.opens;
    debug_assert_eq!(AHEADS.get(), 0, "no program runs while it collects");
    // Before it promises. A collection promises first and looks then who makes a module. So either it sees this one, or this one sees
    // what it has promised.
    let is_first = call.is_a_module && !IS_MAKING.replace(true);
    if is_first {
        MAKING.fetch_add(1, Ordering::SeqCst);
    }
    let promised = PROMISED.fetch_add(opens, Ordering::SeqCst) + opens;
    // After that. So what a call has opened that promises no more is in it.
    let open = table::open();
    if open + promised <= room(opens) {
        return Fits::Yes { open };
    }
    PROMISED.fetch_sub(opens, Ordering::Release);
    if is_first {
        this_thread_makes_none();
    }
    if open + promised - own <= room(opens) {
        Fits::WithoutOwn
    } else {
        Fits::No
    }
}

thread_local! {
    // Constant and without a destructor, so that a signal handler can read them: see `this_thread_makes_none`.
    /// This thread is making a module.
    static IS_MAKING: Cell<bool> = const { Cell::new(false) };
    /// How many [`Ahead`]s this thread has.
    static AHEADS: Cell<usize> = const { Cell::new(0) };
}

/// Nobody has to wait for this thread any more: its module is made, or nothing came of it. See [`Mine::is_made`] too.
///
/// That is also so once the thread is lost. This runs in a signal handler or inside `malloc` then, so it takes no lock and allocates nothing.
pub(crate) fn this_thread_makes_none() {
    if IS_MAKING.take() {
        MAKING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Whether others may have to wait for this thread before they can collect.
pub(crate) fn this_thread_makes_one() -> bool {
    IS_MAKING.get()
}

/// Whether the full collections of this thread are promised already, so that they never wait.
fn is_paid_ahead() -> bool {
    IS_MAKING.get() || AHEADS.get() > 0
}

/// A full collection begins on this thread, of any isolate. V8 says so for all but those that begin inside such a call of V8's: whoever makes
/// one there has to have an [`Ahead`].
///
/// It is not on the time of the program if it has to wait here.
pub(crate) fn collection_begins() {
    if !is_paid_ahead() {
        promise_or_wait(1, MOST_STILL);
    }
}

/// It is over, and V8 has its list of free places back.
pub(crate) fn collection_ends() {
    if !is_paid_ahead() {
        PROMISED.fetch_sub(1, Ordering::Release);
    }
}

/// Promises so many for full collections. If there is no room, this returns when there is some, or when nobody makes a module: then
/// they open none. In any case they are promised, so that no module begins that has no room beside them.
///
/// It waits no longer than `at_most`, which is [`MOST_STILL`]: so long can the program stand still. No module takes that long, so by then a
/// thread that still says it makes one waits in V8 for one that is lost, and opens nothing.
fn promise_or_wait(collections: usize, at_most: Duration) {
    PROMISED.fetch_add(collections, Ordering::SeqCst);
    if !can_collect() {
        isolate::stand_still(|| wait_until_it_can_collect(at_most));
    }
}

/// What is promised for it is in the sum.
fn can_collect() -> bool {
    // In this order: what a call has opened that promises no more is in the second.
    let promised = PROMISED.load(Ordering::SeqCst);
    promised + table::open() <= ALL || MAKING.load(Ordering::SeqCst) == 0
}

fn wait_until_it_can_collect(at_most: Duration) {
    /// No lock: a thread can be lost with it.
    const PAUSE: Duration = Duration::from_micros(200);
    #[cfg(test)]
    {
        tests::HAVE_WAITED.fetch_add(1, Ordering::SeqCst);
        tests::WAITING.fetch_add(1, Ordering::SeqCst);
    }
    let begun = Instant::now();
    while !can_collect() && begun.elapsed() < at_most {
        thread::sleep(PAUSE);
    }
    #[cfg(test)]
    tests::WAITING.fetch_sub(1, Ordering::SeqCst);
}

/// Whoever has this can collect without waiting for the modules of others. Take it before anything that others wait for, and keep it as
/// long as they may.
pub(crate) struct Ahead(());

impl Ahead {
    /// Waits as a collection does, unless this thread has promised some already.
    pub(crate) fn wait() -> Self {
        if !is_paid_ahead() {
            promise_or_wait(AHEAD, MOST_STILL);
        }
        AHEADS.set(AHEADS.get() + 1);
        Self(())
    }

    /// `None` if it would have to wait now.
    pub(crate) fn without_a_wait() -> Option<Self> {
        if !is_paid_ahead() {
            PROMISED.fetch_add(AHEAD, Ordering::SeqCst);
            if !can_collect() {
                PROMISED.fetch_sub(AHEAD, Ordering::Release);
                return None;
            }
        }
        AHEADS.set(AHEADS.get() + 1);
        Some(Self(()))
    }

    /// `None` if there is no room now, also if nobody makes a module: for what can stay for long.
    pub(crate) fn if_there_is_room() -> Option<Self> {
        if !is_paid_ahead() {
            let promised = PROMISED.fetch_add(AHEAD, Ordering::SeqCst) + AHEAD;
            if promised + table::open() > ALL {
                PROMISED.fetch_sub(AHEAD, Ordering::Release);
                return None;
            }
        }
        AHEADS.set(AHEADS.get() + 1);
        Some(Self(()))
    }
}

impl Drop for Ahead {
    fn drop(&mut self) {
        AHEADS.set(AHEADS.get() - 1);
        if !is_paid_ahead() {
            PROMISED.fetch_sub(AHEAD, Ordering::Release);
        }
    }
}

/// How many segments are open. V8's number can be too high for a moment, so this looks a few times if it is more than `expected`.
fn look(expected: usize) -> usize {
    const LOOKS: usize = 10;
    const PAUSE: Duration = Duration::from_micros(100);
    let mut open = table::open();
    for _ in 1..LOOKS {
        if open <= expected {
            break;
        }
        thread::sleep(PAUSE);
        open = table::open();
    }
    open
}

/// With more open than that the process is worn out.
fn most_open() -> usize {
    segments(PLACES.load(Ordering::Relaxed)) + MOST_BEYOND
}

/// How many segments so many places fill.
fn whole(places: usize) -> usize {
    places / table::PLACES_IN_A_SEGMENT
}

/// What one tenant has of the table. Segments, if it does not say something else.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Amount {
    /// What its programs fill, and what their calls can still open that have begun. As long as they are there.
    holds: usize,
    /// What its calls have opened beyond what their places need, but no more than is open: see [`Amounts::forget_what_is_closed`].
    wasted: usize,
    /// How many places all its programs have, also those that V8 has not taken yet.
    places: usize,
    /// How many of these are for modules that are being made. Those of an instance need one segment at the most, so they do not matter here.
    being_made: usize,
}

/// How many segments the places of some programs need. V8 has not yet taken all that are for the modules that are being made, and nobody
/// knows how many it has.
struct Needed {
    at_least: usize,
    at_most: usize,
}

#[derive(Default)]
struct Amounts {
    /// Each tenant that has any.
    of: HashMap<u32, Amount>,
    /// Nobody has wasted more.
    most_wasted: usize,
    /// Of all tenants, see [`Amount::being_made`]. The sum of [`Amount::places`] is [`PLACES`].
    being_made: usize,
}

static AMOUNTS: Mutex<Option<Amounts>> = Mutex::new(None);

fn change(tenant: u32, act: impl FnOnce(&mut Amount)) {
    with(|amounts| amounts.change(tenant, act));
}

impl Amounts {
    fn change(&mut self, tenant: u32, act: impl FnOnce(&mut Amount)) {
        let amount = self.of.entry(tenant).or_default();
        let before = *amount;
        act(amount);
        let places = PLACES.load(Ordering::Relaxed) - before.places + amount.places;
        PLACES.store(places, Ordering::Relaxed);
        self.being_made = self.being_made - before.being_made + amount.being_made;
        self.most_wasted = self.most_wasted.max(amount.wasted);
        if *amount == Amount::default() {
            self.of.remove(&tenant);
        }
    }

    /// What the programs of all other tenants need. What they open for that while a call goes on is not wasted by that call.
    ///
    /// Not what other programs of the same tenant need: one of them could fill what the call has left empty, and go. Then nobody would
    /// have wasted it.
    fn needed_by_others(&self, tenant: u32) -> Needed {
        let own = self.of.get(&tenant).copied().unwrap_or_default();
        let places = PLACES.load(Ordering::Relaxed) - own.places;
        Needed {
            at_least: segments(places - (self.being_made - own.being_made)),
            at_most: segments(places),
        }
    }

    /// Nobody can have wasted more than is open now. The rest of it was closed, and is forgotten.
    ///
    /// It does not ask whether more is open than programs need. Only what they say is known of that, and they can say too much: what a module
    /// needs counts until its program ends, also if the module is gone. So one could have its waste forgotten while it is open.
    fn forget_what_is_closed(&mut self) {
        if self.most_wasted == 0 {
            return;
        }
        // Under the lock: whoever has added something to its waste had opened that before, so this number has it.
        let open = table::open();
        if self.most_wasted <= open {
            return;
        }
        self.most_wasted = open;
        self.of.retain(|_, amount| {
            amount.wasted = amount.wasted.min(open);
            *amount != Amount::default()
        });
    }
}

/// The process is to be replaced. Whom to name for it: who has more than all others together of what `counts`, or 0 for nobody. `None` if that
/// has been said.
fn wear_out(counts: impl Fn(&Amount) -> usize) -> Option<u32> {
    if IS_WORN_OUT.swap(true, Ordering::Relaxed) {
        return None;
    }
    with(|amounts| {
        amounts.forget_what_is_closed();
        let all: usize = amounts.of.values().map(&counts).sum();
        let most = (amounts.of.iter()).find(|(_, amount)| counts(amount) > all / 2);
        Some(most.map_or(0, |(&tenant, _)| tenant))
    })
}

fn with<T>(act: impl FnOnce(&mut Amounts) -> T) -> T {
    // Others wait for the lock, and a program must not be lost with it.
    malloc::uncounted(|| {
        let mut amounts = AMOUNTS.lock().unwrap_or_else(PoisonError::into_inner);
        act(amounts.get_or_insert_default())
    })
}

/// How much of its table V8 has open.
mod table {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    // This reads a number in the middle of an object of V8's.
    const _: () = assert!(
        crate::engine::is_v8([15, 8, 62, 113]),
        "another V8. If you did not want one, docs/v8-bump.md says under `A build has another V8` where it can come from. Else look whether `TABLE_BYTES`, `SEGMENT_BYTES`, `PLACE_BYTES` and what `find` reads here are still those of its sources, see docs/v8-bump.md, then change the numbers"
    );

    /// `kWasmCodePointerTableReservationSize` in V8's `include/v8-internal.h`.
    const TABLE_BYTES: usize = 128 << 20;
    /// V8 opens and closes the table in pieces of this size: `kSegmentSize` in `src/sandbox/segmented-table.h`.
    const SEGMENT_BYTES: usize = 64 << 10;
    /// `WasmCodePointerTableEntry` in `src/wasm/wasm-code-pointer-table.h`, in a V8 without its sandbox.
    const PLACE_BYTES: usize = 8;

    pub(super) const PLACES_IN_A_SEGMENT: usize = SEGMENT_BYTES / PLACE_BYTES;
    /// One less than there are: V8 never opens the last one, and ends the process instead. See `AllocateUninitializedEntry` in
    /// `src/wasm/wasm-code-pointer-table-inl.h`.
    pub(super) const SEGMENTS: usize = TABLE_BYTES / SEGMENT_BYTES - 1;

    /// How many bytes of the table are not open. V8 changes it under a lock of its own. Set once, by [`is_known`].
    static FREE_BYTES: OnceLock<&AtomicUsize> = OnceLock::new();

    unsafe extern "C" {
        /// `v8::internal::wasm::GetProcessWideWasmCodePointerTable()`. The table begins with the address of its first place and that of its
        /// `VirtualAddressSubspace`.
        #[link_name = "_ZN2v88internal4wasm34GetProcessWideWasmCodePointerTableEv"]
        fn table() -> *const [*const usize; 2];
    }

    /// How many segments V8 has open. No lock, and no call. Far too many for a moment when V8 divides a free part of the table or puts two together:
    /// it takes it off the number first and adds it again after that. Never fewer than there are but for those that calls of others are opening
    /// just now, and these have promised them, or a collection has.
    pub(super) fn open() -> usize {
        let free = FREE_BYTES
            .get()
            .expect("the process ends at its start if it is not known");
        let open = (TABLE_BYTES - free.load(Ordering::Relaxed).min(TABLE_BYTES)) / SEGMENT_BYTES;
        #[cfg(test)]
        let open = super::tests::pretended()
            .unwrap_or_else(|| open + super::tests::MORE.load(Ordering::Relaxed));
        open
    }

    /// Whether the number is where we look for it. Once, when V8 has started.
    pub(crate) fn is_known() -> bool {
        find().is_some_and(|free| FREE_BYTES.set(free).is_ok())
    }

    /// `free_size_` of the `RegionAllocator` in the `VirtualAddressSubspace` of the table: `src/base/region-allocator.h` and
    /// `src/base/virtual-address-space.h`. All is counted in words.
    fn find() -> Option<&'static AtomicUsize> {
        /// Where the `VirtualAddressSpace` of `include/v8-platform.h` ends: the functions of C++, the sizes of a page and of what can be asked
        /// for, where the space begins, its size, and what it may be used for.
        const SPACE: usize = 6;
        /// The allocator comes no later than so many words after that: before it are only two for the reservation, and
        /// a mutex.
        const MOST_BEFORE: usize = 16;

        // SAFETY: V8 has started, and with it the table, which goes only with V8, and isotape never ends that. So the subspace is there for good,
        // and it is aligned for words. In the version above it has `SPACE` words, two, that of the mutex, seven of the allocator that are
        // compared here, and at least 14 more in it: two sets and two functions. That is as much as is read here even if nothing is found.
        //
        // Nobody has a module yet, so V8 writes nothing of it now. Of the seven it writes only the one we look for later. It does that as a
        // plain number, under a lock of its own that we do not have, while we read it as an atomic. The languages promise nothing for that.
        // This is outside of what they call right, and only a change in V8 could mend that. What we rely on instead is what the processors
        // promise: on x64 and arm64 a word that is aligned is written and read as a whole, and nobody writes it twice at a time.
        // So we read a number that V8 has written, if not always the last. What that means is said at `open`.
        unsafe {
            let [first, space] = *table();
            if first.is_null() || space.is_null() {
                return None;
            }
            let word = |i: usize| AtomicUsize::from_ptr(space.add(i).cast_mut());
            let read = |i: usize| word(i).load(Ordering::Relaxed);
            // Half a word, and nothing is in the other half.
            let state = |i: usize| {
                AtomicU32::from_ptr(space.add(i).cast_mut().cast()).load(Ordering::Relaxed)
            };
            let (page, begin) = (read(2), read(3));
            if begin != first.addr() || read(4) != TABLE_BYTES || !page.is_power_of_two() {
                return None;
            }
            // The whole region and that it is free, its number of pages, a number for chance, the one we look for, and the size of a page.
            (SPACE..SPACE + MOST_BEFORE)
                .find(|&i| {
                    read(i) == begin
                        && read(i + 1) == TABLE_BYTES
                        && state(i + 2) == 0
                        && read(i + 3) == TABLE_BYTES / page
                        && read(i + 5) <= TABLE_BYTES
                        && read(i + 5) % SEGMENT_BYTES == 0
                        && read(i + 6) == page
                })
                .map(|i| word(i + 5))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::io::Write;
    use std::sync::{Barrier, mpsc};

    use isotape_protocol::Violation;

    use super::*;
    #[cfg(feature = "ptrcomp")]
    use crate::run::tests::{evaluate, running, with_webassembly, with_webassembly_in};
    use crate::run::tests::{is_alone, is_alone_with_flag};
    use crate::{Lost, Outlet, Program, start, to_stop};

    /// How many threads wait to collect.
    pub(super) static WAITING: AtomicUsize = AtomicUsize::new(0);
    /// How often one has begun to.
    pub(super) static HAVE_WAITED: AtomicUsize = AtomicUsize::new(0);

    type OnLook = Box<dyn FnMut(usize)>;

    thread_local! {
        /// What [`table::open`] says on this thread, and how many times it still does.
        static PRETENDED: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
        /// How often this thread has looked, and what happens in the middle of a look.
        static ON_LOOK: RefCell<(usize, Option<OnLook>)> = const { RefCell::new((0, None)) };
    }

    /// Calls `act` with 1 at the next look of this thread, and so on.
    fn on_look(act: impl FnMut(usize) + 'static) {
        ON_LOOK.set((0, Some(Box::new(act))));
    }

    pub(super) fn pretended() -> Option<usize> {
        // It may look itself.
        let act = ON_LOOK.with_borrow_mut(|(_, act)| act.take());
        if let Some(mut act) = act {
            let look = ON_LOOK.with_borrow_mut(|(looks, _)| {
                *looks += 1;
                *looks
            });
            act(look);
            ON_LOOK.with_borrow_mut(|(_, then)| *then = Some(act));
        }
        let (open, times) = PRETENDED.get();
        PRETENDED.set((open, times.saturating_sub(1)));
        (times > 0).then_some(open)
    }

    /// So many segments more seem to be open than there are, on all threads.
    pub(super) static MORE: AtomicUsize = AtomicUsize::new(0);

    /// V8 has so many segments open from now on.
    fn has_open(open: usize) {
        PRETENDED.set((open, usize::MAX));
    }

    fn refused(worn_out_by: u32) -> Result<(), Refused> {
        Err(Refused::WornOut {
            by: Some(worn_out_by),
        })
    }

    /// Each tenant with what it holds and what it has wasted.
    fn amounts() -> Vec<(u32, usize, usize)> {
        let mut amounts: Vec<_> = with(|amounts| amounts.of.clone())
            .into_iter()
            .map(|(tenant, amount)| (tenant, amount.holds, amount.wasted))
            .collect();
        amounts.sort_unstable();
        amounts
    }

    #[test]
    fn what_a_call_can_still_open_is_kept_for_it_until_it_has_returned() {
        if !is_alone(
            "wasm_places::tests::what_a_call_can_still_open_is_kept_for_it_until_it_has_returned",
        ) {
            return;
        }
        let [one, other] = [Mine::default(), Mine::default()];
        let large = Call::instance(MAX_IMPORTS_AT_ONCE);
        assert_eq!(one.begin(1, large), Ok(()));
        assert_eq!(other.begin(2, Call::instance(834)), refused(1));
        // It has not begun, so nothing is kept for it.
        assert_eq!(PROMISED.load(Ordering::Relaxed), MAX_IMPORTS_AT_ONCE);
        assert_eq!(other.begin(2, Call::instance(SMALL)), Ok(()));
        assert_eq!(other.begin(2, Call::module(16 * 1024)), Ok(()));
        one.have_returned(1);
        assert_eq!(other.begin(2, large), Ok(()));
        // This one is stopped in the middle.
        other.go(2);
        assert_eq!(one.begin(1, large), Ok(()));
        one.go(1);
        assert_eq!(PROMISED.load(Ordering::Relaxed), 0);
        assert_eq!(PLACES.load(Ordering::Relaxed), 0);
        assert_eq!(amounts(), []);
    }

    #[test]
    fn two_of_the_largest_instances_we_know_begin_at_a_time() {
        if !is_alone("wasm_places::tests::two_of_the_largest_instances_we_know_begin_at_a_time") {
            return;
        }
        has_open(MOST_BEYOND);
        for tenant in [1, 2] {
            assert_eq!(Mine::default().begin(tenant, Call::instance(834)), Ok(()));
        }
    }

    #[test]
    fn what_is_open_and_what_was_promised_leave_something_to_spare() {
        if !is_alone(
            "wasm_places::tests::what_is_open_and_what_was_promised_leave_something_to_spare",
        ) {
            return;
        }
        let all = table::SEGMENTS - TO_SPARE;
        for (opens, room) in [(SMALL, all), (SMALL + 1, all - FOR_SMALL)] {
            let mine = Mine::default();
            has_open(room - opens);
            assert_eq!(mine.begin(7, Call::instance(opens)), Ok(()));
            has_open(room - opens - 1);
            // What it has promised counts for its next one too.
            assert!(mine.begin(7, Call::instance(opens)).is_err());
            mine.go(7);
            has_open(room - opens + 1);
            assert!(mine.begin(7, Call::instance(opens)).is_err());
        }
        // Nothing is opened for these.
        has_open(table::SEGMENTS);
        assert_eq!(Mine::default().begin(7, Call::module(0)), Ok(()));
        assert_eq!(Mine::default().begin(7, Call::instance(0)), Ok(()));
    }

    /// While V8 divides its free addresses or puts them together, it says for a moment that it has none.
    #[test]
    fn what_v8_says_for_a_moment_is_not_believed() {
        if !is_alone("wasm_places::tests::what_v8_says_for_a_moment_is_not_believed") {
            return;
        }
        let mine = Mine::default();
        PRETENDED.set((table::SEGMENTS, 3));
        assert_eq!(mine.begin(7, Call::module(1)), Ok(()));
        PRETENDED.set((table::SEGMENTS, 3));
        assert!(!mine.have_returned(7));
        PRETENDED.set((table::SEGMENTS, 3));
        assert_eq!(Mine::wears_out(), None);
        assert!(!IS_WORN_OUT.load(Ordering::Relaxed));
    }

    /// If nobody has begun, nobody will give anything back.
    #[test]
    fn a_program_waits_for_others_that_have_begun() {
        if !is_alone("wasm_places::tests::a_program_waits_for_others_that_have_begun") {
            return;
        }
        let [one, other] = [Mine::default(), Mine::default()];
        assert_eq!(one.begin(1, Call::instance(1)), Ok(()));
        PRETENDED.set((table::SEGMENTS, 100));
        assert_eq!(other.begin(2, Call::instance(1)), Ok(()));
        assert_eq!(PRETENDED.get().1, 0);
        one.go(1);
        PRETENDED.set((table::SEGMENTS, 100));
        assert!(other.begin(2, Call::instance(1)).is_err());
    }

    /// The other one can return at any moment, also between the sum and the look at who is there.
    #[test]
    fn a_program_that_has_waited_begins_when_the_other_one_has_returned() {
        if !is_alone(
            "wasm_places::tests::a_program_that_has_waited_begins_when_the_other_one_has_returned",
        ) {
            return;
        }
        let large = Call::instance(MAX_IMPORTS_AT_ONCE);
        for leaves_at in [1, 5, 20, 199, 200] {
            let other = Mine::default();
            assert_eq!(other.begin(1, large), Ok(()));
            on_look(move |look| {
                if look == leaves_at {
                    other.go(1);
                }
            });
            let mine = Mine::default();
            assert_eq!(mine.begin(2, large), Ok(()), "{leaves_at}");
            mine.go(2);
        }
        // One leaves and the next one comes. That is no reason to wait less for it.
        assert_eq!(Mine::default().begin(1, Call::instance(1)), Ok(()));
        has_open(table::SEGMENTS);
        on_look(|look| match look {
            5 | 30 => _ = PROMISED.fetch_sub(1, Ordering::Relaxed),
            12 => _ = PROMISED.fetch_add(1, Ordering::Relaxed),
            35 => has_open(0),
            _ => (),
        });
        assert_eq!(Mine::default().begin(2, large), Ok(()));
    }

    #[test]
    fn a_module_promises_what_it_fills_one_more_and_its_own_collections() {
        for (functions, opens) in [(0, 0), (1, 18), (8192, 18), (8193, 19)] {
            assert_eq!(Call::module(functions).opens, opens, "{functions}");
        }
    }

    /// `claiming(n)`: a module that says it has `n` functions, and has no code for them. V8 refuses it, but only once it has begun.
    /// `why(make)`: how that fails.
    #[cfg(feature = "ptrcomp")]
    const CLAIMING: &str = "
        const claiming = n => {
            const count = number(n), length = number(count.length + n);
            const bytes = new Uint8Array(15 + length.length + count.length + n);
            bytes.set([0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0, 3, ...length, ...count]);
            return bytes;
        };
        const why = make => { try { make(); } catch (error) { return String(error); } return 'made'; };
        const claim = n => why(() => new WebAssembly.Module(claiming(n)));
        const importing = n => {
            const module = new WebAssembly.Module(withImports(1, n, 1));
            return why(() => new WebAssembly.Instance(module, {}));
        };
        const says = (what, text) => check(text + ' ' + what, what.includes(text)); 0";

    #[test]
    #[cfg(feature = "ptrcomp")]
    fn the_next_program_that_makes_a_module_has_the_empty_segments_closed() {
        if !is_alone(
            "wasm_places::tests::the_next_program_that_makes_a_module_has_the_empty_segments_closed",
        ) {
            return;
        }
        thread_local! {
            static COLLECTIONS: Cell<u32> = const { Cell::new(0) };
            static OPEN_AFTER: Cell<usize> = const { Cell::new(0) };
        }
        unsafe extern "C" fn collected(
            _: v8::UnsafeRawIsolatePtr,
            _: v8::GCType,
            _: v8::GCCallbackFlags,
            _: *mut std::ffi::c_void,
        ) {
            COLLECTIONS.set(COLLECTIONS.get() + 1);
            has_open(OPEN_AFTER.get());
        }
        let (running, hears) = running(7);
        with_webassembly_in(&running, |scope, _| {
            evaluate(scope, CLAIMING);
            let all = v8::GCType::kGCTypeMarkSweepCompact;
            scope.add_gc_epilogue_callback(collected, std::ptr::null_mut(), all);
            let mut make = |after: usize, open_after: usize| {
                COLLECTIONS.set(0);
                OPEN_AFTER.set(open_after);
                has_open(0);
                on_look(move |look| {
                    if look == 2 {
                        has_open(after);
                    }
                });
                evaluate(scope, "says(claim(1), 'CompileError'); 0");
                (COLLECTIONS.get() > 0, hears.try_iter().collect::<Vec<_>>())
            };
            // Nothing comes of the module, so it needs nothing.
            let most = MOST_BEYOND;
            assert_eq!(make(most, 0), (false, vec![]));
            assert_eq!(make(most + 1, most), (true, vec![]));
            assert_eq!(make(most + 1, most + 1), (true, vec!["worn out by 7"]));
            assert_eq!(make(most + 1, most + 1), (false, vec![]));
        });
    }

    #[test]
    #[cfg(feature = "ptrcomp")]
    fn what_found_no_room_does_not_count_for_the_bounds_of_the_program() {
        if !is_alone(
            "wasm_places::tests::what_found_no_room_does_not_count_for_the_bounds_of_the_program",
        ) {
            return;
        }
        with_webassembly(|scope, _| {
            evaluate(scope, CLAIMING);
            has_open(table::SEGMENTS);
            evaluate(
                scope,
                "says(claim(1000), 'no room'); says(importing(1500), 'no room'); 0",
            );
            has_open(0);
            evaluate(
                scope,
                &format!(
                    "for (let i = 0; i < 2; i++) says(claim({MAX_FUNCTIONS} / 2), 'CompileError');
                     says(claim(1), 'all modules of a program together');
                     for (let i = 0; i < 43; i++) says(importing(1500), 'TypeError');
                     says(importing({}), 'TypeError');
                     says(importing(1), 'all instances of a program together'); 0",
                    crate::wasm::MAX_IMPORTS - 43 * 1500
                ),
            );
        });
    }

    /// V8 could not be stopped any more.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_program_that_was_told_to_stop_while_it_waited_does_not_begin() {
        if !is_alone(
            "wasm_places::tests::a_program_that_was_told_to_stop_while_it_waited_does_not_begin",
        ) {
            return;
        }
        for make in [
            "new WebAssembly.Module(claiming(1))",
            "new WebAssembly.Instance(module, {})",
        ] {
            let (running, _hears) = running(1);
            with_webassembly_in(&running.clone(), |scope, _| {
                evaluate(scope, CLAIMING);
                evaluate(
                    scope,
                    "const module = new WebAssembly.Module(withImports(1, 1, 1)); 0",
                );
                has_open(table::SEGMENTS);
                on_look(move |look| {
                    if look == 5 {
                        running.control.memory.mark();
                        has_open(0);
                    }
                });
                evaluate(
                    scope,
                    &format!("says(why(() => {make}), 'the program has to stop'); 0"),
                );
                ON_LOOK.set((0, None));
            });
        }
    }

    #[test]
    fn who_has_opened_far_more_than_it_needs_is_named_once() {
        if !is_alone("wasm_places::tests::who_has_opened_far_more_than_it_needs_is_named_once") {
            return;
        }
        let [one, other] = [Mine::default(), Mine::default()];
        has_open(3);
        assert_eq!(one.begin(1, Call::instance(1000)), Ok(()));
        has_open(1 + MOST_BEYOND);
        assert!(!one.have_returned(1));
        assert_eq!(one.begin(1, Call::instance(1000)), Ok(()));
        has_open(300);
        // It is gone before anybody looks. Still it has opened them.
        assert!(one.have_returned(1));
        one.go(1);
        assert_eq!(amounts(), [(1, 0, 61 + 234)]);
        // The next one needs all that it opens, and it is the one that finds the process like that.
        assert_eq!(other.begin(2, Call::module(100 * 8192)), Ok(()));
        has_open(400);
        assert!(other.have_returned(2));
        assert_eq!(amounts(), [(1, 0, 295), (2, 100, 0)]);
        assert_eq!(Mine::wears_out(), Some(1));
        // Nobody makes a full collection for it again, and nobody is named again.
        assert_eq!(other.begin(2, Call::instance(1000)), Ok(()));
        assert!(!other.have_returned(2));
        assert_eq!(Mine::wears_out(), None);
        has_open(table::SEGMENTS);
        assert_eq!(
            other.begin(2, Call::instance(1)),
            Err(Refused::WornOut { by: None })
        );
    }

    #[test]
    fn who_finds_no_room_only_beside_what_it_makes_itself_wears_nothing_out() {
        if !is_alone(
            "wasm_places::tests::who_finds_no_room_only_beside_what_it_makes_itself_wears_nothing_out",
        ) {
            return;
        }
        let large = Call::instance(MAX_IMPORTS_AT_ONCE);
        let mine = Mine::default();
        has_open(100);
        assert_eq!(mine.begin(1, large), Ok(()));
        assert_eq!(mine.begin(1, large), Err(Refused::ByItself));
        assert!(!IS_WORN_OUT.load(Ordering::Relaxed));
        assert_eq!(amounts(), [(1, large.opens, 0)]);
        // Without that there would be none either.
        has_open(room(large.opens) - large.opens + 1);
        assert_eq!(mine.begin(1, large), refused(1));
    }

    #[test]
    fn who_is_refused_is_not_named_for_what_it_asked_for() {
        if !is_alone("wasm_places::tests::who_is_refused_is_not_named_for_what_it_asked_for") {
            return;
        }
        let large = Call::instance(MAX_IMPORTS_AT_ONCE);
        let stays = [Mine::default(), Mine::default()];
        assert_eq!(stays[0].begin(1, Call::instance(300)), Ok(()));
        assert_eq!(Mine::default().begin(2, large), refused(1));
        assert_eq!(amounts(), [(1, 300, 0)]);
        IS_WORN_OUT.store(false, Ordering::Relaxed);
        // Nobody has more than half.
        assert_eq!(stays[1].begin(3, Call::instance(300)), Ok(()));
        assert_eq!(Mine::default().begin(2, large), refused(0));
    }

    /// The one that needs all that it has is not to blame for segments that are empty.
    #[test]
    fn only_waste_counts_if_the_process_is_worn_out_for_waste() {
        if !is_alone("wasm_places::tests::only_waste_counts_if_the_process_is_worn_out_for_waste") {
            return;
        }
        let [honest, wastes] = [Mine::default(), Mine::default()];
        let module = Call::module(600_000);
        has_open(0);
        assert_eq!(honest.begin(1, module), Ok(()));
        honest.is_made(1, false);
        has_open(74);
        assert!(!honest.have_returned(1));
        assert_eq!(wastes.begin(2, Call::instance(100)), Ok(()));
        has_open(74 + 67);
        assert!(wastes.have_returned(2));
        assert_eq!(amounts(), [(1, 73, 0), (2, 0, 66)]);
        assert_eq!(Mine::wears_out(), Some(2));
    }

    /// A process can live for long, and what was open once can be closed since.
    #[test]
    fn waste_that_is_closed_is_forgotten() {
        if !is_alone("wasm_places::tests::waste_that_is_closed_is_forgotten") {
            return;
        }
        let wastes = |tenant, before, after| {
            let mine = Mine::default();
            has_open(before);
            assert_eq!(mine.begin(tenant, Call::instance(100)), Ok(()));
            has_open(after);
            mine.have_returned(tenant);
            mine.go(tenant);
        };
        for _ in 0..10 {
            wastes(1, 0, 31);
        }
        // Each time all was closed before.
        assert_eq!(amounts(), [(1, 0, 30)]);
        // Another one begins when only 2 are open.
        wastes(3, 2, 3);
        assert_eq!(amounts(), [(1, 0, 2)]);
        wastes(2, 3, 3 + 67);
        assert_eq!(amounts(), [(1, 0, 2), (2, 0, 66)]);
        assert_eq!(Mine::wears_out(), Some(2));
    }

    fn wasted_by(tenant: u32) -> usize {
        with(|amounts| amounts.of.get(&tenant).map_or(0, |amount| amount.wasted))
    }

    /// Ends the call of `mine` in which it has made a module.
    fn has_made_a_module(mine: &Mine, tenant: u32) {
        mine.is_made(tenant, false);
        mine.have_returned(tenant);
    }

    /// A program can stay in the middle of an instance as long as it likes, and others go on meanwhile.
    #[test]
    fn what_other_tenants_need_is_nobodys_waste() {
        if !is_alone("wasm_places::tests::what_other_tenants_need_is_nobodys_waste") {
            return;
        }
        let instance = Call::instance(100);
        let module = Call::module(600_000);
        let needs = segments(module.places);
        let new = || (Mine::default(), Mine::default());
        // Each time the instance opens one segment, and needs it. The module begins and is made in between.
        let (stays, other) = new();
        has_open(0);
        assert_eq!(stays.begin(1, instance), Ok(()));
        assert_eq!(other.begin(2, module), Ok(()));
        has_open(1 + needs);
        has_made_a_module(&other, 2);
        assert!(!stays.have_returned(1));
        assert_eq!(wasted_by(1), 0);
        // It goes in between, and what it has filled stays open.
        assert_eq!(stays.begin(1, instance), Ok(()));
        other.go(2);
        stays.have_returned(1);
        assert_eq!(wasted_by(1), 0);
        stays.go(1);
        // It has begun before.
        let (stays, other) = new();
        has_open(0);
        assert_eq!(other.begin(2, module), Ok(()));
        assert_eq!(stays.begin(1, instance), Ok(()));
        has_open(1 + needs);
        has_made_a_module(&other, 2);
        assert!(!stays.have_returned(1));
        assert_eq!(wasted_by(1), 0);
        stays.go(1);
        other.go(2);
        // It is half made when the instance returns.
        let (stays, other) = new();
        has_open(0);
        assert_eq!(stays.begin(1, instance), Ok(()));
        assert_eq!(other.begin(2, module), Ok(()));
        has_open(1 + needs / 2);
        assert!(!stays.have_returned(1));
        assert_eq!(wasted_by(1), 0);
    }

    /// It could fill what the first one has left empty, and go.
    #[test]
    fn nobody_hides_its_waste_behind_another_program_of_its_own() {
        if !is_alone("wasm_places::tests::nobody_hides_its_waste_behind_another_program_of_its_own")
        {
            return;
        }
        let module = Call::module(500_000);
        // The module begins before the instance does, or after it, and is made before that has returned, or not.
        for (is_before, is_made) in [(true, true), (true, false), (false, true), (false, false)] {
            let [wastes, fills] = [Mine::default(), Mine::default()];
            has_open(0);
            if is_before {
                assert_eq!(fills.begin(1, module), Ok(()));
            }
            assert_eq!(wastes.begin(1, Call::instance(100)), Ok(()));
            has_open(67);
            if !is_before {
                assert_eq!(fills.begin(1, module), Ok(()));
            }
            if is_made {
                has_made_a_module(&fills, 1);
            }
            wastes.have_returned(1);
            fills.go(1);
            wastes.go(1);
            assert!(wasted_by(1) >= 66, "{}", wasted_by(1));
            has_open(0);
            with(Amounts::forget_what_is_closed);
            assert_eq!(amounts(), []);
        }
    }

    /// The next one has opened its own by the time it returns.
    #[test]
    fn what_was_closed_before_a_call_is_forgotten() {
        if !is_alone("wasm_places::tests::what_was_closed_before_a_call_is_forgotten") {
            return;
        }
        let wastes = |tenant, open| {
            let mine = Mine::default();
            has_open(0);
            assert_eq!(mine.begin(tenant, Call::instance(100)), Ok(()));
            has_open(open);
            mine.have_returned(tenant);
            mine.go(tenant);
        };
        for tenant in 1..=3 {
            wastes(tenant, 31);
            assert_eq!(amounts(), [(tenant, 0, 30)]);
        }
        wastes(4, 67);
        assert_eq!(amounts(), [(4, 0, 66)]);
        assert_eq!(Mine::wears_out(), Some(4));
    }

    #[test]
    fn who_begins_or_goes_while_somebody_looks_wears_nothing_out() {
        if !is_alone(
            "wasm_places::tests::who_begins_or_goes_while_somebody_looks_wears_nothing_out",
        ) {
            return;
        }
        let module = Call::module(600_000);
        let needs = segments(module.places);
        has_open(MOST_BEYOND + 1);
        let other = std::rc::Rc::new(Mine::default());
        let begins = other.clone();
        on_look(move |look| match look {
            1 => assert_eq!(begins.begin(2, module), Ok(())),
            2 => has_open(needs),
            _ => (),
        });
        assert_eq!(Mine::wears_out(), None);
        // What it has filled is still open when it is gone, until the next full collection.
        on_look(move |look| {
            if look == 1 {
                other.go(2);
            }
        });
        assert_eq!(Mine::wears_out(), None);
        assert!(!IS_WORN_OUT.load(Ordering::Relaxed));
        assert_eq!(PLACES.load(Ordering::Relaxed), 0);
    }

    /// Its module is gone, and still counts as needed until the program ends. So that says nothing of what is wasted.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn nobody_can_make_others_forget_what_it_still_has_open() {
        if !is_alone("wasm_places::tests::nobody_can_make_others_forget_what_it_still_has_open") {
            return;
        }
        with_webassembly(|scope, memory| {
            let tenant = memory.tenant();
            change(tenant, |amount| amount.wasted = 40);
            has_open(40);
            evaluate(scope, HAVING);
            evaluate(
                scope,
                "let large = new WebAssembly.Module(having(1000000)); large = undefined; 0",
            );
            scope.low_memory_notification();
            assert!(segments(PLACES.load(Ordering::Relaxed)) > 100);
            for _ in 0..3 {
                evaluate(scope, "new WebAssembly.Module(having(1)); 0");
            }
            assert_eq!(amounts(), [(tenant, 122, 40)]);
        });
    }

    /// It could hide as much as it says it has functions.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_module_that_failed_needs_no_place() {
        if !is_alone("wasm_places::tests::a_module_that_failed_needs_no_place") {
            return;
        }
        with_webassembly(|scope, memory| {
            evaluate(scope, CLAIMING);
            evaluate(scope, HAVING);
            evaluate(scope, "says(claim(1000000), 'CompileError'); 0");
            assert_eq!(PLACES.load(Ordering::Relaxed), 0);
            assert!(amounts().iter().all(|&(_, holds, _)| holds == 0));
            // It counts for the bound of the program all the same.
            evaluate(
                scope,
                "says(claim(1000000), 'all modules of a program together');
                 const good = new WebAssembly.Module(having(20000)); 0",
            );
            assert_eq!(PLACES.load(Ordering::Relaxed), 20_000);
            assert_eq!(amounts(), [(memory.tenant(), 2, amounts()[0].2)]);
        });
        assert_eq!(PLACES.load(Ordering::Relaxed), 0);
    }

    /// Room is kept for it all that time, however little each of its calls can open.
    #[test]
    fn who_stays_in_many_small_calls_is_named() {
        if !is_alone("wasm_places::tests::who_stays_in_many_small_calls_is_named") {
            return;
        }
        let small = Call::instance(SMALL);
        for _ in 0..room(SMALL) / SMALL {
            assert_eq!(Mine::default().begin(1, small), Ok(()));
        }
        assert_eq!(Mine::default().begin(2, small), refused(1));
    }

    #[test]
    fn nobody_is_named_if_nobody_has_more_than_all_others() {
        if !is_alone("wasm_places::tests::nobody_is_named_if_nobody_has_more_than_all_others") {
            return;
        }
        let programs = [Mine::default(), Mine::default()];
        for (tenant, mine) in [1, 2].into_iter().zip(&programs) {
            has_open(tenant as usize * 100);
            assert_eq!(mine.begin(tenant, Call::instance(500)), Ok(()));
            has_open(tenant as usize * 100 + 100);
            assert!(mine.have_returned(tenant));
        }
        assert_eq!(amounts(), [(1, 0, 99), (2, 0, 99)]);
        assert_eq!(Mine::wears_out(), Some(0));
    }

    /// Others can open segments while it is in a call.
    #[test]
    fn nobody_answers_for_more_than_its_calls_can_open() {
        if !is_alone("wasm_places::tests::nobody_answers_for_more_than_its_calls_can_open") {
            return;
        }
        let mine = Mine::default();
        has_open(0);
        assert_eq!(mine.begin(1, Call::instance(10)), Ok(()));
        has_open(900);
        assert!(mine.have_returned(1));
        assert_eq!(amounts(), [(1, 0, 9)]);
    }

    /// The places of all programs when the service hears something, and what is promised.
    struct Hears(
        mpsc::Sender<(&'static str, usize, usize)>,
        Mutex<mpsc::Receiver<()>>,
    );

    impl Hears {
        fn say(&self, what: &'static str) {
            let [places, promised] = [&PLACES, &PROMISED].map(|all| all.load(Ordering::Relaxed));
            self.0.send((what, places, promised)).unwrap();
        }
    }

    impl Outlet for Hears {
        /// Keeps the thread of the program, and V8 cannot stop it there.
        fn call(&self, _: u32, _: &mut Vec<u8>) {
            self.say("call");
            self.1.lock().unwrap().recv().unwrap();
        }
        fn leaving(&self, _: Lost) {
            self.say("leaving");
        }
        fn worn_out(&self, _: u32) {
            self.say("worn out");
        }
        fn ended(&self, _: Vec<u8>) {
            self.say("ended");
        }
        fn back(&self) {
            self.say("back");
        }
        fn broken(&self, violation: Violation) -> ! {
            panic!("{violation}")
        }
    }

    /// Two programs stop in their first import. Both stay alive even after their constructors return,
    /// so we can see exactly when a third gets room.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_third_large_instance_fits_when_one_returns() {
        if !is_alone("wasm_places::tests::a_third_large_instance_fits_when_one_returns") {
            return;
        }
        let hold = |places| {
            let (says, hears) = mpsc::channel();
            let (go_on, waits) = mpsc::channel();
            let program = Program::new(
                "export default (_, host) => {
                     // 834 imports, four bytes each and two for their count.
                     const module = new WebAssembly.Module(new Uint8Array([
                         0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0,
                         2, 0x8a, 26, 0xc2, 6, ...new Uint8Array(4 * 834)
                     ]));
                     let first = true;
                     new WebAssembly.Instance(module, { '': { get ''() {
                         if (first) { first = false; host.call(); }
                         return () => {};
                     } } });
                     host.call();
                 }",
            )
            .tenant(7)
            .host_function("call");
            let run = start(program, Hears(says, Mutex::new(waits))).unwrap();
            assert_eq!(hears.recv(), Ok(("call", places, places)));
            (run, go_on, hears)
        };
        let (first, resume_first, from_first) = hold(834);
        let (second, resume_second, from_second) = hold(2 * 834);
        let (third, hears) = running(1);
        with_webassembly_in(&third, |scope, _| {
            evaluate(scope, CLAIMING);
            evaluate(
                scope,
                "const module = new WebAssembly.Module(withImports(1, 834, 0));
                 const f = () => {};
                 const make = () => new WebAssembly.Instance(module, { '': { 0: f, '': f } });
                 says(why(make), 'RangeError: no room for more WebAssembly functions in this process'); 0",
            );
            assert_eq!(hears.try_recv(), Ok("worn out by 7"));
            assert_eq!(promised(), 2 * 834);
            resume_first.send(()).unwrap();
            assert_eq!(from_first.recv(), Ok(("call", 2 * 834, 834)));
            evaluate(
                scope,
                "check('made', make() instanceof WebAssembly.Instance); 0",
            );
            assert_eq!(promised(), 834);
            resume_second.send(()).unwrap();
            assert_eq!(from_second.recv(), Ok(("call", 3 * 834, 0)));
        });
        for (_run, go_on, hears) in [
            (first, resume_first, from_first),
            (second, resume_second, from_second),
        ] {
            go_on.send(()).unwrap();
            assert_eq!(hears.recv().unwrap().0, "ended");
        }
        assert_eq!(promised(), 0);
    }

    /// In the middle of an instance with five imports, and with its thread away. The end is said before the thread is back.
    #[test]
    fn a_program_that_is_gone_keeps_no_room() {
        if !is_alone("wasm_places::tests::a_program_that_is_gone_keeps_no_room") {
            return;
        }
        let (says, hears) = mpsc::channel();
        let (go_on, waits) = mpsc::channel();
        let program = Program::new(
            "export default (_, host) => {
                 // Imports five functions as `m.f`.
                 const module = new WebAssembly.Module(new Uint8Array([
                     0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0,
                     2, 31, 5, ...Array(5).fill([1, 109, 1, 102, 0, 0]).flat(),
                 ]));
                 new WebAssembly.Instance(module, { m: { get f() { host.call(); return () => {}; } } });
             }",
        )
        .host_function("call");
        let run = start(program, Hears(says, Mutex::new(waits))).unwrap();
        assert_eq!(hears.recv(), Ok(("call", 5, 5)));
        run.cancel();
        assert_eq!(hears.recv(), Ok(("ended", 5, 5)));
        go_on.send(()).unwrap();
        assert_eq!(hears.recv(), Ok(("back", 0, 0)));
    }

    /// `having(n)`: a module with `n` functions that do nothing.
    #[cfg(feature = "ptrcomp")]
    const HAVING: &str = "
        const having = n => {
            const count = number(n), types = number(count.length + n), code = number(count.length + 3 * n);
            const bytes = new Uint8Array(16 + types.length + code.length + 2 * count.length + 4 * n);
            bytes.set([0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0, 3, ...types, ...count]);
            let at = 15 + types.length + count.length + n;
            bytes.set([10, ...code, ...count], at);
            at += 1 + code.length + count.length;
            for (let i = 0; i < n; i++, at += 3) bytes.set([2, 0, 11], at);
            return bytes;
        }; 0";

    /// In each full collection V8 takes the whole list of free places away, and a module that is being made then opens a segment
    /// it does not need. Here there is just enough room for all that begins, a collection of each program included. So those can open no more
    /// than one each, all together, as long as any module is being made.
    ///
    /// Some places are free before, since V8 takes the list away only if it is long. A module can find them all taken away, and no promise counts on
    /// them. So neither does this.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn modules_beside_programs_that_collect_all_the_time_open_no_more_than_there_is() {
        if !is_alone(
            "wasm_places::tests::modules_beside_programs_that_collect_all_the_time_open_no_more_than_there_is",
        ) {
            return;
        }
        const MAKERS: usize = 6;
        const COLLECT: usize = 12;
        const FUNCTIONS: usize = 500_000;
        /// So many segments are empty but for one place, and what the modules put there opens nothing.
        const HOLES: usize = 60;
        static GO: Barrier = Barrier::new(MAKERS + 1);
        let module = Call::module(FUNCTIONS);
        let begun = ALL - MAKERS * module.opens - COLLECT;
        let real = || {
            let look = |_| {
                thread::sleep(Duration::from_micros(100));
                table::open()
            };
            (0..20).map(look).min().unwrap()
        };
        let is_over = AtomicBool::new(false);
        let [ready, made, seen] = [(); 3].map(|()| Barrier::new(MAKERS + 1));
        let has_holes = Barrier::new(2);
        let open = thread::scope(|threads| {
            // V8 takes the list away only if it is long.
            threads.spawn(|| {
                with_webassembly(|scope, _| {
                    evaluate(scope, HAVING);
                    evaluate(
                        scope,
                        &format!(
                            "let gone = [];
                             const kept = [], large = having(8191), small = having(1);
                             for (let i = 0; i < {HOLES}; i++) {{
                                 gone.push(new WebAssembly.Module(large));
                                 kept.push(new WebAssembly.Module(small));
                             }}
                             gone = undefined; 0"
                        ),
                    );
                    scope.low_memory_notification();
                    has_holes.wait();
                    while !is_over.load(Ordering::Relaxed) {
                        scope.low_memory_notification();
                    }
                });
            });
            has_holes.wait();
            for _ in 0..MAKERS {
                threads.spawn(|| {
                    with_webassembly(|scope, _| {
                        evaluate(scope, HAVING);
                        evaluate(scope, &format!("const bytes = having({FUNCTIONS}); 0"));
                        ready.wait();
                        on_look(move |look| match look {
                            // All have promised before the first one opens anything.
                            1 => {
                                GO.wait();
                                PRETENDED.set((begun, 1));
                            }
                            // It has returned, and gives back what it has promised. That would be room for more collections beside the others.
                            2 => _ = PROMISED.fetch_add(module.opens, Ordering::SeqCst),
                            _ => (),
                        });
                        evaluate(scope, "const module = new WebAssembly.Module(bytes); 0");
                        made.wait();
                        seen.wait();
                    });
                });
            }
            ready.wait();
            MORE.store(begun - real(), Ordering::Relaxed);
            for _ in 1..COLLECT {
                threads.spawn(|| {
                    with_webassembly(|scope, _| {
                        while !is_over.load(Ordering::Relaxed) {
                            scope.low_memory_notification();
                        }
                    });
                });
            }
            GO.wait();
            made.wait();
            let open = real();
            is_over.store(true, Ordering::Relaxed);
            seen.wait();
            open
        });
        let opened = open - begun;
        let needed = segments(MAKERS * FUNCTIONS);
        assert!(
            opened <= needed + COLLECT,
            "{opened} for {needed} beside {COLLECT} programs that collect"
        );
    }

    /// There is room for `opens` more, and for nothing beside them.
    fn leave_room_for(opens: usize) {
        MORE.store(ALL - opens, Ordering::SeqCst);
    }

    /// Ends the process if that never comes: a panic would wait for the other threads of the test, and those can wait for this one.
    #[track_caller]
    fn until(what: impl Fn() -> bool) {
        let begun = Instant::now();
        while !what() {
            if begun.elapsed() > Duration::from_secs(60) {
                // The harness keeps what `eprintln` says, and it is gone with the process.
                let here = std::panic::Location::caller();
                _ = writeln!(std::io::stderr(), "{here}: nothing came of it in a minute");
                std::process::abort();
            }
            thread::yield_now();
        }
    }

    /// Lets a test ask V8 for one collection.
    const GC: &str = "--expose-gc";

    fn promised() -> usize {
        PROMISED.load(Ordering::SeqCst)
    }

    /// In an isolate that no run has. Needs [`GC`].
    fn collects(times: usize) {
        let mut isolate = crate::counts::isolate(v8::CreateParams::default());
        for _ in 0..times {
            isolate.request_garbage_collection_for_testing(v8::GarbageCollectionType::Full);
        }
    }

    #[test]
    fn a_collection_without_room_waits_until_the_module_is_made() {
        if !is_alone_with_flag(
            "wasm_places::tests::a_collection_without_room_waits_until_the_module_is_made",
            GC,
        ) {
            return;
        }
        let module = Call::module(1);
        leave_room_for(module.opens);
        let maker = Mine::default();
        assert_eq!(maker.begin(1, module), Ok(()));
        let has_collected = AtomicBool::new(false);
        thread::scope(|threads| {
            threads.spawn(|| {
                collects(1);
                has_collected.store(true, Ordering::SeqCst);
            });
            until(|| WAITING.load(Ordering::SeqCst) == 1);
            // Others cannot make it wait longer: they are refused, and make none.
            let other = threads.spawn(|| Mine::default().begin(2, module).is_err());
            assert!(other.join().unwrap());
            assert_eq!(MAKING.load(Ordering::SeqCst), 1);
            assert!(!has_collected.load(Ordering::SeqCst));
            assert_eq!(promised(), module.opens + 1);
            // V8 has returned, but the program is still in the constructor of an instance around it.
            this_thread_makes_none();
            until(|| has_collected.load(Ordering::SeqCst));
        });
        assert_eq!(promised(), module.opens);
        assert_eq!(HAVE_WAITED.load(Ordering::SeqCst), 1);
        // With room it does not wait, whoever makes a module.
        maker.have_returned(1);
        leave_room_for(module.opens + 1);
        assert_eq!(maker.begin(1, module), Ok(()));
        thread::scope(|threads| _ = threads.spawn(|| collects(1)));
        assert_eq!(MAKING.load(Ordering::SeqCst), 1);
        assert_eq!(HAVE_WAITED.load(Ordering::SeqCst), 1);
    }

    /// Or the program would pay for the modules of others with its own time.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_program_stands_still_while_its_collection_waits() {
        if !is_alone_with_flag(
            "wasm_places::tests::a_program_stands_still_while_its_collection_waits",
            GC,
        ) {
            return;
        }
        let module = Call::module(1);
        leave_room_for(module.opens);
        let (running, _hears) = running(2);
        let program = running.clone();
        let ready = Barrier::new(2);
        thread::scope(|threads| {
            threads.spawn(|| {
                with_webassembly_in(&program, |scope, _| {
                    ready.wait();
                    ready.wait();
                    let full = v8::GarbageCollectionType::Full;
                    isolate::guarded(&program, || {
                        scope.request_garbage_collection_for_testing(full);
                    });
                });
            });
            ready.wait();
            assert_eq!(Mine::default().begin(1, module), Ok(()));
            assert!(!running.control.stands_still());
            ready.wait();
            until(|| WAITING.load(Ordering::SeqCst) == 1);
            let stands_still = running.control.stands_still();
            this_thread_makes_none();
            assert!(stands_still);
        });
        assert!(!running.control.stands_still());
    }

    /// Whoever makes the module can be waiting in V8 for a thread that is lost.
    #[test]
    fn a_collection_that_has_waited_long_enough_goes_on() {
        if !is_alone("wasm_places::tests::a_collection_that_has_waited_long_enough_goes_on") {
            return;
        }
        let module = Call::module(1);
        leave_room_for(module.opens);
        assert_eq!(Mine::default().begin(1, module), Ok(()));
        let goes_on = thread::spawn(|| promise_or_wait(1, Duration::ZERO));
        until(|| goes_on.is_finished());
        assert_eq!(HAVE_WAITED.load(Ordering::SeqCst), 1);
        assert_eq!(MAKING.load(Ordering::SeqCst), 1);
        // It is still one that no module may forget.
        assert_eq!(promised(), module.opens + 1);
    }

    /// Each has its own collections in the middle of its module, more than it has promised ahead. What the first have opened is open by then,
    /// so nothing is promised for it again.
    #[test]
    fn who_makes_a_module_never_waits_to_collect() {
        if !is_alone_with_flag(
            "wasm_places::tests::who_makes_a_module_never_waits_to_collect",
            GC,
        ) {
            return;
        }
        let module = Call::module(1);
        leave_room_for(2 * module.opens);
        let [begun, collected] = [(); 2].map(|()| Barrier::new(2));
        thread::scope(|threads| {
            for tenant in [1, 2] {
                let (begun, collected) = (&begun, &collected);
                threads.spawn(move || {
                    let mine = Mine::default();
                    assert_eq!(mine.begin(tenant, module), Ok(()));
                    begun.wait();
                    collects(AHEAD_OF_A_MODULE + 2);
                    collected.wait();
                    assert_eq!(promised(), 2 * module.opens);
                    collected.wait();
                    this_thread_makes_none();
                    mine.have_returned(tenant);
                });
            }
        });
        assert_eq!(promised(), 0);
    }

    /// A program that makes a module can come to wait for these turns.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn who_has_a_turn_that_others_wait_for_never_waits_for_their_modules() {
        if !is_alone_with_flag(
            "wasm_places::tests::who_has_a_turn_that_others_wait_for_never_waits_for_their_modules",
            GC,
        ) {
            return;
        }
        use crate::heap::{InPlace, empty_the_store};
        let module = Call::module(1);
        let turns: [fn(); 2] = [|| drop(InPlace::begin(false)), empty_the_store];
        for take_turn in turns {
            leave_room_for(module.opens);
            let maker = Mine::default();
            assert_eq!(maker.begin(1, module), Ok(()));
            thread::scope(|threads| {
                threads.spawn(take_turn);
                until(|| WAITING.load(Ordering::SeqCst) == 1);
                // Nobody has it, so this one gets it.
                take_turn();
                assert_eq!(WAITING.load(Ordering::SeqCst), 1);
                this_thread_makes_none();
            });
            maker.have_returned(1);
            assert_eq!(promised(), 0);
        }
        // Who had it before does not wait either.
        let waited = HAVE_WAITED.load(Ordering::SeqCst);
        leave_room_for(AHEAD + module.opens);
        let turn = InPlace::begin(false);
        thread::scope(|threads| {
            threads.spawn(|| {
                let maker = Mine::default();
                assert_eq!(maker.begin(1, module), Ok(()));
                drop(InPlace::begin(false));
                this_thread_makes_none();
                maker.have_returned(1);
            });
            until(|| MAKING.load(Ordering::SeqCst) == 1);
            collects(AHEAD + 1);
            assert_eq!(promised(), AHEAD + module.opens);
            drop(turn);
        });
        assert_eq!(HAVE_WAITED.load(Ordering::SeqCst), waited);
        assert_eq!(promised(), 0);
    }

    /// The one that has it can stand still before a collection until the module is made. If the module waited for the turn, both would wait for
    /// nothing.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn who_makes_a_module_does_not_wait_for_the_turn_to_go_past_its_share() {
        if !is_alone_with_flag(
            "wasm_places::tests::who_makes_a_module_does_not_wait_for_the_turn_to_go_past_its_share",
            GC,
        ) {
            return;
        }
        let module = Call::module(1);
        leave_room_for(module.opens);
        let maker = Mine::default();
        assert_eq!(maker.begin(1, module), Ok(()));
        let share = || crate::heap::tests::share(64 << 20, crate::heap::Held::default());
        let has_the_turn = AtomicBool::new(false);
        thread::scope(|threads| {
            threads.spawn(|| {
                let stops = share();
                stops.gets_room_to_stop(0, false);
                has_the_turn.store(to_stop::is_taken(), Ordering::SeqCst);
                collects(1);
            });
            until(|| WAITING.load(Ordering::SeqCst) == 1);
            assert!(has_the_turn.load(Ordering::SeqCst));
            let makes = share();
            makes.gets_room_to_stop(0, false);
            let waits = crate::counts::counts().waits_to_stop;
            this_thread_makes_none();
            assert_eq!(waits, 0);
        });
        assert!(!to_stop::is_taken());
        maker.have_returned(1);
        // It takes the turn if that is free: V8 can make a large object for a module, and whoever stands still waits for the module only.
        assert_eq!(maker.begin(1, module), Ok(()));
        let makes = share();
        makes.gets_room_to_stop(0, false);
        assert!(to_stop::is_taken());
        this_thread_makes_none();
    }

    /// A program gets the turn while another one is inside `call`, and there is room for one more collection. What V8 keeps for nobody comes off the
    /// turn. To have that back takes an isolate with collections of its own: whether that was done, for a large isolate that went and after the
    /// collection of the program. It never waits for that, because its time to stop runs.
    #[cfg(feature = "ptrcomp")]
    fn has_the_store_emptied_in_its_turn_beside(call: Call) -> [bool; 2] {
        crate::spare::keep_a_spare(|_| {});
        let ahead = crate::spare::reserve_for_the_first().unwrap();
        crate::spare::tests::its_state_is_large();
        leave_room_for(call.opens + 1);
        let neighbour = Mine::default();
        assert_eq!(neighbour.begin(1, call), Ok(()));
        let is_emptied_in = |act: &mut dyn FnMut()| {
            let is_empty = std::rc::Rc::new(Cell::new(false));
            let then = is_empty.clone();
            crate::heap::tests::when_the_store_is_empty(move || then.set(true));
            act();
            assert_eq!(HAVE_WAITED.load(Ordering::SeqCst), 0);
            is_empty.get()
        };
        let is_emptied = thread::scope(|threads| {
            let stops = threads.spawn(|| {
                let (running, _hears) = running(2);
                let mut is_emptied = [false; 2];
                with_webassembly_in(&running, |scope, _| {
                    let share = isolate::watched(scope).share.clone();
                    is_emptied[0] = is_emptied_in(&mut || share.gets_room_to_stop(0, false));
                    assert!(to_stop::is_taken());
                    assert!(share.is_full(0));
                    crate::heap::tests::pretend_open(100 << 20);
                    is_emptied[1] = is_emptied_in(&mut || {
                        isolate::guarded(&running, || {
                            let full = v8::GarbageCollectionType::Full;
                            scope.request_garbage_collection_for_testing(full);
                        });
                    });
                });
                is_emptied
            });
            until(|| crate::spare::tests::WAITS.load(Ordering::Relaxed) > 0);
            drop(ahead);
            stops.join().unwrap()
        });
        this_thread_makes_none();
        is_emptied
    }

    #[test]
    #[cfg(feature = "ptrcomp")]
    fn whoever_has_the_turn_waits_for_no_module_to_have_more_of_it() {
        if !is_alone_with_flag(
            "wasm_places::tests::whoever_has_the_turn_waits_for_no_module_to_have_more_of_it",
            GC,
        ) {
            return;
        }
        let module = Call::module(1);
        assert_eq!(has_the_store_emptied_in_its_turn_beside(module), [false; 2]);
    }

    /// A program finds no place that it would leave, while another one makes a module. What V8 keeps for nobody can be in the way. Whether it
    /// stands still for the module to have that back.
    #[cfg(feature = "ptrcomp")]
    fn waits_for_a_module_to_find_a_place(has_the_turn: bool) -> bool {
        let module = Call::module(1);
        leave_room_for(module.opens + 1);
        let neighbour = Mine::default();
        assert_eq!(neighbour.begin(1, module), Ok(()));
        let waits = thread::scope(|threads| {
            let stops = threads.spawn(|| {
                let (running, _hears) = running(2);
                with_webassembly_in(&running, |scope, _| {
                    let share = isolate::watched(scope).share.clone();
                    crate::heap::tests::finds_no_place_for(&share, 200 << 20);
                    if has_the_turn {
                        share.gets_room_to_stop(0, true);
                    }
                    assert_eq!(to_stop::is_taken(), has_the_turn);
                    isolate::guarded(&running, || {
                        let full = v8::GarbageCollectionType::Full;
                        scope.request_garbage_collection_for_testing(full);
                    });
                });
            });
            until(|| stops.is_finished() || WAITING.load(Ordering::SeqCst) == 1);
            let waits = !stops.is_finished();
            this_thread_makes_none();
            stops.join().unwrap();
            waits
        });
        neighbour.have_returned(1);
        assert_eq!(HAVE_WAITED.load(Ordering::SeqCst) > 0, waits);
        waits
    }

    /// Its time to stop runs, and others wait for the turn.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn whoever_has_the_turn_waits_for_no_module_to_find_a_place() {
        if is_alone_with_flag(
            "wasm_places::tests::whoever_has_the_turn_waits_for_no_module_to_find_a_place",
            GC,
        ) {
            assert!(!waits_for_a_module_to_find_a_place(true));
        }
    }

    /// V8 collects several times for one last try.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn whoever_has_the_turn_finds_a_place_once_a_module_is_made() {
        if !is_alone_with_flag(
            "wasm_places::tests::whoever_has_the_turn_finds_a_place_once_a_module_is_made",
            GC,
        ) {
            return;
        }
        let module = Call::module(1);
        leave_room_for(module.opens + 1);
        let neighbour = Mine::default();
        assert_eq!(neighbour.begin(1, module), Ok(()));
        let [has_collected, is_made] = [(); 2].map(|()| AtomicBool::new(false));
        thread::scope(|threads| {
            let collects = threads.spawn(|| {
                crate::heap::tests::has_kept_pages_given_back_after_a_module(|| {
                    has_collected.store(true, Ordering::SeqCst);
                    until(|| is_made.load(Ordering::SeqCst));
                });
            });
            until(|| collects.is_finished() || has_collected.load(Ordering::SeqCst));
            this_thread_makes_none();
            neighbour.have_returned(1);
            is_made.store(true, Ordering::SeqCst);
        });
    }

    /// Else it would be stopped for what is nobody's.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn whoever_has_no_turn_waits_for_a_module_to_find_a_place() {
        if is_alone_with_flag(
            "wasm_places::tests::whoever_has_no_turn_waits_for_a_module_to_find_a_place",
            GC,
        ) {
            assert!(waits_for_a_module_to_find_a_place(false));
        }
    }

    /// A program can stay as long as it likes in the middle of an instance. Nobody has to stand still for that.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn whoever_has_the_turn_gets_all_of_it_beside_an_instance() {
        if !is_alone_with_flag(
            "wasm_places::tests::whoever_has_the_turn_gets_all_of_it_beside_an_instance",
            GC,
        ) {
            return;
        }
        let instance = Call::instance(SMALL);
        assert_eq!(
            has_the_store_emptied_in_its_turn_beside(instance),
            [true; 2]
        );
    }

    /// It could need more collections than there is room for, and programs can have to wait until it is gone.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn no_isolate_is_made_ahead_without_room_for_its_collections() {
        if !is_alone(
            "wasm_places::tests::no_isolate_is_made_ahead_without_room_for_its_collections",
        ) {
            return;
        }
        leave_room_for(AHEAD - 1);
        let before = crate::counts::counts().isolates;
        assert!(crate::spare::tests::about_to_make_one().make().is_none());
        assert_eq!(crate::counts::counts().isolates, before);
        assert_eq!(promised(), 0);
    }

    #[test]
    fn many_small_modules_find_room_beside_a_table_that_large_ones_have_filled() {
        if !is_alone(
            "wasm_places::tests::many_small_modules_find_room_beside_a_table_that_large_ones_have_filled",
        ) {
            return;
        }
        leave_room_for(FOR_SMALL);
        let go = Barrier::new(63);
        thread::scope(|threads| {
            for tenant in 0..63 {
                let go = &go;
                threads.spawn(move || {
                    let mine = Mine::default();
                    go.wait();
                    assert_eq!(mine.begin(tenant, Call::module(100)), Ok(()));
                    this_thread_makes_none();
                    mine.have_returned(tenant);
                });
            }
        });
    }

    /// The program makes a module in the middle of an instance, and stays there.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn a_program_that_has_made_its_module_holds_up_no_collection() {
        if !is_alone_with_flag(
            "wasm_places::tests::a_program_that_has_made_its_module_holds_up_no_collection",
            GC,
        ) {
            return;
        }
        let (says, hears) = mpsc::channel();
        let (go_on, waits) = mpsc::channel();
        let program = Program::new(
            "export default (_, host) => {
                 const head = [0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0];
                 // Imports `m.f`. The other one has one function, and the last says so but has none.
                 const outer = new WebAssembly.Module(new Uint8Array([...head, 2, 7, 1, 1, 109, 1, 102, 0, 0]));
                 const good = new Uint8Array([...head, 3, 2, 1, 0, 10, 4, 1, 2, 0, 11]);
                 const bad = new Uint8Array([...head, 3, 2, 1, 0]);
                 const make = bytes => { try { new WebAssembly.Module(bytes); } catch {} };
                 new WebAssembly.Instance(outer, { m: { get f() {
                     make(good);
                     host.call();
                     make(bad);
                     host.call();
                     return () => {};
                 } } });
             }",
        )
        .host_function("call");
        let run = start(program, Hears(says, Mutex::new(waits))).unwrap();
        for times in 1..=2 {
            let promises = 1 + times * Call::module(1).opens;
            // Nothing comes of the second one, so it has no place any more. The program still answers for what V8 can have opened for it.
            assert_eq!(hears.recv(), Ok(("call", 2, promises)));
            assert_eq!(MAKING.load(Ordering::SeqCst), 0);
            leave_room_for(0);
            collects(1);
            leave_room_for(ALL);
            go_on.send(()).unwrap();
        }
        assert_eq!(HAVE_WAITED.load(Ordering::SeqCst), 0);
        assert_eq!(hears.recv(), Ok(("ended", 2, 0)));
        drop(run);
    }

    /// V8 asks whether a module may begin before it refuses to make one without `new`.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn what_is_called_without_new_promises_nothing() {
        if !is_alone("wasm_places::tests::what_is_called_without_new_promises_nothing") {
            return;
        }
        with_webassembly(|scope, _| {
            evaluate(scope, CLAIMING);
            evaluate(
                scope,
                "const { Module, Instance } = WebAssembly;
                 const bytes = claiming(1), module = new Module(withImports(1, 1, 1)); 0",
            );
            for (name, with) in [("Module", "bytes"), ("Instance", "module")] {
                for call in [
                    format!("{name}({with})"),
                    format!("{name}.call({{}}, {with})"),
                    format!("Reflect.apply({name}.prototype.constructor, undefined, [{with}])"),
                    format!(
                        "(class extends {name} {{ static make() {{ return super.constructor.call.call({name}, this, {with}); }} }}).make()"
                    ),
                ] {
                    let says = format!(
                        "TypeError: WebAssembly.{name}(): WebAssembly.{name} must be invoked with 'new'"
                    );
                    evaluate(scope, &format!("says(why(() => {call}), `{says}`); 0"));
                    assert_eq!(promised(), 0, "{call}");
                    assert_eq!(MAKING.load(Ordering::SeqCst), 0, "{call}");
                }
            }
        });
    }

    /// The next one on its thread would never wait, and all others would wait for that thread.
    #[test]
    fn a_run_that_ends_leaves_nothing_on_its_thread() {
        if !is_alone("wasm_places::tests::a_run_that_ends_leaves_nothing_on_its_thread") {
            return;
        }
        let mine = Mine::default();
        assert_eq!(mine.begin(1, Call::module(1)), Ok(()));
        mine.go(1);
        assert_eq!(promised(), 0);
        assert_eq!(MAKING.load(Ordering::SeqCst), 0);
        assert!(!is_paid_ahead());
    }

    #[test]
    fn a_thread_that_is_lost_makes_no_module_any_more() {
        if !is_alone_with_flag(
            "wasm_places::tests::a_thread_that_is_lost_makes_no_module_any_more",
            GC,
        ) {
            return;
        }
        crate::keep_a_spare(|_| ());
        let module = Call::module(1);
        leave_room_for(module.opens);
        let (says, hears) = mpsc::channel();
        thread::spawn(move || {
            let mine = Mine::default();
            says.send(mine.begin(1, module)).unwrap();
            isolate::for_no_run(|| isolate::lose_this_thread(Lost::OutOfMemory));
        });
        assert_eq!(hears.recv(), Ok(Ok(())));
        until(|| MAKING.load(Ordering::SeqCst) == 0);
        // It has opened what it has, and nobody knows how much.
        assert_eq!(promised(), module.opens);
        collects(1);
        assert_eq!(HAVE_WAITED.load(Ordering::SeqCst), 0);
    }

    /// If V8 keeps the number elsewhere, nobody would be refused.
    #[test]
    #[cfg(feature = "ptrcomp")]
    fn we_read_what_v8_has_open() {
        if !is_alone("wasm_places::tests::we_read_what_v8_has_open") {
            return;
        }
        with_webassembly(|scope, _| {
            let before = table::open();
            assert!(before <= 1, "{before}");
            // One type, 20,000 functions of it, and as many empty bodies: a bit more than two segments.
            evaluate(
                scope,
                "const section = (id, entry) => {
                     const all = [...number(20000), ...Array(20000).fill(entry).flat()];
                     return [id, ...number(all.length), ...all];
                 };
                 const module = new WebAssembly.Module(Uint8Array.from([
                     0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0, ...section(3, [0]), ...section(10, [2, 0, 11]),
                 ]));",
            );
            assert_eq!(table::open(), 3);
        });
    }
}
